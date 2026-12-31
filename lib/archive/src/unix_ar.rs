//! Unix `ar` archive reader (standard, GNU `//` long names, BSD `#1/` extended
//! names) and Debian binary package (`.deb`) reader.

use std::borrow::Cow;

use crate::{
	Entry, EntryKind, Error, Limits, Method, codecs, normalize_path,
	tar::TarArchive,
	util::{check_entry_count, check_entry_size, check_total_size},
};

const SIGNATURE: &[u8] = b"!<arch>\n";
const HEADER_SIZE: usize = 60;
const NAME_SIZE: usize = 16;
const FILE_TYPE_MASK: u64 = 0o170_000;
const DIR_TYPE: u64 = 0o040_000;

/// Returns whether `bytes` begins with the Unix `ar` magic (`!<arch>\n`).
pub fn sniff(bytes: &[u8]) -> bool {
	bytes.starts_with(SIGNATURE)
}

/// Returns whether `bytes` is a Debian binary package (a Unix `ar` archive
/// whose first member is `debian-binary`).
pub fn sniff_deb(bytes: &[u8]) -> bool {
	first_member_name(bytes).as_deref() == Some("debian-binary")
}

/// Extracts the first member's name from a Unix `ar` archive for `.deb`
/// sniffing.
fn first_member_name(bytes: &[u8]) -> Option<String> {
	if !sniff(bytes) || bytes.len() < SIGNATURE.len() + HEADER_SIZE {
		return None;
	}
	let h = &bytes[SIGNATURE.len()..SIGNATURE.len() + HEADER_SIZE];
	if h[58] != 0x60 || h[59] != 0x0a {
		return None;
	}
	let raw = decode_ascii_field(&h[..NAME_SIZE]).ok()?;
	if let Some(len_str) = raw.strip_prefix("#1/") {
		let len: usize = len_str.parse().ok()?;
		let start = SIGNATURE.len() + HEADER_SIZE;
		let name_bytes = bytes.get(start..start.checked_add(len)?)?;
		let end = name_bytes
			.iter()
			.position(|&b| b == 0)
			.unwrap_or(name_bytes.len());
		return Some(String::from_utf8_lossy(&name_bytes[..end]).into_owned());
	}
	Some(raw.strip_suffix('/').unwrap_or(&raw).to_owned())
}

/// Metadata for a single Unix `ar` member.
#[derive(Clone, Debug)]
struct ArRecord {
	path:   String,
	kind:   EntryKind,
	offset: usize,
	size:   u64,
}

/// Opened Unix `ar` archive.
pub struct UnixArArchive<'a> {
	bytes:   &'a [u8],
	records: Vec<ArRecord>,
}

impl<'a> UnixArArchive<'a> {
	/// Opens a Unix `ar` archive from `bytes`, enforcing `limits`.
	pub(crate) fn open(bytes: &'a [u8], limits: Limits) -> Result<(Self, Vec<Entry>), Error> {
		if !sniff(bytes) {
			return Err(Error::Malformed("invalid ar archive signature".into()));
		}

		struct RawMember<'a> {
			raw_name: String,
			offset:   usize,
			size:     u64,
			mtime:    Option<i64>,
			mode:     Option<u64>,
			bsd_name: Option<String>,
			_marker:  std::marker::PhantomData<&'a [u8]>,
		}

		let mut raw_members: Vec<RawMember<'a>> = Vec::new();
		let mut long_names: Option<&'a [u8]> = None;
		let mut pos = SIGNATURE.len();

