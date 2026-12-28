//! UI-free archive and compression container reader.
//!
//! Provides a format-agnostic [`Archive`] interface over 26 archive and
//! compression formats (ZIP, TAR and compressed tar variants, 7z, RAR4/RAR5,
//! CAB, ASAR, ISO 9660, CPIO, RPM, Unix `ar`, DEB, LZH/LHA, ARJ, XAR/PKG,
//! Apple `CoreUI` `.car`, and single-stream gzip, bzip2, XZ, Zstd, Unix
//! compress `.Z`, and LZMA) with password decryption (`ZipCrypto`, `WinZip`
//! AES-128/192/256, 7z AES-256, RAR5 AES-256-CBC) and zip-bomb resource
//! [`Limits`] checked before allocating output buffers. Pure Rust and
//! `wasm32`-clean.

mod arj;
mod asar;
mod cab;
mod car;
pub mod codecs;
mod cpio;
pub mod gzip;
mod i18n;
mod iso;
mod lzh;
mod rar;
mod rpm;
mod sevenz;
mod tar;
#[cfg(test)]
mod tests;
mod unix_ar;
mod util;
mod xar;
pub mod zip;

use std::borrow::Cow;

use stencil_filetype::FileType;

use crate::{
	arj::ArjArchive,
	asar::AsarArchive,
	cab::CabArchive,
	car::CarArchive,
	cpio::CpioArchive,
	iso::IsoArchive,
	lzh::LzhArchive,
	rar::RarArchive,
	sevenz::SevenZArchive,
	tar::TarArchive,
	unix_ar::{DebArchive, UnixArArchive},
	util::{check_entry_count, check_ratio_and_size, check_total_size},
	xar::XarArchive,
};

/// A supported archive or compression container format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
	/// PKWARE ZIP archive (`.zip`, OOXML, ODF, EPUB, 3MF, USDZ, JAR, WHL, …).
	Zip,
	/// Uncompressed POSIX/USTAR/GNU/PAX tar archive (`.tar`).
	Tar,
	/// Gzip-compressed tar archive (`.tar.gz`, `.tgz`, `.crate`).
	TarGz,
	/// Bzip2-compressed tar archive (`.tar.bz2`, `.tbz2`, `.tbz`).
	TarBz2,
	/// XZ-compressed tar archive (`.tar.xz`, `.txz`).
	TarXz,
	/// Zstandard-compressed tar archive (`.tar.zst`, `.tzst`).
	TarZst,
	/// Unix `compress`-compressed tar archive (`.tar.Z`).
	TarZ,
	/// Electron ASAR archive (`.asar`).
	Asar,
	/// RAR4 / RAR5 archive (`.rar`, `.cbr`).
	Rar,
	/// 7-Zip archive (`.7z`).
	SevenZ,
	/// ISO 9660 disc image with optional Joliet / Rock Ridge extensions
	/// (`.iso`).
	Iso,
	/// Microsoft Cabinet archive (`.cab`).
	Cab,
	/// CPIO archive (`.cpio`).
	Cpio,
	/// RPM package (`.rpm`).
	Rpm,
	/// Unix `ar` archive / static library (`.ar`, `.a`, `.lib`).
	UnixAr,
	/// Debian binary package (`.deb`).
	Deb,
	/// LZH / LHA archive (`.lzh`, `.lha`).
	Lzh,
	/// ARJ archive (`.arj`).
	Arj,
	/// XAR / macOS installer package (`.xar`, `.pkg`).
	Xar,
	/// Apple `CoreUI` Asset Catalog (`.car`).
	Car,
	/// RFC 1952 gzip compressed stream (`.gz`; auto-lists as tar if inner bytes
	/// sniff as tar).
	Gzip,
	/// Bzip2 compressed stream (`.bz2`; auto-lists as tar if inner bytes sniff
	/// as tar).
	Bzip2,
	/// XZ compressed stream (`.xz`; auto-lists as tar if inner bytes sniff as
	/// tar).
	Xz,
	/// Zstandard compressed stream (`.zst`; auto-lists as tar if inner bytes
	/// sniff as tar).
	Zstd,
	/// Unix `compress` LZW stream (`.Z`; auto-lists as tar if inner bytes sniff
	/// as tar).
	CompressZ,
	/// LZMA-alone compressed stream (`.lzma`; auto-lists as tar if inner bytes
	/// sniff as tar).
	Lzma,
}

