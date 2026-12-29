//! Content evidence used by block routing and preview selection. Container
//! magic establishes the envelope but generally not the payload (a ZIP may be a
//! document, model, or workbook).

use std::path::Path;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::FileType;

/// Maximum header the shared detector inspects; hosts may have fewer bytes or
/// none yet.
pub const HEAD_BYTES: usize = 8192;

/// Window for git's NUL heuristic, applied after known file signatures.
pub const BINARY_HEAD_BYTES: usize = 8000;

/// Maximum leading bytes examined for a file's interpreter line.
pub const SHEBANG_HEAD_BYTES: usize = 256;

/// Whether a text editor needs bytes rather than decoded text. UTF-16 BOMs
/// allow NULs; a PDF's metadata can fill the whole head without one.
pub fn sniff_binary(head: &[u8]) -> bool {
	if head.starts_with(b"\xff\xfe") || head.starts_with(b"\xfe\xff") {
		return false;
	}
	FileType::from_signature(head) == Some(FileType::Pdf)
		|| memchr::memchr(0, &head[..head.len().min(BINARY_HEAD_BYTES)]).is_some()
}

impl FileType {
	/// Identifies a file from its leading bytes, without reading a path or
	/// unwrapping a container. No signature is not evidence that a file is text.
	/// Format-specific readers still validate their inputs and can identify
	/// formats with no fixed header.
	pub fn sniff(head: &[u8]) -> Option<Self> {
		let head = &head[..head.len().min(HEAD_BYTES)];
		if let Some(format) = Self::from_signature(head) {
			return Some(format);
		}
		if let Some(format) = Self::from_ftyp(head) {
			return Some(format);
		}
		if let Some(format) = match head {
			[b'S', b'Q', b'L', ..] if head.starts_with(b"SQLite format 3\0") => Some(Self::Sqlite),
			[b'I', b'D', b'A', b'0'..=b'2', 0, 0, ..] => Some(Self::IdaDatabase),
			[b'P', b'K', 3, 4, ..] => Some(zip_payload(head).unwrap_or(Self::Zip)),
			[b'P', b'K', 5, 6, ..] | [b'P', b'K', 7, 8, ..] => Some(Self::Zip),
			[0x1f, 0x8b, 8, ..] => Some(Self::Gzip),
			[0x1f, 0x9d, flags, ..] if (9..=16).contains(&(flags & 0x1f)) => Some(Self::CompressZ),
			[b'B', b'Z', b'h', b'1'..=b'9', 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, ..]
			| [b'B', b'Z', b'h', b'1'..=b'9', 0x17, 0x72, 0x45, 0x38, 0x50, 0x90, ..] => Some(Self::Bzip2),
			[0xfd, b'7', b'z', b'X', b'Z', 0, ..] => Some(Self::Xz),
			[0x28, 0xb5, 0x2f, 0xfd, ..] => Some(Self::Zstd),
			[b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c, ..] => Some(Self::SevenZ),
			[b'R', b'a', b'r', b'!', 0x1a, 7, 0, ..] | [b'R', b'a', b'r', b'!', 0x1a, 7, 1, 0, ..] => {
				Some(Self::Rar)
			},
			[b'M', b'S', b'C', b'F', 0, 0, 0, 0, ..] => Some(Self::Cab),
			[0xed, 0xab, 0xee, 0xdb, ..] => Some(Self::Rpm),
			[b'!', b'<', b'a', b'r', b'c', b'h', b'>', b'\n', ..] => Some(ar_payload(head)),
			[b'x', b'a', b'r', b'!', hi, lo, 0, 1, ..]
				if head.len() >= 28 && u16::from_be_bytes([*hi, *lo]) >= 28 =>
			{
				Some(Self::Xar)
			},
			[b'B', b'O', b'M', b'S', b't', b'o', b'r', b'e', 0, 0, 0, 1, ..] if head.len() >= 32 => {
				Some(Self::Car)
			},
			[0xd4, 0xc3, 0xb2, 0xa1, ..]
			| [0xa1, 0xb2, 0xc3, 0xd4, ..]
			| [0x4d, 0x3c, 0xb2, 0xa1, ..]
			| [0xa1, 0xb2, 0x3c, 0x4d, ..] => Some(Self::Pcap),
			[0x0a, 0x0d, 0x0d, 0x0a, _, _, _, _, 0x4d, 0x3c, 0x2b, 0x1a, ..]
			| [0x0a, 0x0d, 0x0d, 0x0a, _, _, _, _, 0x1a, 0x2b, 0x3c, 0x4d, ..] => Some(Self::PcapNg),
			[b'O', b'b', b'j', 1, ..] => Some(Self::Avro),
			[b'P', b'A', b'R', b'1', ..] => Some(Self::Parquet),
			[b'A', b'R', b'R', b'O', b'W', b'1', 0, 0, ..] => Some(Self::Arrow),
			[0x93, b'N', b'U', b'M', b'P', b'Y', ..] => Some(Self::Npy),
			[b'G', b'G', b'U', b'F', ..] => Some(Self::Gguf),
			[0, b'a', b's', b'm', 1, 0, 0, 0, ..] => Some(Self::Wasm),
			[0x7f, b'E', b'L', b'F', 1 | 2, 1 | 2, 1, ..] => Some(Self::Elf),
			[0xfe, 0xed, 0xfa, 0xce | 0xcf, ..] | [0xce | 0xcf, 0xfa, 0xed, 0xfe, ..] => {
				Some(Self::Dylib)
			},
			[b'M', b'Z', ..] if is_pe(head) => Some(Self::Exe),
			[b'w', b'O', b'F', b'F', ..] if head.len() >= 12 => Some(Self::Woff),
			[b'w', b'O', b'F', b'2', ..] if head.len() >= 12 => Some(Self::Woff2),
			[b't', b't', b'c', b'f', 0, 1 | 2, 0, 0, ..] if head.len() >= 12 => Some(Self::Ttc),
			[b'O', b'T', b'T', b'O', ..] if is_valid_sfnt(head) => Some(Self::Otf),
			[0, 1, 0, 0, ..] | [b't', b'r', b'u', b'e', ..] if is_valid_sfnt(head) => Some(Self::Ttf),
			[b'f', b'L', b'a', b'C', ..] => Some(Self::Flac),
			[b'I', b'D', b'3', 2..=4, ..] => Some(Self::Mp3),
			[b'O', b'g', b'g', b'S', 0, ..] => Some(Self::Ogg),
			[b'c', b'a', b'f', b'f', 0, 1, 0, 0, ..] => Some(Self::Caf),
			[b'M', b'T', b'h', b'd', 0, 0, 0, 6, 0, 0..=2, ..] if head.len() >= 14 => Some(Self::Midi),
			[0x1a, 0x45, 0xdf, 0xa3, ..] => Some(ebml_video(head)),
			[b'R', b'I', b'F', b'F', _, _, _, _, b'A', b'V', b'I', b' ', ..] => Some(Self::Avi),
			[b'R', b'I', b'F', b'F', _, _, _, _, b'A', b'C', b'O', b'N', ..] => Some(Self::Ani),
			[b'F', b'O', b'R', b'M', _, _, _, _, b'A', b'I', b'F', b'F' | b'C', ..] => {
				Some(Self::Aiff)
			},
			[b'g', b'l', b'T', b'F', 1 | 2, 0, 0, 0, ..] => Some(Self::Glb),
			[b'P', b'X', b'R', b'-', b'U', b'S', b'D', b'C', ..] => Some(Self::Usdc),
			[b'L', b'A', b'S', b'F', ..] => Some(Self::Las),
			[b'K', b'a', b'y', b'd', ..] if head.starts_with(b"Kaydara FBX Binary  \0") => {
				Some(Self::Fbx)
			},
			[b'b', b'p', b'l', b'i', b's', b't', a, b, ..]
				if head.len() >= 32 && a.is_ascii_digit() && b.is_ascii_digit() =>
			{
				Some(Self::Plist)
			},
			[b'F', b'U', b'J', b'I', ..] if head.starts_with(b"FUJIFILMCCD-RAW ") => Some(Self::Raw),
			[b'I', b'I', 42, 0, _, _, _, _, b'C', b'R', ..]
			| [b'I', b'I', b'R', b'O' | b'S', ..]
			| [b'I', b'I', b'U', 0, ..] => Some(Self::Raw),
			[b'I', b'I', 42, 0, a, b, c, d, ..] | [b'M', b'M', 0, 42, a, b, c, d, ..]
				if (*a | *b | *c | *d) != 0 =>
			{
				Some(Self::Tiff)
			},
			[b'8', b'B', b'P', b'S', 0, 1 | 2, 0, 0, 0, 0, 0, 0, ..] => Some(Self::Psd),
			[b'i', b'c', b'n', b's', a, b, c, d, ..] if u32::from_be_bytes([*a, *b, *c, *d]) >= 8 => {
				Some(Self::Icns)
			},
			[b'D', b'D', b'S', b' ', 0x7c, 0, 0, 0, ..] => Some(Self::Dds),
			[0xab, b'K', b'T', b'X', b' ', b'1', b'1', 0xbb, b'\r', b'\n', 0x1a, b'\n', ..] => {
				Some(Self::Ktx)
			},
			[0xab, b'K', b'T', b'X', b' ', b'2', b'0', 0xbb, b'\r', b'\n', 0x1a, b'\n', ..] => {
				Some(Self::Ktx2)
			},
			[b'q', b'o', b'i', b'f', ..] if head.len() >= 14 => Some(Self::Qoi),
			[b'f', b'a', b'r', b'b', b'f', b'e', b'l', b'd', ..] if head.len() >= 16 => {
				Some(Self::Farbfeld)
			},
			[0x76, 0x2f, 0x31, 0x01, ..] => Some(Self::Exr),
			[0, 0, 0, 12, b'J', b'X', b'L', b' ', 0x0d, 0x0a, 0x87, 0x0a, ..] | [0xff, 0x0a, ..] => {
				Some(Self::Jxl)
			},
			[0, 0, 0, 12, b'j', b'P', b' ', b' ', 0x0d, 0x0a, 0x87, 0x0a, ..]
			| [0xff, 0x4f, 0xff, 0x51, ..] => Some(Self::Jp2),
			[b'#', b'?', b'R', ..]
				if head.starts_with(b"#?RADIANCE\n") || head.starts_with(b"#?RGBE\n") =>
			{
				Some(Self::Hdr)
			},
			[b'p', b'l', b'y', b'\n', ..] | [b'p', b'l', b'y', b'\r', b'\n', ..] => Some(Self::Ply),
			_ if is_fat_macho(head) => Some(Self::Dylib),
			_ if head.starts_with(&ASF_HEADER_GUID) => Some(Self::Asf),
			_ if head.starts_with(&SHELL_LINK_CLSID) => Some(Self::Lnk),
			_ if head.get(257..262) == Some(b"ustar") => Some(Self::Tar),
			_ => None,
		} {
			return Some(format);
		}
		let text = head
			.strip_prefix(b"\xef\xbb\xbf")
			.unwrap_or(head)
			.trim_ascii_start();
		if text.starts_with(b"{\\rtf") {
			return Some(Self::Rtf);
		}
		if text.starts_with(b"#VRML V2.0") {
			return Some(Self::Vrml);
		}
		if text.starts_with(b"#X3D V3.") || text.starts_with(b"#X3D V4.") {
			return Some(Self::X3dv);
		}
		if text.starts_with(b"#usda ") {
			return Some(Self::Usda);
		}
		if text.starts_with(b"<") {
			let root = Self::from_xml_root(text)?;
			// Prose or source can start with inline markup; only a specific
			// format's root element or an explicit XML declaration is identifying.
			// Never auto-open active HTML from this evidence.
			return (root != Self::Xml || text.starts_with(b"<?xml")).then_some(root);
		}
		if text.starts_with(b"{") {
			// Borrow the cells' JSON rather than allocating the notebook's cells
			// and outputs.
			#[derive(Deserialize)]
			struct Notebook<'a> {
				nbformat: u32,
				#[serde(borrow)]
				cells:    &'a RawValue,
			}
			if let Ok(nb) = serde_json::from_slice::<Notebook<'_>>(text)
				&& nb.nbformat >= 4
				&& nb.cells.get().starts_with('[')
			{
				return Some(Self::Ipynb);
			}
		}
		if matches!(text.first(), Some(b'{' | b'[')) {
			crate::profile::sniff(text)
		} else {
			None
		}
	}

	/// Identifies an ISO base media file by its major and compatible `ftyp`
	/// brands. Ignore the minor version and bytes past the box; an AVIF
	/// compatible brand beats HEIF's generic `mif1`, and a specific image brand
	/// beats the generic `isom` container.
	pub fn from_ftyp(head: &[u8]) -> Option<Self> {
		if head.get(4..8) != Some(b"ftyp") {
			return None;
		}
		let size = u32::from_be_bytes(*head.first_chunk()?) as usize;
		let end = if size == 0 {
			head.len()
		} else {
			head.len().min(size)
		};
		let brands = head.get(8..end)?.as_chunks::<4>().0;
		let major = brands.first()?;
		let mut heif = false;
		for (i, brand) in brands.iter().enumerate() {
			if i == 1 {
				continue;
			}
			match brand {
				b"crx " => return Some(Self::Raw),
				b"avif" | b"avis" => return Some(Self::Avif),
				b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"hevm" | b"hevs"
				| b"mif1" | b"msf1" => heif = true,
				_ => {},
			}
		}
		if heif {
			return Some(Self::Heif);
		}
		match major {
			b"M4A " | b"M4B " | b"M4P " | b"M4R " => Some(Self::M4a),
			b"qt  " => Some(Self::Mov),
			b"isom" | b"iso2" | b"iso3" | b"iso4" | b"iso5" | b"iso6" | b"M4V " | b"M4VH"
			| b"M4VP" | b"av01" | b"avc1" | b"dash" | b"f4v " => Some(Self::Mp4),
			_ if major.starts_with(b"mp4")
				|| major.starts_with(b"3gp")
				|| major.starts_with(b"3g2") =>
			{
				Some(Self::Mp4)
			},
			_ => None,
		}
	}

	/// Resolves available evidence: strong byte signature, specific declared
	/// MIME, then name. A name or MIME describing the contents of a recognized
	/// container refines its outer type; binary bytes refute an unconfirmed text
	/// hint.
	pub fn detect(path: &Path, declared: Option<&str>, head: &[u8]) -> Option<Self> {
		let named = Self::from_path(path);
		let declared = declared.and_then(Self::from_mime);
		let hint = match (named, declared) {
			(Some(name), Some(decl))
				if decl == Self::Binary || decl == Self::PlainText || decl.mime() == name.mime() =>
			{
				Some(name)
			},
			(name, decl) => decl.or(name),
		};
		match Self::sniff(head) {
			Some(signature) => Some(signature.refine(hint)),
			None if !head.is_empty() && sniff_binary(head) => hint.filter(|h| !h.is_text()),
			None => hint,
		}
	}

	/// The canonical language token from the shebang of a file whose name
	/// does not identify a type; used by file editors and previews.
	pub fn shebang_language(path: &Path, head: &[u8]) -> Option<&'static str> {
		let head = &head[..head.len().min(SHEBANG_HEAD_BYTES)];
		let kind = Self::from_shebang(head)?;
		if Self::from_path(path).is_some() {
			return None;
		}
		kind.extension()
	}

	/// The script language an interpreter line names (`#!/bin/bash`,
	/// `#!/usr/bin/env -S python3 -u`), for files whose name says nothing.
	/// A head without one is no evidence.
	pub fn from_shebang(head: &[u8]) -> Option<Self> {
		fn basename(word: &str) -> &str {
			word.rsplit(['/', '\\']).next().unwrap_or(word)
		}
		let line = head.strip_prefix(b"#!")?;
		let line = &line[..memchr::memchr(b'\n', line).unwrap_or(line.len())];
		let mut words = std::str::from_utf8(line).ok()?.split_ascii_whitespace();
		let mut program = basename(words.next()?);
		if program == "env" {
			// `env -S prog args`, `env VAR=1 prog`: the first plain word runs.
			program = basename(words.find(|w| !w.starts_with('-') && !w.contains('='))?);
		}
		// `python3.12`, `ruby2.7`, `lua5.4` run the language of their stem.
		let stem = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
		Some(match stem {
			"sh" | "dash" | "ash" | "ksh" | "mksh" | "pdksh" | "yash" => Self::Shell,
			"bash" => Self::Bash,
			"zsh" => Self::Zsh,
			"fish" => Self::Fish,
			// `uv run --script` runs a Python script with inline dependencies.
			"python" | "pypy" | "uv" => Self::Python,
			"node" | "nodejs" => Self::JavaScript,
			"deno" | "bun" | "tsx" | "ts-node" => Self::TypeScript,
			"ruby" => Self::Ruby,
			"perl" => Self::Perl,
			"php" => Self::Php,
			"lua" | "luajit" => Self::Lua,
			"pwsh" | "powershell" => Self::PowerShell,
			"Rscript" => Self::R,
			"julia" => Self::Julia,
			"elixir" => Self::Elixir,
			_ => return None,
		})
	}

	/// Refines an envelope signature without allowing a conflicting name to
	/// override the bytes.
	pub const fn refine(self, hint: Option<Self>) -> Self {
		let Some(hint) = hint else { return self };
		let compatible = match hint.container() {
			Some(outer) if outer as usize == self as usize => true,
			_ => matches!(
				(self, hint),
				(Self::Zip | Self::Xml, Self::Amf)
					| (Self::Xlsx, Self::Xlsm)
					| (Self::Mp4, Self::Aac)
					| (Self::Elf, Self::SharedObject | Self::ObjectFile | Self::NodeAddon | Self::Cubin)
					| (Self::Dylib, Self::ObjectFile | Self::NodeAddon)
					| (Self::Exe, Self::Dll | Self::Sys | Self::NodeAddon)
					| (Self::Tiff, Self::Raw)
			),
		};
		if compatible { hint } else { self }
	}
}

