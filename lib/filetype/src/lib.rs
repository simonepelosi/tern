//! File identity without opening the file. [`FileType`] describes a format, not
//! a promise that a particular decoder, editor or OS can handle it. Use
//! [`FileType::from_path`] when only a name is available; a parser that has the
//! bytes can confirm or override that hint.
//!
//! ```
//! use stencil_filetype::FileType;
//!
//! let jpeg = FileType::from_name(b"scan.JPEG").unwrap();
//! assert_eq!(jpeg.mime(), "image/jpeg");
//! assert_eq!(FileType::from_mime("image/jpeg; name=scan.jpg"), Some(jpeg));
//! ```

use std::{path::Path, sync::LazyLock};

use stencil_hash::HashMap;

pub mod clipboard;
mod detect;
pub mod mime;
mod profile;
pub use detect::{BINARY_HEAD_BYTES, HEAD_BYTES, SHEBANG_HEAD_BYTES, sniff_binary};

/// The broad family a format belongs to, independent of how a client displays
/// it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Class {
	/// Raster or vector picture.
	Image,
	/// Moving picture.
	Video,
	/// Recorded audio or musical sequence.
	Audio,
	/// Formatted prose, markup or mail.
	Document,
	/// Spreadsheet or tabular data.
	Table,
	/// Slide deck.
	Presentation,
	/// Unformatted text.
	Text,
	/// Source code.
	Code,
	/// Executable script.
	Script,
	/// Structured data.
	Data,
	/// Tool configuration or build instructions.
	Config,
	/// Database.
	Database,
	/// Archive, compressed stream or disk image.
	Archive,
	/// 3D geometry or scene.
	Model,
	/// Typeface.
	Font,
	/// Compiled code.
	Executable,
	/// Diagram source.
	Diagram,
}

struct Record {
	class:    Class,
	label:    &'static str,
	encoding: Encoding,
	exts:     &'static [&'static str],
	mimes:    &'static [&'static str],
	names:    &'static [&'static str],
}

#[derive(Clone, Copy)]
enum Encoding {
	Text,
	Binary,
	Mixed,
}