impl Format {
	/// Every supported archive and single-stream format.
	pub const ALL: &'static [Self] = &[
		Self::Zip,
		Self::Tar,
		Self::TarGz,
		Self::TarBz2,
		Self::TarXz,
		Self::TarZst,
		Self::TarZ,
		Self::Asar,
		Self::Rar,
		Self::SevenZ,
		Self::Iso,
		Self::Cab,
		Self::Cpio,
		Self::Rpm,
		Self::UnixAr,
		Self::Deb,
		Self::Lzh,
		Self::Arj,
		Self::Xar,
		Self::Car,
		Self::Gzip,
		Self::Bzip2,
		Self::Xz,
		Self::Zstd,
		Self::CompressZ,
		Self::Lzma,
	];

	/// Primary catalog identity of this container format.
	pub const fn file_type(self) -> FileType {
		use FileType as F;
		match self {
			Self::Zip => F::Zip,
			Self::Tar => F::Tar,
			Self::TarGz => F::TarGz,
			Self::TarBz2 => F::TarBz2,
			Self::TarXz => F::TarXz,
			Self::TarZst => F::TarZst,
			Self::TarZ => F::TarZ,
			Self::Asar => F::Asar,
			Self::Rar => F::Rar,
			Self::SevenZ => F::SevenZ,
			Self::Iso => F::Iso,
			Self::Cab => F::Cab,
			Self::Cpio => F::Cpio,
			Self::Rpm => F::Rpm,
			Self::UnixAr => F::UnixAr,
			Self::Deb => F::Deb,
			Self::Lzh => F::Lzh,
			Self::Arj => F::Arj,
			Self::Xar => F::Xar,
			Self::Car => F::Car,
			Self::Gzip => F::Gzip,
			Self::Bzip2 => F::Bzip2,
			Self::Xz => F::Xz,
			Self::Zstd => F::Zstd,
			Self::CompressZ => F::CompressZ,
			Self::Lzma => F::Lzma,
		}
	}

	const fn direct(ty: FileType) -> Option<Self> {
		use FileType as F;
		Some(match ty {
			F::Zip => Self::Zip,
			F::Tar => Self::Tar,
			F::TarGz => Self::TarGz,
			F::TarBz2 => Self::TarBz2,
			F::TarXz => Self::TarXz,
			F::TarZst => Self::TarZst,
			F::TarZ => Self::TarZ,
			F::Asar => Self::Asar,
			F::Rar => Self::Rar,
			F::SevenZ => Self::SevenZ,
			F::Iso => Self::Iso,
			F::Cab => Self::Cab,
			F::Cpio => Self::Cpio,
			F::Rpm => Self::Rpm,
			F::UnixAr => Self::UnixAr,
			F::Deb => Self::Deb,
			F::Lzh => Self::Lzh,
			F::Arj => Self::Arj,
			F::Xar => Self::Xar,
			F::Car => Self::Car,
			F::Gzip => Self::Gzip,
			F::Bzip2 => Self::Bzip2,
			F::Xz => Self::Xz,
			F::Zstd => Self::Zstd,
			F::CompressZ => Self::CompressZ,
			F::Lzma => Self::Lzma,
			_ => return None,
		})
	}

	/// Archive or outer compression container backing `ty` (`Docx` → `Zip`,
	/// `PprofGz` / `ObjGz` → `Gzip`, `TarGz` → `TarGz`, …).
	pub const fn from_file_type(ty: FileType) -> Option<Self> {
		if let Some(format) = Self::direct(ty) {
			Some(format)
		} else if let Some(outer) = ty.container() {
			Self::direct(outer)
		} else {
			None
		}
	}

	/// Lowercase extensions of this container and its named package formats.
	pub fn extensions(self) -> impl Iterator<Item = &'static str> {
		FileType::ALL
			.iter()
			.copied()
			.filter(move |&ty| Self::from_file_type(ty) == Some(self))
			.flat_map(|ty| ty.extensions().iter().copied())
	}

	/// Detects a container or compression format from the contents of `bytes`.
	///
	/// Checks magic-at-zero container formats first, then compression wrappers,
	/// then offset-magic formats (tar at 257, ISO 9660 at 32769), and finally
	/// bounded scans for self-extracting ZIP (EOCD tail) and RAR archives.
	pub fn sniff(bytes: &[u8]) -> Option<Self> {
		// 1. Magic-at-zero container formats.
		if bytes.starts_with(b"PK\x03\x04")
			|| bytes.starts_with(b"PK\x05\x06")
			|| bytes.starts_with(b"PK\x07\x08")
		{
			return Some(Self::Zip);
		}
		if rar::sniff_at_zero(bytes) {
			return Some(Self::Rar);
		}
		if sevenz::sniff(bytes) {
			return Some(Self::SevenZ);
		}
		if cab::sniff(bytes) {
			return Some(Self::Cab);
		}
		if rpm::sniff(bytes) {
			return Some(Self::Rpm);
		}
		if arj::sniff(bytes) {
			return Some(Self::Arj);
		}
		if lzh::sniff(bytes) {
			return Some(Self::Lzh);
		}
		if cpio::sniff(bytes) {
			return Some(Self::Cpio);
		}
		if unix_ar::sniff_deb(bytes) {
			return Some(Self::Deb);
		}
		if unix_ar::sniff(bytes) {
			return Some(Self::UnixAr);
		}
		if asar::sniff(bytes) {
			return Some(Self::Asar);
		}
		if xar::sniff(bytes) {
			return Some(Self::Xar);
		}
		if car::sniff(bytes) {
			return Some(Self::Car);
		}

		// 2. Single-stream compression wrappers (auto-unwrap tar on open).
		if codecs::is_gzip(bytes) {
			return Some(Self::Gzip);
		}
		if codecs::is_bzip2(bytes) {
			return Some(Self::Bzip2);
		}
		if codecs::is_xz(bytes) {
			return Some(Self::Xz);
		}
		if codecs::is_zstd(bytes) {
			return Some(Self::Zstd);
		}
		if codecs::is_compress_z(bytes) {
			return Some(Self::CompressZ);
		}

		// 3. Offset-magic formats (tar at 0/257, ISO 9660 at 32769).
		if tar::sniff(bytes) {
			return Some(Self::Tar);
		}
		if iso::sniff(bytes) {
			return Some(Self::Iso);
		}

		// 4. Bounded tail/SFX scans for prepended ZIP or RAR archives.
		if zip::find_end(bytes).is_some() {
			return Some(Self::Zip);
		}
		if rar::sniff_sfx(bytes) {
			return Some(Self::Rar);
		}
		None
	}

	/// Maps a file name, path, or bare extension (ASCII case-insensitive) to a
	/// [`Format`], preferring the longest matching suffix (so `.tar.gz` beats
	/// `.gz`).
	pub fn from_name(name: &str) -> Option<Self> {
		let file = if let Some((_, file)) = name.rsplit_once(['/', '\\']) {
			file
		} else {
			if let Some(format) = FileType::from_extension(name).and_then(Self::from_file_type) {
				return Some(format);
			}
			name
		};
		FileType::from_name(file.as_bytes()).and_then(Self::from_file_type)
	}

	/// Resolves `bytes` and `name`: byte signatures win over misleading names,
	/// while a compatible compound name (`backup.tar.gz`) refines an outer
	/// compression signature (`Gzip` → `TarGz`).
	pub fn detect(name: &str, bytes: &[u8]) -> Option<Self> {
		let named = Self::from_name(name);
		match Self::sniff(bytes) {
			Some(sniffed) => {
				let refined = sniffed.file_type().refine(named.map(Self::file_type));
				Self::from_file_type(refined)
			},
			None => named,
		}
	}

	/// Short display label for this format (`"ZIP"`, `"TAR.GZ"`, `"7z"`, …).
	pub const fn label(self) -> &'static str {
		match self {
			Self::Zip => "ZIP",
			Self::Tar => "TAR",
			Self::TarGz => "TAR.GZ",
			Self::TarBz2 => "TAR.BZ2",
			Self::TarXz => "TAR.XZ",
			Self::TarZst => "TAR.ZST",
			Self::TarZ => "TAR.Z",
			Self::Asar => "ASAR",
			Self::Rar => "RAR",
			Self::SevenZ => "7z",
			Self::Iso => "ISO",
			Self::Cab => "CAB",
			Self::Cpio => "CPIO",
			Self::Rpm => "RPM",
			Self::UnixAr => "ar",
			Self::Deb => "DEB",
			Self::Lzh => "LZH",
			Self::Arj => "ARJ",
			Self::Xar => "XAR",
			Self::Car => "CAR",
			Self::Gzip => "gzip",
			Self::Bzip2 => "bzip2",
			Self::Xz => "XZ",
			Self::Zstd => "Zstd",
			Self::CompressZ => "compress (.Z)",
			Self::Lzma => "LZMA",
		}
	}
}