const ASF_HEADER_GUID: [u8; 16] =
	[0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0x00, 0xaa, 0x00, 0x62, 0xce, 0x6c];

const SHELL_LINK_CLSID: [u8; 20] = [
	0x4c, 0x00, 0x00, 0x00, 0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00,
	0x00, 0x00, 0x00, 0x46,
];

fn is_pe(head: &[u8]) -> bool {
	let Some(off) = head
		.get(0x3c..0x40)
		.and_then(|b| b.first_chunk::<4>())
		.map(|b| u32::from_le_bytes(*b) as usize)
	else {
		return false;
	};
	off >= 4 && head.get(off..off + 4) == Some(b"PE\0\0")
}

fn is_fat_macho(head: &[u8]) -> bool {
	let Some(&magic) = head.first_chunk::<4>() else {
		return false;
	};
	let Some(&raw_count) = head.get(4..8).and_then(|b| b.first_chunk::<4>()) else {
		return false;
	};
	let (is_64, big) = match magic {
		[0xca, 0xfe, 0xba, 0xbe] => (false, true),
		[0xbe, 0xba, 0xfe, 0xca] => (false, false),
		[0xca, 0xfe, 0xba, 0xbf] => (true, true),
		[0xbf, 0xba, 0xfe, 0xca] => (true, false),
		_ => return false,
	};
	let count = if big {
		u32::from_be_bytes(raw_count)
	} else {
		u32::from_le_bytes(raw_count)
	};
	// Java `.class` files start with `0xcafebabe` + minor (u16) + major (>= 45).
	let max_arch = if is_64 { 64 } else { 44 };
	if count == 0 || count > max_arch {
		return false;
	}
	let entry_size = if is_64 { 32 } else { 20 };
	if head.len() >= 8 + entry_size {
		let read = |at: usize| {
			let b = *head.get(at..at + 4)?.first_chunk::<4>()?;
			Some(if big {
				u32::from_be_bytes(b)
			} else {
				u32::from_le_bytes(b)
			})
		};
		let align_off = if is_64 { 32 } else { 24 };
		if read(8).unwrap_or(0) == 0 || read(align_off).unwrap_or(32) > 31 {
			return false;
		}
	}
	true
}