macro_rules! file_types {
	($($id:ident: $class:ident, $label:literal, $text:ident,
		[$($ext:literal),* $(,)?], [$($mime:expr),* $(,)?], [$($name:literal),* $(,)?];)*) => {
		/// A known format or named file convention, shared by viewers, codecs and transport.
		#[allow(clippy::doc_markdown, reason = "display labels double as variant docs")]
		#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
		pub enum FileType { $(#[doc = $label] $id,)* }

		const RECORDS: &[Record] = &[$(Record {
			class: Class::$class, label: $label, encoding: file_types!(@encoding $text),
			exts: &[$($ext),*], mimes: &[$($mime),*], names: &[$($name),*],
		},)*];

		impl FileType {
			/// Every catalog entry, in canonical MIME lookup order.
			pub const ALL: &'static [Self] = &[$(Self::$id,)*];
		}
	};
	(@encoding text) => { Encoding::Text };
	(@encoding binary) => { Encoding::Binary };
	(@encoding mixed) => { Encoding::Mixed };
}

include!("table.rs");

impl FileType {
	const fn record(self) -> &'static Record {
		&RECORDS[self as usize]
	}

	/// The format's family (for grouping files or choosing a preview).
	pub const fn class(self) -> Class {
		self.record().class
	}

	/// Human-readable kind for a file listing.
	pub const fn label(self) -> &'static str {
		self.record().label
	}

	/// Whether the file normally contains text rather than binary data.
	pub const fn is_text(self) -> bool {
		matches!(self.record().encoding, Encoding::Text)
	}

	/// Whether a text-only consumer can skip the file without inspecting its
	/// contents. Formats with both text and binary encodings satisfy neither
	/// predicate.
	pub const fn is_binary(self) -> bool {
		matches!(self.record().encoding, Encoding::Binary)
	}

	/// Recognized suffixes without a leading dot, preferred suffix first.
	pub const fn extensions(self) -> &'static [&'static str] {
		self.record().exts
	}

	/// Preferred suffix for a generated filename; named conventions may have
	/// none.
	pub const fn extension(self) -> Option<&'static str> {
		match self.extensions().first() {
			Some(&ext) => Some(ext),
			None => None,
		}
	}

	/// Specific MIME types, canonical spelling first; empty when none is known.
	pub const fn mimes(self) -> &'static [&'static str] {
		self.record().mimes
	}

	/// Canonical media type, or a generic text/binary type if there isn't a
	/// specific one.
	pub const fn mime(self) -> &'static str {
		match self.mimes().first() {
			Some(&mime) => mime,
			None if self.is_text() => "text/plain",
			None => "application/octet-stream",
		}
	}

	/// The underlying language or structured-data syntax a named convention is
	/// written in (`self` when it defines its own syntax).
	pub const fn syntax(self) -> Self {
		match self {
			Self::PackageJson
			| Self::NpmLock
			| Self::FlakeLock
			| Self::GeoJson
			| Self::WebManifest
			| Self::SourceMap
			| Self::Har
			| Self::Ipynb
			| Self::Gltf
			| Self::CpuProfile
			| Self::FirefoxProfile
			| Self::SpeedscopeProfile
			| Self::TraceProfile => Self::Json,
			Self::BunLock => Self::Jsonc,
			Self::CargoToml | Self::CargoLock | Self::PoetryLock => Self::Toml,
			Self::Compose | Self::GitHubWorkflow | Self::PnpmLock => Self::Yaml,
			Self::GitModules
			| Self::GitConfig
			| Self::EditorConfig
			| Self::Npmrc
			| Self::Yarnrc
			| Self::DesktopEntry => Self::Ini,
			Self::Collada | Self::X3d | Self::Sqbpro => Self::Xml,
			Self::Rakefile => Self::Ruby,
			_ => self,
		}
	}

	/// The inner format of a single-stream compressed convention (`Svgz` →
	/// `Svg`, `TarGz` → `Tar`, `ObjGz` → `Obj`, …).
	pub const fn unwrapped(self) -> Option<Self> {
		Some(match self {
			Self::Svgz => Self::Svg,
			Self::ManGz => Self::Man,
			Self::PprofGz => Self::Pprof,
			Self::TarGz | Self::TarBz2 | Self::TarXz | Self::TarZst | Self::TarZ => Self::Tar,
			Self::ObjGz => Self::Obj,
			Self::PlyGz => Self::Ply,
			Self::VrmlGz => Self::Vrml,
			Self::X3dvGz => Self::X3dv,
			Self::StlGz => Self::Stl,
			Self::GltfGz => Self::Gltf,
			Self::GlbGz => Self::Glb,
			Self::FbxGz => Self::Fbx,
			Self::UsdGz => Self::Usd,
			Self::UsdaGz => Self::Usda,
			Self::UsdcGz => Self::Usdc,
			Self::ThreeDsGz => Self::ThreeDs,
			Self::ColladaGz => Self::Collada,
			Self::ThreeMfGz => Self::ThreeMf,
			Self::AmfGz => Self::Amf,
			Self::X3dGz => Self::X3d,
			Self::OffGz => Self::Off,
			Self::XyzGz => Self::Xyz,
			Self::PtsGz => Self::Pts,
			Self::PcdGz => Self::Pcd,
			Self::LasGz => Self::Las,
			_ => return None,
		})
	}

	/// The outer byte container or compression envelope a packaged format uses
	/// on disk (`Docx` → `Zip`, `TarGz` / `Svgz` → `Gzip`, `Deb` → `UnixAr`, …).
	pub const fn container(self) -> Option<Self> {
		Some(match self {
			Self::Svgz
			| Self::ManGz
			| Self::PprofGz
			| Self::TarGz
			| Self::ObjGz
			| Self::PlyGz
			| Self::VrmlGz
			| Self::X3dvGz
			| Self::StlGz
			| Self::GltfGz
			| Self::GlbGz
			| Self::FbxGz
			| Self::UsdGz
			| Self::UsdaGz
			| Self::UsdcGz
			| Self::ThreeDsGz
			| Self::ColladaGz
			| Self::ThreeMfGz
			| Self::AmfGz
			| Self::X3dGz
			| Self::OffGz
			| Self::XyzGz
			| Self::PtsGz
			| Self::PcdGz
			| Self::LasGz => Self::Gzip,
			Self::TarBz2 => Self::Bzip2,
			Self::TarXz => Self::Xz,
			Self::TarZst => Self::Zstd,
			Self::TarZ => Self::CompressZ,
			Self::Deb => Self::UnixAr,
			Self::Docx
			| Self::Xlsx
			| Self::Xlsm
			| Self::Pptx
			| Self::Odt
			| Self::Ods
			| Self::Odp
			| Self::Epub
			| Self::ThreeMf
			| Self::Usdz
			| Self::Npz
			| Self::PyTorch
			| Self::Jar
			| Self::War
			| Self::Ear
			| Self::Wheel
			| Self::Apk
			| Self::Aar
			| Self::Ipa
			| Self::Xpi
			| Self::Vsix
			| Self::NuPkg
			| Self::Cbz
			| Self::Crx
			| Self::Egg
			| Self::Kmz => Self::Zip,
			Self::Opus => Self::Ogg,
			Self::M4a => Self::Mp4,
			Self::Wmv | Self::Wma => Self::Asf,
			Self::Otc => Self::Ttc,
			Self::Illustrator => Self::Pdf,
			Self::BinjaDatabase => Self::Sqlite,
			Self::Collada | Self::X3d | Self::Sqbpro | Self::Xslt | Self::Xhtml | Self::Plist => {
				Self::Xml
			},
			_ => return None,
		})
	}

	/// Recognizes common fixed file signatures without parsing or relying on a
	/// filename. `None` means inconclusive: decoder-specific probes still
	/// recognize other formats.
	pub fn from_signature(head: &[u8]) -> Option<Self> {
		match head {
			[b'\x89', b'P', b'N', b'G', b'\r', b'\n', b'\x1a', b'\n', ..] => Some(Self::Png),
			[0xff, 0xd8, 0xff, ..] => Some(Self::Jpeg),
			[b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some(Self::Gif),
			[b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some(Self::Webp),
			[b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => Some(Self::Wav),
			[b'%', b'P', b'D', b'F', b'-', ..] => Some(Self::Pdf),
			[b'B', b'M', ..]
				if head.len() >= 26
					&& matches!(
						head.get(14..18),
						Some([12 | 16 | 40 | 52 | 56 | 64 | 108 | 124, 0, 0, 0])
					) =>
			{
				Some(Self::Bmp)
			},
			_ => None,
		}
	}

	/// Identifies a specific XML vocabulary (`svg`, `COLLADA`, `X3D`, `amf`,
	/// `plist`, `sqlb_project`) from its root element, falling back to generic
	/// [`Self::Xml`]. A nested `<svg>` does not type its document. A root not
	/// found within the first 8 KiB gives no hint.
	pub fn from_xml_root(bytes: &[u8]) -> Option<Self> {
		let root = stencil_xml::RootTag::sniff(&bytes[..bytes.len().min(8192)])?;
		let tag = root.tag_name();
		let qualified = root.qualified_name();
		Some(if tag.name() == "svg" && matches!(tag.namespace(), None | Some(stencil_xml::SVG_NS)) {
			Self::Svg
		} else if qualified == "COLLADA" {
			Self::Collada
		} else if qualified == "X3D" {
			Self::X3d
		} else if qualified.eq_ignore_ascii_case("amf") {
			Self::Amf
		} else if qualified == "plist" {
			Self::Plist
		} else if qualified == "sqlb_project" {
			Self::Sqbpro
		} else {
			Self::Xml
		})
	}

	/// Looks up a suffix without its leading dot, including compound suffixes
	/// (`tar.gz`).
	pub fn from_extension(ext: &str) -> Option<Self> {
		lookup(&EXTENSIONS, ext.as_bytes())
	}

	/// Looks up the case-insensitive MIME essence, ignoring parameters.
	pub fn from_mime(mime: &str) -> Option<Self> {
		lookup(&MIMES, mime::essence(mime).as_bytes())
	}

	/// Identifies an embedded resource hint: a data URL's declared type, a MIME
	/// type or a filename.
	pub fn from_resource_name(name: &str) -> Option<Self> {
		if let Some(data) = name.strip_prefix("data:") {
			return Self::from_mime(data.split([',', ';']).next()?);
		}
		Self::from_mime(name).or_else(|| Self::from_name(name.rsplit(['/', '\\']).next()?.as_bytes()))
	}

	/// Looks up a basename (including non-UTF-8 names): whole name, then longest
	/// known suffix.
	pub fn from_name(name: &[u8]) -> Option<Self> {
		if let Some(known) = lookup(&NAMES, name) {
			return Some(known);
		}
		if starts(name, b"dockerfile.") || ends(name, b".dockerfile") {
			return Some(Self::Dockerfile);
		}
		if starts(name, b".env.") {
			return Some(Self::Dotenv);
		}
		if starts(name, b"tsconfig.") && ends(name, b".json") {
			return Some(Self::Jsonc);
		}
		// Only separators that could introduce a registered suffix matter. A
		// leading dot introduces a hidden filename, not an extension (`.png` is
		// not a PNG).
		let tail = name.len().saturating_sub(MAX_KEY + 1).max(1);
		if let Some(bytes) = name.get(tail..) {
			for (i, &b) in bytes.iter().enumerate() {
				if b == b'.'
					&& let Some(kind) = lookup(&EXTENSIONS, &bytes[i + 1..])
				{
					return Some(kind);
				}
			}
		}
		(starts(name, b"readme.") || starts(name, b"license.")).then_some(Self::PlainText)
	}

	/// Looks up a path, including conventions specific to a directory such as
	/// `.git/info/exclude`.
	pub fn from_path(path: &Path) -> Option<Self> {
		let name = path.file_name()?.as_encoded_bytes();
		let in_dir = |dir: &[u8], parent: &[u8]| {
			let Some(p) = path.parent() else { return false };
			p.file_name()
				.is_some_and(|n| n.as_encoded_bytes().eq_ignore_ascii_case(dir))
				&& p
					.parent()
					.and_then(Path::file_name)
					.is_some_and(|n| n.as_encoded_bytes().eq_ignore_ascii_case(parent))
		};
		if path
			.extension()
			.is_some_and(|ext| ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml"))
			&& in_dir(b"workflows", b".github")
		{
			return Some(Self::GitHubWorkflow);
		}
		if name.eq_ignore_ascii_case(b"exclude") && in_dir(b"info", b".git") {
			return Some(Self::GitIgnore);
		}
		if name.eq_ignore_ascii_case(b"attributes") && in_dir(b"info", b".git") {
			return Some(Self::GitAttributes);
		}
		Self::from_name(name)
	}
}

/// The HTTP media type of a static resource. File servers type the suffix, not
/// special basenames or editor conventions; unknown resources stay opaque
/// (`nosniff`).
pub fn http_content_type(path: &Path) -> &'static str {
	let Some(kind) = path
		.extension()
		.and_then(|e| e.to_str())
		.and_then(FileType::from_extension)
	else {
		return "application/octet-stream";
	};
	match kind.mime() {
		mime::TEXT_HTML => mime::HTTP_TEXT_HTML,
		"text/javascript" => "text/javascript; charset=utf-8",
		"text/css" => "text/css; charset=utf-8",
		"text/csv" => "text/csv; charset=utf-8",
		mime::TEXT_PLAIN => mime::HTTP_TEXT_PLAIN,
		mime => mime,
	}
}

fn starts(value: &[u8], prefix: &[u8]) -> bool {
	value
		.get(..prefix.len())
		.is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

fn ends(value: &[u8], suffix: &[u8]) -> bool {
	value
		.get(value.len().saturating_sub(suffix.len())..)
		.is_some_and(|s| s.eq_ignore_ascii_case(suffix))
}

type Index = HashMap<&'static [u8], FileType>;

fn index(keys: fn(&Record) -> &'static [&'static str]) -> Index {
	let mut index = Index::default();
	for (&kind, row) in FileType::ALL.iter().zip(RECORDS) {
		for &key in keys(row) {
			// Several formats share a wire type (e.g. SVG and compressed SVG). The
			// canonical, unwrapped format precedes its filename-specific variants.
			index.entry(key.as_bytes()).or_insert(kind);
		}
	}
	index
}

static NAMES: LazyLock<Index> = LazyLock::new(|| index(|r| r.names));
static EXTENSIONS: LazyLock<Index> = LazyLock::new(|| index(|r| r.exts));
static MIMES: LazyLock<Index> = LazyLock::new(|| index(|r| r.mimes));

// Size the case-folding scratch space from the catalog, not a limit on user
// filenames.
const MAX_KEY: usize = {
	let mut longest = 0;
	let mut rows = RECORDS;
	while let [r, rest @ ..] = rows {
		let mut lists: &[&[&str]] = &[r.exts, r.names, r.mimes];
		while let [list, rest @ ..] = lists {
			let mut keys = *list;
			while let [key, rest @ ..] = keys {
				if key.len() > longest {
					longest = key.len();
				}
				keys = rest;
			}
			lists = rest;
		}
		rows = rest;
	}
	longest
};

fn lookup(index: &Index, key: &[u8]) -> Option<FileType> {
	if key.len() > MAX_KEY {
		return None;
	}
	if !key.iter().any(u8::is_ascii_uppercase) {
		return index.get(key).copied();
	}
	let mut scratch = [0; MAX_KEY];
	let folded = &mut scratch[..key.len()];
	folded.copy_from_slice(key);
	folded.make_ascii_lowercase();
	index.get(&*folded).copied()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn suffixes_do_not_require_a_utf8_stem_or_mistake_dotfiles_for_extensions() {
		assert_eq!(FileType::from_name(b"\xff.-.JpEg"), Some(FileType::Jpeg));
		assert_eq!(FileType::from_name(b".JPEG"), None);
		assert_eq!(FileType::from_name(b"photo."), None);
		assert_eq!(FileType::from_name(b".draft.sCan.JpEg"), Some(FileType::Jpeg));
	}

	#[test]
	fn names_and_compound_suffixes_win_before_simple_suffixes() {
		assert_eq!(FileType::from_name(b".env.JSON"), Some(FileType::Dotenv));
		assert_eq!(FileType::from_name(b"tsconfig.app.JSON"), Some(FileType::Jsonc));
		assert_eq!(FileType::from_name(b"a.backup.TAR.GZ"), FileType::from_extension("tgz"));
		assert_ne!(FileType::from_extension("tgz"), FileType::from_extension("gz"));
	}

	#[test]
	fn container_signatures_distinguish_wave_webp_and_partial_headers() {
		assert_eq!(FileType::from_signature(b"RIFF1234WAVE"), Some(FileType::Wav));
		assert_eq!(FileType::from_signature(b"RIFF1234WEBP"), Some(FileType::Webp));
		assert_eq!(FileType::from_signature(b"RIFF1234WEB"), None);
		assert_eq!(FileType::from_signature(b"BMP is a format"), None);
	}

	#[test]
	fn svg_is_typed_by_its_root_not_embedded_markup() {
		assert_eq!(FileType::from_xml_root(b"<doc><svg/></doc>"), Some(FileType::Xml));
		assert_eq!(
			FileType::from_xml_root(br#"<s:svg xmlns:s="http://www.w3.org/2000/svg"/>"#),
			Some(FileType::Svg)
		);
		assert_eq!(FileType::from_xml_root(b"<COLLADA/>"), Some(FileType::Collada));
		assert_eq!(FileType::from_xml_root(b"<X3D/>"), Some(FileType::X3d));
		assert_eq!(FileType::from_xml_root(b"<amf/>"), Some(FileType::Amf));
		assert_eq!(FileType::from_xml_root(b"<plist version='1.0'/>"), Some(FileType::Plist));
		assert_eq!(FileType::from_xml_root(b"<sqlb_project/>"), Some(FileType::Sqbpro));
		assert_eq!(FileType::from_xml_root(b"not XML"), None);
	}

	#[test]
	fn syntax_and_container_relationships_are_consistent() {
		for &kind in FileType::ALL {
			let syntax = kind.syntax();
			assert_eq!(syntax.syntax(), syntax, "{kind:?} syntax must be idempotent");
			if let Some(inner) = kind.unwrapped() {
				assert!(kind.container().is_some(), "{kind:?} unwraps to {inner:?} without container");
				assert_ne!(inner, kind, "{kind:?}");
			}
		}
		assert_eq!(FileType::CargoToml.syntax(), FileType::Toml);
		assert_eq!(FileType::BunLock.syntax(), FileType::Jsonc);
		assert_eq!(FileType::FlakeLock.syntax(), FileType::Json);
		assert_eq!(FileType::Svgz.unwrapped(), Some(FileType::Svg));
		assert_eq!(FileType::VrmlGz.unwrapped(), Some(FileType::Vrml));
		assert_eq!(FileType::TarZst.container(), Some(FileType::Zstd));
		assert_eq!(FileType::BinjaDatabase.container(), Some(FileType::Sqlite));
	}

	#[test]
	fn mime_ignores_parameters_and_case_not_unknown_subtypes() {
		assert_eq!(FileType::from_mime(" IMAGE/PJPEG ; name=x"), Some(FileType::Jpeg));
		assert_eq!(FileType::from_mime("image/no-such-type"), None);
	}

	#[test]
	fn no_format_silently_shadows_another_file_name_or_extension() {
		for &kind in FileType::ALL {
			for ext in kind.extensions() {
				assert_eq!(FileType::from_extension(ext), Some(kind), "{ext}");
			}
			for name in kind.record().names {
				assert_eq!(FileType::from_name(name.as_bytes()), Some(kind), "{name}");
			}
		}
	}
}