/// Resource bounds checked before allocating while opening or reading an
/// archive (zip-bomb protection).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
	/// Maximum number of entries allowed in an archive (`usize::MAX` for no
	/// limit).
	pub max_entries:    usize,
	/// Maximum uncompressed size of a single entry in bytes (`u64::MAX` for no
	/// limit).
	pub max_entry_size: u64,
	/// Maximum sum of uncompressed entry sizes across an archive in bytes
	/// (`u64::MAX` for no limit).
	pub max_total_size: u64,
	/// Maximum compression ratio (`uncompressed / compressed`, with a small
	/// slack for tiny inputs; `0` or `u64::MAX` for no limit).
	pub max_ratio:      u64,
}

impl Limits {
	/// Conservative defaults for untrusted archives: up to 65,536 entries,
	/// 256 MiB per entry, 1 GiB total uncompressed size, and deflate's
	/// theoretical maximum ratio (1032:1).
	pub const DEFAULT: Self = Self {
		max_entries:    65_536,
		max_entry_size: 256 << 20,
		max_total_size: 1 << 30,
		max_ratio:      1032,
	};
	/// Unrestricted bounds for trusted inputs or callers enforcing their own
	/// checks.
	pub const NONE: Self = Self {
		max_entries:    usize::MAX,
		max_entry_size: u64::MAX,
		max_total_size: u64::MAX,
		max_ratio:      u64::MAX,
	};
}