fn is_valid_sfnt(head: &[u8]) -> bool {
	if head.len() < 12 {
		return false;
	}
	let num_tables = u16::from_be_bytes([head[4], head[5]]);
	if !(1..=512).contains(&num_tables) {
		return false;
	}
	let es = num_tables.ilog2() as u16;
	let sr = (1u16 << es) * 16;
	let rs = num_tables * 16 - sr;
	if u16::from_be_bytes([head[6], head[7]]) != sr
		|| u16::from_be_bytes([head[8], head[9]]) != es
		|| u16::from_be_bytes([head[10], head[11]]) != rs
	{
		return false;
	}
	head.len() < 16 || head[12..16].iter().all(|&b| (0x20..=0x7e).contains(&b))
}

fn ebml_video(head: &[u8]) -> FileType {
	let window = &head[..head.len().min(64)];
	for (i, pair) in window.array_windows::<2>().enumerate() {
		if pair == &[0x42, 0x82]
			&& let Some(&vint) = window.get(i + 2)
			&& vint >= 0x80
		{
			let len = usize::from(vint & 0x7f);
			if let Some(doc_type) = window.get(i + 3..i + 3 + len) {
				let trimmed = doc_type.strip_suffix(&[0]).unwrap_or(doc_type);
				if trimmed.eq_ignore_ascii_case(b"webm") {
					return FileType::Webm;
				}
			}
		}
	}
	FileType::Mkv
}