		while pos < bytes.len() {
			let header = bytes
				.get(pos..pos.checked_add(HEADER_SIZE).ok_or_else(truncated)?)
				.ok_or_else(truncated)?;
			if header[58] != 0x60 || header[59] != 0x0a {
				return Err(Error::Malformed("invalid ar member header trailer".into()));
			}
			let raw_name = decode_ascii_field(&header[0..16])?;
			let mtime = parse_opt_num(&decode_ascii_field(&header[16..28])?, 10)?
				.and_then(|v| i64::try_from(v).ok());
			let _uid = parse_opt_num(&decode_ascii_field(&header[28..34])?, 10)?;
			let _gid = parse_opt_num(&decode_ascii_field(&header[34..40])?, 10)?;
			let mode = parse_opt_num(&decode_ascii_field(&header[40..48])?, 8)?;
			let phys_size = parse_opt_num(&decode_ascii_field(&header[48..58])?, 10)?
				.ok_or_else(|| Error::Malformed("missing ar member size".into()))?;
			let phys_len = usize::try_from(phys_size)
				.map_err(|_| Error::Malformed("ar member size overflow".into()))?;

			let payload_start = pos + HEADER_SIZE;
			let payload_end = payload_start.checked_add(phys_len).ok_or_else(truncated)?;
			if payload_end > bytes.len() {
				return Err(truncated());
			}

			let mut data_offset = payload_start;
			let mut member_size = phys_size;
			let mut bsd_name = None;

			if let Some(len_str) = raw_name.strip_prefix("#1/") {
				let name_len: usize = len_str
					.parse()
					.map_err(|_| Error::Malformed("invalid BSD ar extended name length".into()))?;
				if name_len == 0 || name_len as u64 > phys_size {
					return Err(Error::Malformed("invalid BSD ar extended name length".into()));
				}
				let name_slice = &bytes[payload_start..payload_start + name_len];
				let nul = name_slice
					.iter()
					.position(|&b| b == 0)
					.unwrap_or(name_slice.len());
				bsd_name = Some(String::from_utf8_lossy(&name_slice[..nul]).into_owned());
				data_offset += name_len;
				member_size -= name_len as u64;
			} else if raw_name == "//" {
				long_names = Some(&bytes[payload_start..payload_end]);
			}

			check_entry_count(raw_members.len() + 1, limits)?;
			raw_members.push(RawMember {
				raw_name,
				offset: data_offset,
				size: member_size,
				mtime,
				mode,
				bsd_name,
				_marker: std::marker::PhantomData,
			});

			pos = payload_end + (phys_len & 1);
			if pos > bytes.len() {
				// Tolerate a missing trailing pad byte at EOF if exact payload_end
				// == bytes.len().
				if payload_end == bytes.len() {
					break;
				}
				return Err(truncated());
			}
		}

		let mut records = Vec::new();
		let mut entries = Vec::new();
		let mut total_size = 0u64;

		for m in raw_members {
			let resolved = if let Some(bsd) = m.bsd_name {
				bsd
			} else if let Some(off_str) = m.raw_name.strip_prefix('/') {
				if off_str.is_empty() || off_str == "/" || off_str == "SYM64/" {
					continue;
				}
				if off_str.bytes().all(|b| b.is_ascii_digit()) {
					let table = long_names.ok_or_else(|| {
						Error::Malformed("ar long-name reference without '//' table".into())
					})?;
					resolve_gnu_long_name(off_str, table)?
				} else {
					m.raw_name
						.strip_suffix('/')
						.unwrap_or(&m.raw_name)
						.to_owned()
				}
			} else {
				m.raw_name
					.strip_suffix('/')
					.unwrap_or(&m.raw_name)
					.to_owned()
			};

			if is_metadata_name(&resolved) {
				continue;
			}
			let path = normalize_path(&resolved);
			if path.is_empty() {
				continue;
			}
			let is_dir = m
				.mode
				.is_some_and(|mode| (mode & FILE_TYPE_MASK) == DIR_TYPE);
			let kind = if is_dir {
				EntryKind::Directory
			} else {
				EntryKind::File
			};
			let size = if is_dir { 0 } else { m.size };

			check_entry_count(entries.len() + 1, limits)?;
			total_size = total_size.saturating_add(size);
			check_total_size(total_size, limits)?;

			let index = records.len();
			records.push(ArRecord { path: path.clone(), kind, offset: m.offset, size });
			entries.push(Entry::new(
				path,
				kind,
				size,
				Some(size),
				Method::Stored,
				false,
				m.mtime,
				None,
				index,
			));
		}