impl Default for Limits {
	fn default() -> Self {
		Self::DEFAULT
	}
}

/// Compression method of an archive entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
	/// Stored uncompressed.
	Stored,
	/// Raw DEFLATE (RFC 1951) or MSZIP.
	Deflate,
	/// Gzip stream (RFC 1952).
	Gzip,
	/// Zstandard (RFC 8878).
	Zstd,
	/// Bzip2.
	Bzip2,
	/// XZ / LZMA2.
	Xz,
	/// LZMA / LZMA2.
	Lzma,
	/// Unix `compress` LZW.
	Lzw,
	/// Microsoft LZX (CAB).
	Lzx,
	/// LZSS / Huffman (RAR, LZH, ARJ).
	Lzss,
	/// Apple `CoreUI` rendition container (`.car`).
	CoreUi,
	/// Apple `BOMStore` raw block (`.car`).
	Bom,
	/// Apple `LZVN` compression (`.car`).
	Lzvn,
	/// Apple `LZFSE` compression (`.car`).
	Lzfse,
	/// Another format-specific compression method identifier.
	Other(u16),
}

impl Method {
	/// Human-readable label for this compression method.
	pub fn label(self) -> Cow<'static, str> {
		match self {
			Self::Stored => Cow::Borrowed("Stored"),
			Self::Deflate => Cow::Borrowed("Deflate"),
			Self::Gzip => Cow::Borrowed("gzip"),
			Self::Zstd => Cow::Borrowed("Zstd"),
			Self::Bzip2 => Cow::Borrowed("bzip2"),
			Self::Xz => Cow::Borrowed("XZ"),
			Self::Lzma => Cow::Borrowed("LZMA"),
			Self::Lzw => Cow::Borrowed("LZW"),
			Self::Lzx => Cow::Borrowed("LZX"),
			Self::Lzss => Cow::Borrowed("LZSS"),
			Self::CoreUi => Cow::Borrowed("CoreUI"),
			Self::Bom => Cow::Borrowed("BOM"),
			Self::Lzvn => Cow::Borrowed("LZVN"),
			Self::Lzfse => Cow::Borrowed("LZFSE"),
			Self::Other(code) => Cow::Owned(format!("Method {code}")),
		}
	}
}

/// The filesystem kind of an archive entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryKind {
	/// Regular file.
	File,
	/// Directory.
	Directory,
	/// Symbolic link.
	Symlink,
}