fn ar_payload(head: &[u8]) -> FileType {
	if head.len() >= 68 && &head[66..68] == b"`\n" {
		let member = head[8..24].trim_ascii_end();
		if member.strip_suffix(b"/").unwrap_or(member) == b"debian-binary" {
			return FileType::Deb;
		}
	}
	FileType::UnixAr
}

/// Identifying evidence from the first local member only (no decompression, no
/// body search).
fn zip_payload(head: &[u8]) -> Option<FileType> {
	let len = u16::from_le_bytes(*head.get(26..)?.first_chunk()?) as usize;
	let extra = u16::from_le_bytes(*head.get(28..)?.first_chunk()?) as usize;
	let name = head.get(30..30 + len)?;
	match name {
		b"word/document.xml" => Some(FileType::Docx),
		b"ppt/presentation.xml" => Some(FileType::Pptx),
		b"xl/workbook.xml" => Some(FileType::Xlsx),
		b"mimetype" if head.get(8..10) == Some(&[0, 0]) => {
			let size = u32::from_le_bytes(*head.get(18..)?.first_chunk()?) as usize;
			let body = head.get(30 + len + extra..)?.get(..size)?;
			let kind = FileType::from_mime(std::str::from_utf8(body).ok()?)?;
			matches!(kind, FileType::Epub | FileType::Odt | FileType::Odp | FileType::Ods)
				.then_some(kind)
		},
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn nul_bytes_mean_binary_except_in_utf16() {
		assert!(sniff_binary(b"ab\0cd"));
		assert!(!sniff_binary(b"plain text\n"));
		assert!(!sniff_binary(b"\xff\xfea\0b\0"));
		assert!(!sniff_binary(b"\xfe\xff\0a\0b"));
		let mut late = vec![b'a'; BINARY_HEAD_BYTES];
		late.push(0);
		assert!(!sniff_binary(&late));
		assert!(sniff_binary(b"%PDF-1.4\n<?xpacket?>"));
	}

	#[test]
	fn byte_evidence_wins_over_names_and_declared_types() {
		assert_eq!(
			FileType::detect("song.mp3".as_ref(), Some("video/mp4"), b"SQLite format 3\0rest"),
			Some(FileType::Sqlite)
		);
		assert_eq!(
			FileType::detect("photo.png".as_ref(), None, b"<?xml version='1.0'?><svg/>"),
			Some(FileType::Svg)
		);
		assert_eq!(
			FileType::detect("sample".as_ref(), Some("IMAGE/JPEG; q=1"), b""),
			Some(FileType::Jpeg)
		);
	}

	#[test]
	fn wrappers_refine_compatible_hints_only() {
		let zip = b"PK\x03\x04";
		assert_eq!(FileType::detect("memo.DOCX".as_ref(), None, zip), Some(FileType::Docx));
		assert_eq!(FileType::detect("song.mp3".as_ref(), None, zip), Some(FileType::Zip));
		assert_eq!(
			FileType::detect("figure.svgz".as_ref(), None, b"\x1f\x8b\x08"),
			Some(FileType::Svgz)
		);
		// An `.xlsm` workbook whose first ZIP member is `xl/workbook.xml` refines
		// `Xlsx` to `Xlsm`.
		let mut xlsm = b"PK\x03\x04".to_vec();
		xlsm.extend([0; 22]);
		xlsm.extend(15u16.to_le_bytes());
		xlsm.extend([0, 0]);
		xlsm.extend(b"xl/workbook.xml");
		assert_eq!(FileType::detect("macro.xlsm".as_ref(), None, &xlsm), Some(FileType::Xlsm));
		// Binary bytes refute unconfirmed text hints (`.html`, `.csv`, `.ipynb`,
		// `.cpuprofile`, `.sqbpro`), while UTF-16 BOM text and empty files keep
		// their hint.
		let garbage = b"\x00\x01\x02\x03binary";
		for name in ["index.html", "table.csv", "note.ipynb", "run.cpuprofile", "shop.sqbpro"] {
			assert_eq!(FileType::detect(name.as_ref(), None, garbage), None, "{name}");
		}
		assert_eq!(FileType::detect("new.ipynb".as_ref(), None, b""), Some(FileType::Ipynb));
		assert_eq!(
			FileType::detect("utf16.csv".as_ref(), None, b"\xff\xfea\0,\0b\0"),
			Some(FileType::Csv)
		);
		// Base64 text starting with `BZh1` is not mistaken for bzip2.
		assert_eq!(FileType::sniff(b"BZh1base64payload=="), None);
		assert_eq!(FileType::sniff(b"BZh9\x31\x41\x59\x26\x53\x59"), Some(FileType::Bzip2));
		// Packet captures, fonts, executables, and Binary Ninja SQLite databases.
		assert_eq!(FileType::sniff(&[0xd4, 0xc3, 0xb2, 0xa1, 2, 0, 4, 0]), Some(FileType::Pcap));
		assert_eq!(
			FileType::sniff(&[0x0a, 0x0d, 0x0d, 0x0a, 28, 0, 0, 0, 0x4d, 0x3c, 0x2b, 0x1a]),
			Some(FileType::PcapNg)
		);
		assert_eq!(
			FileType::detect("target.bndb".as_ref(), None, b"SQLite format 3\0rest"),
			Some(FileType::BinjaDatabase)
		);
		assert_eq!(
			FileType::detect("libfoo.so".as_ref(), None, b"\x7fELF\x02\x01\x01\0"),
			Some(FileType::SharedObject)
		);
		assert_eq!(FileType::sniff(b"\xca\xfe\xba\xbe\0\0\0\x02"), Some(FileType::Dylib));
		assert_eq!(FileType::sniff(b"\xca\xfe\xba\xbe\0\0\0\x3d"), None);
	}

	#[test]
	fn interpreter_lines_name_the_script_language() {
		for (head, kind) in [
			(&b"#!/bin/bash\nset -e\n"[..], Some(FileType::Bash)),
			(b"#!/usr/bin/env bash\r\necho", Some(FileType::Bash)),
			(b"#! /bin/sh -eu\n", Some(FileType::Shell)),
			(b"#!/usr/bin/env -S python3.12 -u\n", Some(FileType::Python)),
			(b"#!/usr/bin/env -S uv run --script\n", Some(FileType::Python)),
			(b"#!/usr/bin/env FOO=1 node\n", Some(FileType::JavaScript)),
			(b"#!/usr/local/bin/zsh", Some(FileType::Zsh)),
			(b"#!/usr/bin/env\n", None),
			(b"#!/usr/bin/awkward\n", None),
			(b"echo #!/bin/bash\n", None),
			(b"", None),
		] {
			assert_eq!(FileType::from_shebang(head), kind, "{}", String::from_utf8_lossy(head));
		}
	}

	#[test]
	fn extensionless_notebook_needs_top_level_cells_and_version() {
		assert_eq!(
			FileType::sniff(br#"{"cells":[],"metadata":{},"nbformat":4}"#),
			Some(FileType::Ipynb)
		);
		assert_eq!(FileType::sniff(br#"{"metadata":{"cells":[],"nbformat":4}}"#), None);
		assert_eq!(FileType::sniff(br#"{"cells":"text","nbformat":4}"#), None);
	}
}