		Ok((Self { bytes, records }, entries))
	}

	/// Reads the entry at `index` under `limits`.
	pub(crate) fn read_entry(&self, index: usize, limits: Limits) -> Result<Cow<'a, [u8]>, Error> {
		let rec = self
			.records
			.get(index)
			.ok_or_else(|| Error::Malformed("invalid ar entry index".into()))?;
		if rec.kind == EntryKind::Directory {
			return Ok(Cow::Borrowed(&[]));
		}
		check_entry_size(rec.size, limits, &rec.path)?;
		let len = usize::try_from(rec.size).map_err(|_| {
			Error::TooLarge(stencil_i18n::tr!(
				"error.entry_exceeds_size_limit",
				name = rec.path.as_str()
			))
		})?;
		let end = rec.offset.checked_add(len).ok_or_else(truncated)?;
		let slice = self.bytes.get(rec.offset..end).ok_or_else(truncated)?;
		Ok(Cow::Borrowed(slice))
	}
}

/// Backing storage for an opened `.deb` package: `debian-binary` plus expanded
/// `control.tar.*` (under `control/`) and `data.tar.*` entries.
pub struct DebArchive<'a> {
	/// Outer `ar` archive (for `debian-binary` and any non-tar members).
	outer:   UnixArArchive<'a>,
	/// Expanded inner tar archives (`control.tar.*` and `data.tar.*`).
	tars:    Vec<TarArchive<'static>>,
	/// Maps each top-level entry index to either an outer member or a tar entry.
	sources: Vec<DebSource>,
}

enum DebSource {
	Outer(usize),
	Tar { tar_idx: usize, entry_idx: usize },
}

impl<'a> DebArchive<'a> {
	/// Opens a Debian binary package (`.deb`) from `bytes`, enforcing `limits`.
	pub(crate) fn open(bytes: &'a [u8], limits: Limits) -> Result<(Self, Vec<Entry>), Error> {
		if !sniff_deb(bytes) {
			return Err(Error::Malformed(
				"invalid deb archive: first member is not debian-binary".into(),
			));
		}
		let (outer, outer_entries) = UnixArArchive::open(bytes, limits)?;
		if outer_entries.first().map(|e| e.path.as_str()) != Some("debian-binary") {
			return Err(Error::Malformed("invalid deb archive: missing debian-binary member".into()));
		}

		let mut tars: Vec<TarArchive<'static>> = Vec::new();
		let mut sources: Vec<DebSource> = Vec::new();
		let mut entries: Vec<Entry> = Vec::new();
		let mut total_size = 0u64;
		// Both tar buffers stay alive, including their headers and padding.
		let mut remaining = limits;
		let mut seen = [false; 2];

		for outer_entry in outer_entries {
			if let Some((is_control, comp)) = classify_deb_tar(&outer_entry.path) {
				if std::mem::replace(&mut seen[usize::from(is_control)], true) {
					return Err(Error::Malformed(format!(
						"duplicate deb member '{}'",
						outer_entry.path
					)));
				}
				let raw = outer.read_entry(outer_entry.index(), limits)?;
				let tar_bytes = decompress_deb_tar(&raw, comp, remaining)?;
				check_total_size(tar_bytes.len() as u64, remaining)?;
				remaining.max_total_size -= tar_bytes.len() as u64;
				let (tar_archive, tar_entries) = TarArchive::open(Cow::Owned(tar_bytes), limits)?;
				let tar_idx = tars.len();
				tars.push(tar_archive);

				for mut inner in tar_entries {
					if is_control {
						inner.path = format!("control/{}", inner.path);
					}
					check_entry_count(entries.len() + 1, limits)?;
					total_size = total_size.saturating_add(inner.size);
					check_total_size(total_size, limits)?;

					let idx = sources.len();
					sources.push(DebSource::Tar { tar_idx, entry_idx: inner.index() });
					inner.set_index(idx);
					entries.push(inner);
				}
			} else if outer_entry.path.starts_with("control.tar.")
				|| outer_entry.path.starts_with("data.tar.")
			{
				return Err(Error::Unsupported(format!(
					"deb tar compression in '{}'",
					outer_entry.path
				)));
			} else {
				check_entry_count(entries.len() + 1, limits)?;
				total_size = total_size.saturating_add(outer_entry.size);
				check_total_size(total_size, limits)?;

				let idx = sources.len();
				let outer_idx = outer_entry.index();
				let mut entry = outer_entry;
				entry.set_index(idx);
				sources.push(DebSource::Outer(outer_idx));
				entries.push(entry);
			}
		}

		Ok((Self { outer, tars, sources }, entries))
	}