/// Format-agnostic metadata for an entry in an [`Archive`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
	/// Normalized path inside the archive (`/` separators, no leading `./` or
	/// `/`).
	pub path:        String,
	/// Whether this entry is a file, directory, or symlink.
	pub kind:        EntryKind,
	/// Uncompressed size in bytes.
	pub size:        u64,
	/// Compressed size in bytes when tracked per entry.
	pub compressed:  Option<u64>,
	/// Compression method.
	pub method:      Method,
	/// Whether the entry is encrypted.
	pub encrypted:   bool,
	/// Last modification time as Unix seconds (UTC), when available.
	pub modified:    Option<i64>,
	/// Symlink target path when [`EntryKind::Symlink`] and known.
	pub link_target: Option<String>,
	/// Index into the underlying archive backend.
	index:           usize,
}

impl Entry {
	/// Internal constructor used by format backends.
	#[allow(clippy::too_many_arguments, reason = "internal record constructor")]
	pub(crate) const fn new(
		path: String,
		kind: EntryKind,
		size: u64,
		compressed: Option<u64>,
		method: Method,
		encrypted: bool,
		modified: Option<i64>,
		link_target: Option<String>,
		index: usize,
	) -> Self {
		Self { path, kind, size, compressed, method, encrypted, modified, link_target, index }
	}

	/// Internal backend entry index.
	pub(crate) const fn index(&self) -> usize {
		self.index
	}

	/// Updates the internal backend entry index.
	pub(crate) const fn set_index(&mut self, index: usize) {
		self.index = index;
	}
}

/// Why opening or reading an archive failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
	/// The archive or entry is structurally corrupt, truncated, or fails its
	/// checksum.
	#[error("{}", stencil_i18n::tr!("error.the_file_is_malformed", detail = .0.as_str()))]
	Malformed(String),
	/// The archive uses an unsupported format or compression method.
	#[error("{}", stencil_i18n::tr!("error.is_not_supported", detail = .0.as_str()))]
	Unsupported(String),
	/// Opening or reading exceeded the configured [`Limits`].
	#[error("{}", stencil_i18n::tr!("error.archive_too_large", detail = .0.as_str()))]
	TooLarge(String),
	/// The requested path does not exist in the archive.
	#[error("{}", stencil_i18n::tr!("error.entry_not_found", name = .0.as_str()))]
	NotFound(String),
	/// The entry is encrypted and cannot be read without password support.
	#[error("{}", encrypted_message(.0.as_str()))]
	Encrypted(String),
	/// A password is required to open the archive or read an encrypted entry.
	#[error("{}", stencil_i18n::tr!("error.password_required"))]
	PasswordRequired,
	/// The supplied password failed verification or decryption.
	#[error("{}", stencil_i18n::tr!("error.wrong_password"))]
	WrongPassword,
	/// Gzip decompression failed (corrupt, truncated, or exceeds limits).
	#[error("{}", stencil_i18n::tr!("error.cannot_decompress_gzip", detail = gzip::detail(.0)))]
	Gzip(&'static str),
}

/// Formats the localized message for [`Error::Encrypted`].
fn encrypted_message(name: &str) -> String {
	let entry = stencil_i18n::tr!("error.the_encrypted_package_entry", name = name);
	stencil_i18n::tr!("error.is_not_supported", detail = entry)
}

/// Normalizes an archive-internal `path`.
///
/// Converts `\` to `/`, strips leading `/` and `./`, and collapses `.` and `..`
/// segments while preserving leading `..` segments that climb past the archive
/// root (so unpackers can reject them).
pub fn normalize_path(path: &str) -> String {
	let path = path.trim().replace('\\', "/");
	let rest = path.trim_start_matches('/');
	let mut parts: Vec<&str> = Vec::new();
	for part in rest.split('/') {
		match part {
			"" | "." => {},
			".." if parts.last().is_some_and(|p| *p != "..") => {
				parts.pop();
			},
			_ => parts.push(part),
		}
	}
	parts.join("/")
}

/// Format-specific backing state for [`Archive`].
enum Inner<'a> {
	Zip(zip::Archive<'a>),
	Tar(TarArchive<'a>),
	SevenZ(Box<SevenZArchive<'a>>),
	Rar(RarArchive<'a>),
	Cab(CabArchive<'a>),
	Asar(AsarArchive<'a>),
	Iso(IsoArchive<'a>),
	Cpio(CpioArchive<'a>),
	UnixAr(UnixArArchive<'a>),
	Deb(DebArchive<'a>),
	Lzh(LzhArchive<'a>),
	Arj(ArjArchive<'a>),
	Xar(XarArchive<'a>),
	Car(CarArchive<'a>),
	Single { data: Vec<u8>, compressed_len: u64 },
}

/// A format-agnostic opened archive.
pub struct Archive<'a> {
	/// The format this archive was opened as.
	format:   Format,
	/// Every entry listed in archive order.
	entries:  Vec<Entry>,
	/// Backing reader for extracting entry payloads.
	inner:    Inner<'a>,
	/// Optional password provided to [`Archive::open_with_password`].
	password: Option<String>,
}

impl<'a> Archive<'a> {
	/// Opens `bytes` as an archive of `format`, enforcing `limits`.
	pub fn open(bytes: &'a [u8], format: Format, limits: Limits) -> Result<Self, Error> {
		Self::open_with_password(bytes, format, limits, None)
	}

	/// Opens `bytes` as an archive of `format`, enforcing `limits` and using
	/// `password` for encrypted archive headers and entries (ZIP, 7z, RAR5).
	pub fn open_with_password(
		bytes: &'a [u8],
		format: Format,
		limits: Limits,
		password: Option<&str>,
	) -> Result<Self, Error> {
		let _span =
			tracing::debug_span!("archive_open", format = format.label(), bytes = bytes.len())
				.entered();
		let saved_pw = password.map(str::to_owned);

		match format {
			Format::Zip => {
				let archive = zip::Archive::open_internal(bytes, limits, true)?;
				let entries = archive
					.entries()
					.iter()
					.enumerate()
					.map(|(index, entry)| {
						let link_target = if entry.kind() == EntryKind::Symlink
							&& entry.raw_method() == 0
							&& !entry.is_encrypted()
							&& entry.size() <= 4096
						{
							archive
								.read_with_limits(entry, limits)
								.ok()
								.and_then(|raw| std::str::from_utf8(&raw).ok().map(str::to_owned))
						} else {
							None
						};
						Entry {
							path: entry.name.clone(),
							kind: entry.kind(),
							size: entry.size(),
							compressed: Some(entry.compressed()),
							method: entry.method(),
							encrypted: entry.is_encrypted(),
							modified: entry.modified(),
							link_target,
							index,
						}
					})
					.collect();
				Ok(Self { format, entries, inner: Inner::Zip(archive), password: saved_pw })
			},
			Format::Tar => {
				let (tar_archive, entries) = TarArchive::open(Cow::Borrowed(bytes), limits)?;
				Ok(Self { format, entries, inner: Inner::Tar(tar_archive), password: saved_pw })
			},
			Format::TarGz | Format::Gzip => {
				open_compressed_stream(bytes, format, Method::Gzip, limits, saved_pw)
			},
			Format::TarBz2 | Format::Bzip2 => {
				open_compressed_stream(bytes, format, Method::Bzip2, limits, saved_pw)
			},
			Format::TarXz | Format::Xz => {
				open_compressed_stream(bytes, format, Method::Xz, limits, saved_pw)
			},
			Format::TarZst | Format::Zstd => {
				open_compressed_stream(bytes, format, Method::Zstd, limits, saved_pw)
			},
			Format::TarZ | Format::CompressZ => {
				open_compressed_stream(bytes, format, Method::Lzw, limits, saved_pw)
			},
			Format::Lzma => open_compressed_stream(bytes, format, Method::Lzma, limits, saved_pw),
			Format::SevenZ => {
				let (sz, entries) = SevenZArchive::open(bytes, limits, password)?;
				Ok(Self { format, entries, inner: Inner::SevenZ(Box::new(sz)), password: saved_pw })
			},
			Format::Rar => {
				let (rar_archive, entries) = RarArchive::open(bytes, limits, password)?;
				Ok(Self { format, entries, inner: Inner::Rar(rar_archive), password: saved_pw })
			},
			Format::Cab => {
				let (cab_archive, entries) = CabArchive::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::Cab(cab_archive), password: saved_pw })
			},
			Format::Asar => {
				let (asar_archive, entries) = AsarArchive::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::Asar(asar_archive), password: saved_pw })
			},
			Format::Iso => {
				let (iso_archive, entries) = IsoArchive::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::Iso(iso_archive), password: saved_pw })
			},
			Format::Cpio => {
				let (cpio_archive, entries) = CpioArchive::open(Cow::Borrowed(bytes), limits)?;
				Ok(Self { format, entries, inner: Inner::Cpio(cpio_archive), password: saved_pw })
			},
			Format::Rpm => {
				let (cpio_archive, entries) = rpm::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::Cpio(cpio_archive), password: saved_pw })
			},
			Format::UnixAr => {
				let (ar_archive, entries) = UnixArArchive::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::UnixAr(ar_archive), password: saved_pw })
			},
			Format::Deb => {
				let (deb_archive, entries) = DebArchive::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::Deb(deb_archive), password: saved_pw })
			},
			Format::Lzh => {
				let (lzh_archive, entries) = LzhArchive::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::Lzh(lzh_archive), password: saved_pw })
			},
			Format::Arj => {
				let (arj_archive, entries) = ArjArchive::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::Arj(arj_archive), password: saved_pw })
			},
			Format::Xar => {
				let (xar_archive, entries) = XarArchive::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::Xar(xar_archive), password: saved_pw })
			},
			Format::Car => {
				let (car_archive, entries) = CarArchive::open(bytes, limits)?;
				Ok(Self { format, entries, inner: Inner::Car(car_archive), password: saved_pw })
			},
		}
	}

	/// Convenience wrapper opening `bytes` as a [`Format::Zip`] archive under
	/// `limits` (for ZIP-based formats such as DOCX, XLSX, ODS, ODT, PPTX,
	/// EPUB, 3MF, and USDZ).
	pub fn open_zip(bytes: &'a [u8], limits: Limits) -> Result<Self, Error> {
		Self::open(bytes, Format::Zip, limits)
	}

	/// The format this archive was opened as.
	pub const fn format(&self) -> Format {
		self.format
	}

	/// All entries in archive order (files, directories, and symlinks).
	pub fn entries(&self) -> &[Entry] {
		&self.entries
	}

	/// Returns `true` if any entry in this archive is encrypted.
	pub fn needs_password(&self) -> bool {
		self.entries.iter().any(|entry| entry.encrypted)
	}

	/// The first regular file entry by archive offset (for formats like USDZ
	/// where the first stored file is the root document).
	pub fn first(&self) -> Option<&Entry> {
		match &self.inner {
			Inner::Zip(archive) => archive
				.entries()
				.iter()
				.enumerate()
				.filter(|(_, entry)| entry.kind() == EntryKind::File)
				.min_by_key(|(_, entry)| entry.offset())
				.and_then(|(idx, _)| self.entries.get(idx)),
			_ => self
				.entries
				.iter()
				.find(|entry| entry.kind == EntryKind::File),
		}
	}

	/// Looks up an entry by normalized `path`, preferring an exact match and
	/// falling back to an ASCII case-insensitive match.
	pub fn find(&self, path: &str) -> Option<&Entry> {
		let path = normalize_path(path);
		self
			.entries
			.iter()
			.find(|entry| entry.path == path)
			.or_else(|| {
				self
					.entries
					.iter()
					.find(|entry| entry.path.eq_ignore_ascii_case(&path))
			})
	}

	/// Reads the entry at `path` under `limits`.
	///
	/// Returns [`Error::NotFound`] if no entry matches `path`.
	pub fn read(&self, path: &str, limits: Limits) -> Result<Cow<'a, [u8]>, Error> {
		self.read_with_password(path, limits, None)
	}

	/// Reads the entry at `path` under `limits`, decrypting with `password`
	/// (or the password supplied to [`Self::open_with_password`]) when needed.
	pub fn read_with_password(
		&self,
		path: &str,
		limits: Limits,
		password: Option<&str>,
	) -> Result<Cow<'a, [u8]>, Error> {
		let entry = self
			.find(path)
			.ok_or_else(|| Error::NotFound(normalize_path(path)))?;
		self.read_entry_with_password(entry, limits, password)
	}

	/// Reads `entry`'s uncompressed bytes under `limits`.
	///
	/// Borrows directly from the archive slice when stored uncompressed, and
	/// allocates when decompression is needed. Directory entries yield an empty
	/// borrowed slice.
	pub fn read_entry(&self, entry: &Entry, limits: Limits) -> Result<Cow<'a, [u8]>, Error> {
		self.read_entry_with_password(entry, limits, None)
	}

	/// Reads `entry`'s uncompressed bytes under `limits`, decrypting with
	/// `password` (or the password supplied to [`Self::open_with_password`])
	/// when the entry is encrypted.
	pub fn read_entry_with_password(
		&self,
		entry: &Entry,
		limits: Limits,
		password: Option<&str>,
	) -> Result<Cow<'a, [u8]>, Error> {
		if entry.kind == EntryKind::Directory {
			return Ok(Cow::Borrowed(&[]));
		}
		let effective_pw = password.or(self.password.as_deref());
		match &self.inner {
			Inner::Zip(archive) => {
				let target = archive
					.entries()
					.get(entry.index)
					.filter(|candidate| candidate.name == entry.path)
					.or_else(|| archive.find(&entry.path))
					.ok_or_else(|| Error::NotFound(entry.path.clone()))?;
				archive.read_with_password(target, limits, effective_pw)
			},
			Inner::Tar(archive) => archive.read_entry(entry.index, limits, &entry.path),
			Inner::SevenZ(archive) => archive
				.read_entry(entry.index, limits, effective_pw)
				.map(Cow::Owned),
			Inner::Rar(archive) => archive.read_entry(entry.index, limits, effective_pw),
			Inner::Cab(archive) => archive.read_entry(entry.index, limits).map(Cow::Owned),
			Inner::Asar(archive) => archive.read_entry(entry.index, limits),
			Inner::Iso(archive) => archive.read_entry(entry.index, limits),
			Inner::Cpio(archive) => archive.read_entry(entry.index, limits),
			Inner::UnixAr(archive) => archive.read_entry(entry.index, limits),
			Inner::Deb(archive) => archive.read_entry(entry.index, limits, &entry.path),
			Inner::Lzh(archive) => archive.read_entry(entry.index, limits),
			Inner::Arj(archive) => archive.read_entry(entry.index, limits),
			Inner::Xar(archive) => archive.read_entry(entry.index, limits),
			Inner::Car(archive) => archive.read_entry(entry.index, limits),
			Inner::Single { data, compressed_len } => {
				check_ratio_and_size(*compressed_len, data.len() as u64, limits, &entry.path)?;
				Ok(Cow::Owned(data.clone()))
			},
		}
	}
}