	/// Reads the entry at `index` under `limits`, calling it `name` in errors.
	pub(crate) fn read_entry(
		&self,
		index: usize,
		limits: Limits,
		name: &str,
	) -> Result<Cow<'a, [u8]>, Error> {
		match self.sources.get(index) {
			Some(DebSource::Outer(outer_idx)) => self.outer.read_entry(*outer_idx, limits),
			Some(DebSource::Tar { tar_idx, entry_idx }) => {
				let bytes = self.tars[*tar_idx].read_entry(*entry_idx, limits, name)?;
				Ok(Cow::Owned(bytes.into_owned()))
			},
			None => Err(Error::Malformed("invalid deb entry index".into())),
		}
	}
}

#[derive(Clone, Copy)]
enum DebComp {
	None,
	Gz,
	Xz,
	Zst,
	Bz2,
	Lzma,
}

fn classify_deb_tar(name: &str) -> Option<(bool, DebComp)> {
	let (is_control, rest) = if let Some(rest) = name.strip_prefix("control.tar") {
		(true, rest)
	} else {
		(false, name.strip_prefix("data.tar")?)
	};
	let comp = match rest {
		"" => DebComp::None,
		".gz" => DebComp::Gz,
		".xz" => DebComp::Xz,
		".zst" => DebComp::Zst,
		".bz2" => DebComp::Bz2,
		".lzma" => DebComp::Lzma,
		_ => return None,
	};
	Some((is_control, comp))
}

fn decompress_deb_tar(bytes: &[u8], comp: DebComp, limits: Limits) -> Result<Vec<u8>, Error> {
	match comp {
		DebComp::None => {
			if bytes.len() as u64 > limits.max_total_size {
				return Err(Error::TooLarge(
					stencil_i18n::tr!("error.total_size_exceeds_limit").into_owned(),
				));
			}
			Ok(bytes.to_vec())
		},
		DebComp::Gz => codecs::decompress_gzip(bytes, limits),
		DebComp::Xz => codecs::decompress_xz(bytes, limits),
		DebComp::Zst => codecs::decompress_zstd(bytes, limits),
		DebComp::Bz2 => codecs::decompress_bzip2(bytes, limits),
		DebComp::Lzma => codecs::decompress_lzma(bytes, limits),
	}
}

fn decode_ascii_field(bytes: &[u8]) -> Result<String, Error> {
	let mut end = bytes.len();
	while end > 0 && bytes[end - 1] == b' ' {
		end -= 1;
	}
	for &b in &bytes[..end] {
		if !(0x20..=0x7e).contains(&b) {
			return Err(Error::Malformed("invalid ar header ASCII field".into()));
		}
	}
	Ok(std::str::from_utf8(&bytes[..end])
		.unwrap_or_default()
		.to_owned())
}

fn parse_opt_num(text: &str, radix: u32) -> Result<Option<u64>, Error> {
	if text.is_empty() || text == "-1" {
		return Ok(None);
	}
	u64::from_str_radix(text, radix)
		.map(Some)
		.map_err(|_| Error::Malformed(format!("invalid ar header number '{text}'")))
}

fn resolve_gnu_long_name(offset_str: &str, table: &[u8]) -> Result<String, Error> {
	let offset: usize = offset_str
		.parse()
		.map_err(|_| Error::Malformed("invalid ar long-name offset".into()))?;
	if offset >= table.len() {
		return Err(Error::Malformed("ar long-name offset out of bounds".into()));
	}
	let rest = &table[offset..];
	let end = rest
		.iter()
		.position(|&b| b == 0 || b == b'\n')
		.ok_or_else(|| Error::Malformed("unterminated ar long name".into()))?;
	let mut name_end = end;
	if rest[end] == b'\n' && name_end > 0 && rest[name_end - 1] == b'/' {
		name_end -= 1;
	}
	if name_end == 0 {
		return Err(Error::Malformed("empty ar long name".into()));
	}
	Ok(String::from_utf8_lossy(&rest[..name_end]).into_owned())
}

fn is_metadata_name(name: &str) -> bool {
	matches!(name, "/" | "//" | "/SYM64/" | "__.SYMDEF" | "__.SYMDEF SORTED")
}

fn truncated() -> Error {
	Error::Malformed("truncated ar archive".into())
}