/// Decompresses a single-stream or compressed-tar format under `limits`; if
/// the decompressed bytes sniff as a tar archive, indexes its tar entries,
/// otherwise exposes a single-member pseudo-archive.
fn open_compressed_stream(
	bytes: &[u8],
	format: Format,
	method: Method,
	limits: Limits,
	password: Option<String>,
) -> Result<Archive<'_>, Error> {
	check_entry_count(1, limits)?;

	let (gzip_name, gzip_modified) = if method == Method::Gzip {
		let info = gzip::header_info(bytes)?;
		check_total_size(info.size, limits)?;
		(info.name, info.modified)
	} else {
		(None, None)
	};

	// Bound stream decompression by max_total_size and max_ratio; individual
	// entry max_entry_size is enforced on read_entry (and on tar entries).
	let stream_limits = Limits { max_entry_size: limits.max_total_size, ..limits };
	let decompressed = match method {
		Method::Gzip => codecs::decompress_gzip(bytes, stream_limits)?,
		Method::Bzip2 => codecs::decompress_bzip2(bytes, stream_limits)?,
		Method::Xz => codecs::decompress_xz(bytes, stream_limits)?,
		Method::Zstd => codecs::decompress_zstd(bytes, stream_limits)?,
		Method::Lzw => codecs::decompress_compress_z(bytes, stream_limits)?,
		Method::Lzma => codecs::decompress_lzma(bytes, stream_limits)?,
		_ => unreachable!(),
	};

	if tar::sniff(&decompressed)
		|| (matches!(
			format,
			Format::TarGz | Format::TarBz2 | Format::TarXz | Format::TarZst | Format::TarZ
		) && (decompressed.is_empty() || decompressed.iter().all(|&b| b == 0)))
	{
		let (tar_archive, entries) = TarArchive::open(Cow::Owned(decompressed), limits)?;
		return Ok(Archive { format, entries, inner: Inner::Tar(tar_archive), password });
	}

	let path = match format {
		Format::Gzip => gzip_name.unwrap_or_default(),
		_ => gzip_name.unwrap_or_else(|| String::from("data")),
	};
	let entry = Entry::new(
		path,
		EntryKind::File,
		decompressed.len() as u64,
		Some(bytes.len() as u64),
		method,
		false,
		gzip_modified,
		None,
		0,
	);
	Ok(Archive {
		format,
		entries: vec![entry],
		inner: Inner::Single { data: decompressed, compressed_len: bytes.len() as u64 },
		password,
	})
}
