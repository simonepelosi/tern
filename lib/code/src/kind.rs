//! What a file block shows: its [`Kind`] (from the extension, then from the
//! first bytes) and the [`Mode`]s it can be viewed in.
//!
//! The extension gives a first guess before any byte arrives
//! ([`Kind::guess`]), so the block can mount the right view and skeleton at
//! once; the host's content sniffing settles it from the content.

use std::path::Path;

use stencil_filetype::{Class, FileType};

/// What a file is, and so which view shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
	/// Any text: code, config, logs, prose.
	Code,
	/// Markdown (`.md`, `.markdown`, `.mdown`, `.mkd`).
	Markdown,
	/// A raster image stencil-image decodes, or a compressed SVG (`.svgz`).
	Image,
	/// An SVG drawing.
	Vector,
	/// A 3D model: OBJ, PLY, VRML97, X3D Classic, STL, glTF, FBX, USD,
	/// USDZ or 3DS, plain or gzip-compressed.
	Model,
	/// Binary content: the read-only hex view.
	Hex,
	/// Video or audio: the platform web view plays it.
	External,
	/// A format no view here reads (camera RAW, HEIC on non-Apple targets, …):
	/// a metadata card.
	Unsupported,
	/// A Word document (`.docx`): its text, tables and pictures, read-only.
	Document,
	/// A PDF document (`.pdf`): rendered natively on the GPU.
	Pdf,
	/// An audio track (MP3, WAV, FLAC, Ogg, Opus, AAC, M4A, AIFF): native
	/// waveform and playback.
	Audio,
	/// A video file (MP4, MOV, `WebM`, MKV, AVI): native GPU playback.
	Video,
	/// Markup documents (Org-mode, `reStructuredText`, `AsciiDoc`, man pages):
	/// rendered read-only with an editable source view.
	Markup,
	/// An archive or compressed container (ZIP, TAR, gzip, 7z, RAR, ISO, …):
	/// collapsible entry tree with extraction on click.
	Archive,
	/// A diagram source (Mermaid `.mmd`/`.mermaid`, Graphviz `.dot`/`.gv`):
	/// rendered natively with an editable source view.
	Diagram,
	/// A `PowerPoint` presentation (`.pptx`): slides, shapes, tables, pictures
	/// and speaker notes, read-only.
	Slides,
	/// A font file (`.ttf`, `.otf`, `.ttc`, `.otc`, `.woff`, `.woff2`):
	/// native inspector with live specimen, variable axes and glyph grid.
	Font,
	/// Structured data text (JSON, JSONC, JSON5, JSON Lines, TOML, YAML,
	/// INI, Java properties, dotenv): its source, or an outline of keys and
	/// values that edits the text in place.
	Data,
	/// A package manifest (`package.json`, `Cargo.toml`): a form over its
	/// fields, the outline, or its source.
	Manifest,
	/// A dependency lockfile (`Cargo.lock`, `bun.lock`, `package-lock.json`,
	/// `npm-shrinkwrap.json`, `pnpm-lock.yaml`, `yarn.lock`): the package
	/// explorer, or its source.
	Lockfile,
	/// Binary structured data (BSON, `MessagePack`, CBOR): a read-only
	/// outline, or its bytes.
	BinaryData,
	/// A task runner file (`justfile`, `.justfile`, `*.just`): its recipes,
	/// runnable from the list, or its source.
	Tasks,
	/// A pattern rules file: ignore files (`.gitignore`, `.git/info/exclude`,
	/// `.dockerignore`, `.npmignore`, …) and attributes files
	/// (`.gitattributes`, `.git/info/attributes`): its rules with what each
	/// matches, or its source.
	Rules,
}

/// How a file block shows its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
	/// The code view (text, code, Markdown source in a code block).
	Text,
	/// Markdown as an editorial document.
	Rendered,
	/// Markdown or SVG source in the code view.
	Source,
	/// A raster or vector image.
	Image,
	/// A 3D model in the orbiting viewer.
	Model,
	/// Bytes in the hex view.
	Hex,
	/// The platform's own player or reader.
	External,
	/// The metadata card.
	Card,
	/// Delimited text (CSV) as a table: the host's own view, which a file
	/// block's mode control offers when the host says it has one
	/// (by a file editor's table view) but never shows itself (the host
	/// puts a database view in its place).
	Table,
	/// A Word document laid out as formatted text (read-only).
	Document,
	/// A PDF document rendered natively on the GPU.
	Pdf,
	/// An audio file in the native waveform player.
	Audio,
	/// A video file in the native GPU player.
	Video,
	/// An archive's entry tree and extractor.
	Archive,
	/// A Mermaid or Graphviz DOT diagram rendered natively.
	Diagram,
	/// A presentation deck shown slide by slide (read-only).
	Slides,
	/// A font inspected natively with live specimen, axes and glyph grid.
	Font,
	/// Structured data as an outline of keys and values, edited in place
	/// (comments, order and formatting kept).
	Outline,
	/// A package manifest as a form: identity, scripts, dependencies.
	Form,
	/// A lockfile's packages: what changed since `HEAD`, why each is there,
	/// the ones locked at several versions.
	Packages,
	/// An ignore or attributes file's rules: what each matches, why a path
	/// is ignored, which attributes it gets.
	Rules,
}

impl Mode {
	/// The mode's persisted name.
	pub const fn name(self) -> &'static str {
		match self {
			Self::Text => "text",
			Self::Rendered => "rendered",
			Self::Source => "source",
			Self::Image => "image",
			Self::Model => "model",
			Self::Hex => "hex",
			Self::External => "external",
			Self::Card => "card",
			Self::Table => "table",
			Self::Document => "document",
			Self::Pdf => "pdf",
			Self::Audio => "audio",
			Self::Video => "video",
			Self::Archive => "archive",
			Self::Diagram => "diagram",
			Self::Slides => "slides",
			Self::Font => "font",
			Self::Outline => "outline",
			Self::Form => "form",
			Self::Packages => "packages",
			Self::Rules => "rules",
		}
	}

	/// The mode a persisted name names.
	pub fn parse(name: &str) -> Option<Self> {
		Some(match name {
			"text" => Self::Text,
			"rendered" => Self::Rendered,
			"source" => Self::Source,
			"image" => Self::Image,
			"model" => Self::Model,
			"hex" => Self::Hex,
			"external" => Self::External,
			"card" => Self::Card,
			"table" => Self::Table,
			"document" => Self::Document,
			"pdf" => Self::Pdf,
			"audio" => Self::Audio,
			"video" => Self::Video,
			"archive" => Self::Archive,
			"diagram" => Self::Diagram,
			"slides" => Self::Slides,
			"font" => Self::Font,
			"outline" => Self::Outline,
			"form" => Self::Form,
			"packages" => Self::Packages,
			"rules" => Self::Rules,
			_ => return None,
		})
	}

	/// Whether the mode shows the text in the code view.
	pub const fn is_code(self) -> bool {
		matches!(self, Self::Text | Self::Source)
	}

	/// Whether the view a file of `kind` shows in the mode has a find or a
	/// filter.
	pub const fn finds(self, kind: Kind) -> bool {
		match self {
			// Rendered markup is a page of its own, without one.
			Self::Rendered => !matches!(kind, Kind::Markup),
			Self::Text
			| Self::Source
			| Self::Hex
			| Self::Table
			| Self::Pdf
			| Self::Outline
			| Self::Form
			| Self::Packages
			| Self::Rules => true,
			_ => false,
		}
	}

	/// Whether the mode shows editable text (the code view or rendered
	/// Markdown).
	pub const fn is_text(self) -> bool {
		matches!(self, Self::Text | Self::Source | Self::Rendered)
	}
}

impl From<FileType> for Kind {
	fn from(file: FileType) -> Self {
		use FileType as F;

		match file {
			F::PackageJson | F::CargoToml | F::GitHubWorkflow => Self::Manifest,
			F::CargoLock | F::NpmLock | F::PnpmLock | F::BunLock | F::YarnLock => Self::Lockfile,
			F::GitIgnore | F::GitAttributes | F::DockerIgnore | F::Ignore => Self::Rules,
			F::Justfile => Self::Tasks,
			F::Bson | F::MsgPack | F::Cbor => Self::BinaryData,
			_ if matches!(file.class(), Class::Data | Class::Config)
				&& matches!(
					file.syntax(),
					F::Json
						| F::Jsonc
						| F::Json5
						| F::Jsonl
						| F::Toml
						| F::Yaml
						| F::Ini
						| F::Properties
						| F::Dotenv
				) =>
			{
				Self::Data
			},
			F::Markdown => Self::Markdown,
			F::Svg => Self::Vector,
			F::Svgz => Self::Image,
			F::Pdf => Self::Pdf,
			F::Docx | F::Rtf | F::Eml | F::Mbox | F::Odt | F::Epub => Self::Document,
			F::Pptx => Self::Slides,
			F::Org | F::Rst | F::AsciiDoc | F::MediaWiki | F::Man | F::ManGz => Self::Markup,
			F::Mp3 | F::M4a | F::Wav | F::Aac | F::Flac | F::Ogg | F::Opus | F::Aiff | F::Caf => {
				Self::Audio
			},
			F::Mp4 | F::Mov | F::Webm | F::Mkv | F::Avi => Self::Video,
			F::Wmv => Self::External,
			F::PprofGz => Self::Archive,
			F::Calendar
			| F::Vcard
			| F::Asf
			| F::Pem
			| F::Certificate
			| F::Der
			| F::Csr
			| F::Pkcs12
			| F::PublicKey
			| F::MobileProvision
			| F::Wma
			| F::Lnk
			| F::Torrent
			| F::OpenPgp
			| F::Midi
			| F::SafeTensors
			| F::Npy
			| F::Npz
			| F::Onnx
			| F::Gguf
			| F::PyTorch
			| F::Pickle
			| F::PrivateKey
			| F::Xls
			| F::Pcap
			| F::PcapNg => Self::Unsupported,
			_ => match file.class() {
				Class::Image if stencil_image::Format::from_file_type(file).is_some() => Self::Image,
				Class::Image if file == F::Heif => Self::Unsupported,
				Class::Model => Self::Model,
				Class::Archive if file != F::Dmg => Self::Archive,
				Class::Diagram => Self::Diagram,
				Class::Font => Self::Font,
				Class::Executable => Self::Unsupported,
				_ => Self::Code,
			},
		}
	}
}

impl Kind {
	/// The kind a path's name or extension suggests, before any byte is read.
	pub fn guess(path: &Path) -> Self {
		FileType::from_path(path).map_or(Self::Code, Self::from)
	}

	/// The modes the kind can be viewed in, the default first (`rendered`:
	/// Markdown opens rendered).
	pub const fn modes(self, rendered: bool) -> &'static [Mode] {
		match self {
			Self::Code => &[Mode::Text, Mode::Hex],
			Self::Markdown if rendered => &[Mode::Rendered, Mode::Source, Mode::Hex],
			Self::Markdown => &[Mode::Source, Mode::Rendered, Mode::Hex],
			Self::Image => &[Mode::Image, Mode::Hex],
			Self::Vector => &[Mode::Image, Mode::Source, Mode::Hex],
			Self::Model => &[Mode::Model, Mode::Text, Mode::Hex],
			Self::Hex => &[Mode::Hex, Mode::Text],
			Self::External => &[Mode::External, Mode::Hex],
			Self::Unsupported => &[Mode::Card, Mode::Hex],
			Self::Document => &[Mode::Document, Mode::Hex],
			Self::Pdf => &[Mode::Pdf, Mode::Hex],
			Self::Audio => &[Mode::Audio, Mode::Hex],
			Self::Video => &[Mode::Video, Mode::Hex],
			Self::Markup if rendered => &[Mode::Rendered, Mode::Source, Mode::Hex],
			Self::Markup => &[Mode::Source, Mode::Rendered, Mode::Hex],
			Self::Archive => &[Mode::Archive, Mode::Hex],
			Self::Diagram => &[Mode::Diagram, Mode::Source, Mode::Hex],
			Self::Slides => &[Mode::Slides, Mode::Hex],
			Self::Font => &[Mode::Font, Mode::Hex],
			Self::Data => &[Mode::Source, Mode::Outline, Mode::Hex],
			Self::Manifest => &[Mode::Form, Mode::Outline, Mode::Source, Mode::Hex],
			Self::Lockfile => &[Mode::Packages, Mode::Source, Mode::Hex],
			Self::BinaryData => &[Mode::Outline, Mode::Hex],
			Self::Tasks => &[Mode::Form, Mode::Source, Mode::Hex],
			Self::Rules => &[Mode::Rules, Mode::Source, Mode::Hex],
		}
	}

	/// The mode a block of this kind opens in.
	pub const fn default_mode(self, rendered: bool) -> Mode {
		self.modes(rendered)[0]
	}

	/// Whether its content is text the hub keeps a buffer for (as opposed
	/// to bytes fetched on demand).
	pub const fn is_text(self) -> bool {
		matches!(
			self,
			Self::Code
				| Self::Markdown
				| Self::Vector
				| Self::Markup
				| Self::Diagram
				| Self::Data
				| Self::Manifest
				| Self::Lockfile
				| Self::Tasks
				| Self::Rules
		)
	}

	/// The kind's name in status facts and accessible labels.
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Code => stencil_i18n::tr!("kind.code"),
			Self::Markdown => stencil_i18n::tr!("kind.markdown"),
			Self::Image => stencil_i18n::tr!("kind.image"),
			Self::Vector => stencil_i18n::tr!("kind.vector"),
			Self::Model => stencil_i18n::tr!("kind.model"),
			Self::Hex => stencil_i18n::tr!("kind.hex"),
			Self::External => stencil_i18n::tr!("kind.external"),
			Self::Unsupported => stencil_i18n::tr!("kind.unsupported"),
			Self::Document => stencil_i18n::tr!("kind.document"),
			Self::Pdf => stencil_i18n::tr!("kind.pdf"),
			Self::Audio => stencil_i18n::tr!("kind.audio"),
			Self::Video => stencil_i18n::tr!("kind.video"),
			Self::Markup => stencil_i18n::tr!("kind.markup"),
			Self::Archive => stencil_i18n::tr!("kind.archive"),
			Self::Diagram => stencil_i18n::tr!("kind.diagram"),
			Self::Slides => stencil_i18n::tr!("kind.slides"),
			Self::Font => stencil_i18n::tr!("kind.font"),
			Self::Data => stencil_i18n::tr!("kind.data"),
			Self::Manifest => stencil_i18n::tr!("kind.manifest"),
			Self::Lockfile => stencil_i18n::tr!("kind.lockfile"),
			Self::BinaryData => stencil_i18n::tr!("kind.binary_data"),
			Self::Tasks => stencil_i18n::tr!("kind.tasks"),
			Self::Rules => stencil_i18n::tr!("kind.rules"),
		}
	}

	/// The icon naming the kind (headers, tabs, rows).
	pub const fn icon(self) -> stencil_icons::Icon {
		use stencil_icons::Icon;
		match self {
			Self::Code => Icon::FileCode,
			Self::Markdown => Icon::Markdown,
			Self::Image | Self::Vector => Icon::FileImage,
			Self::Model => Icon::Cube,
			Self::Document | Self::Pdf | Self::Markup => Icon::Doc,
			Self::Archive => Icon::Box,
			Self::Diagram => Icon::Diagram,
			Self::Slides => Icon::Layers,
			Self::Font => Icon::Type,
			Self::Data | Self::BinaryData => Icon::Braces,
			Self::Manifest => Icon::Box,
			Self::Lockfile => Icon::Lock,
			Self::Tasks => Icon::Terminal,
			Self::Rules => Icon::Funnel,
			Self::Audio | Self::Video | Self::Hex | Self::External | Self::Unsupported => Icon::File,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn names_guess_models() {
		assert_eq!(Kind::guess(Path::new("HOUSE.OBJ")), Kind::Model);
		assert_eq!(Kind::guess(Path::new("world.vrml")), Kind::Model);
		assert_eq!(Kind::guess(Path::new("scene.wrl.gz")), Kind::Model);
		assert_eq!(Kind::guess(Path::new("rig.dae")), Kind::Model);
		assert_eq!(Kind::guess(Path::new("RIG.DAE")), Kind::Model);
		assert_eq!(Kind::guess(Path::new("rig.dae.gz")), Kind::Model);
		assert_eq!(Kind::guess(Path::new("archive.gz")), Kind::Archive);
		assert_eq!(Kind::modes(Kind::Model, false), &[Mode::Model, Mode::Text, Mode::Hex]);
		assert_eq!(Mode::parse(Mode::Model.name()), Some(Mode::Model));
	}

	#[test]
	fn names_guess_images_from_stencil_image_and_svgz() {
		for ext in stencil_image::Format::all_extensions() {
			let name = format!("sample.{ext}");
			assert_eq!(Kind::guess(Path::new(&name)), Kind::Image, "{name}");
			let upper = format!("SAMPLE.{}", ext.to_ascii_uppercase());
			assert_eq!(Kind::guess(Path::new(&upper)), Kind::Image, "{upper}");
		}
		assert_eq!(Kind::guess(Path::new("logo.svg")), Kind::Vector);
		assert_eq!(Kind::guess(Path::new("logo.svgz")), Kind::Image);
		assert_eq!(Kind::guess(Path::new("LOGO.SVGZ")), Kind::Image);
		let heic_kind = if cfg!(target_vendor = "apple") {
			Kind::Image
		} else {
			Kind::Unsupported
		};
		for name in ["photo.heic", "photo.heif", "photo.hif"] {
			assert_eq!(Kind::guess(Path::new(name)), heic_kind, "{name}");
		}
		assert_eq!(Kind::guess(Path::new("shot.cr2")), Kind::Image);
		assert_eq!(Kind::guess(Path::new("app.exe")), Kind::Unsupported);
	}

	#[test]
	fn guess_and_markup_kind() {
		assert_eq!(Kind::guess(Path::new("README.md")), Kind::Markdown);
		assert_eq!(Kind::guess(Path::new("report.docx")), Kind::Document);
		assert_eq!(Kind::guess(Path::new("paper.pdf")), Kind::Pdf);
		assert_eq!(Kind::guess(Path::new("clip.mp4")), Kind::Video);
		assert_eq!(Kind::guess(Path::new("scan.ply.gz")), Kind::Model);
		assert_eq!(Kind::guess(Path::new("no_ext")), Kind::Code);

		assert!(Kind::Markup.is_text());
		assert_eq!(Kind::Markup.modes(true), &[Mode::Rendered, Mode::Source, Mode::Hex]);
		assert_eq!(Kind::Markup.modes(false), &[Mode::Source, Mode::Rendered, Mode::Hex]);
		assert_eq!(Kind::Markup.default_mode(true), Mode::Rendered);
		assert_eq!(Kind::Markup.default_mode(false), Mode::Source);
		assert_eq!(Kind::Markup.icon(), stencil_icons::Icon::Doc);
		assert!(!Kind::Markup.label().is_empty());
	}

	#[test]
	fn archive_extensions_guess_archive_without_hijacking_specific_kinds() {
		for name in [
			"bundle.zip",
			"APP.ZIP",
			"lib.jar",
			"site.war",
			"app.ear",
			"pkg.whl",
			"app.apk",
			"app.ipa",
			"foo.crate",
			"pkg.nupkg",
			"ext.vsix",
			"addon.xpi",
			"comic.cbz",
			"backup.tar",
			"backup.tar.gz",
			"backup.TAR.GZ",
			"backup.tgz",
			"backup.tar.zst",
			"backup.tzst",
			"backup.tar.bz2",
			"backup.tbz2",
			"backup.tbz",
			"backup.tar.xz",
			"backup.txz",
			"backup.tar.Z",
			"files.rar",
			"comic.cbr",
			"files.7z",
			"app.asar",
			"disk.iso",
			"driver.cab",
			"initrd.cpio",
			"pkg.rpm",
			"libfoo.ar",
			"libfoo.a",
			"foo.lib",
			"pkg.deb",
			"old.lzh",
			"old.lha",
			"old.arj",
			"log.gz",
			"log.bz2",
			"log.xz",
			"log.zst",
			"log.Z",
			"log.lzma",
		] {
			assert_eq!(Kind::guess(Path::new(name)), Kind::Archive, "{name}");
		}

		// Specific ZIP/gzip-backed formats must NOT be hijacked by Archive.
		assert_eq!(Kind::guess(Path::new("report.docx")), Kind::Document);
		assert_eq!(Kind::guess(Path::new("scene.usdz")), Kind::Model);
		assert_eq!(Kind::guess(Path::new("logo.svgz")), Kind::Image);
		assert_eq!(Kind::guess(Path::new("scan.ply.gz")), Kind::Model);
		assert_eq!(Kind::guess(Path::new("ls.1.gz")), Kind::Markup);
		for name in [
			"report.docx",
			"budget.xlsx",
			"deck.pptx",
			"book.epub",
			"doc.odt",
			"sheet.ods",
			"scene.usdz",
			"part.3mf",
			"logo.svgz",
			"scan.ply.gz",
			"ls.1.gz",
		] {
			assert_ne!(Kind::guess(Path::new(name)), Kind::Archive, "{name}");
		}

		assert!(!Kind::Archive.is_text());
		assert_eq!(Kind::Archive.modes(true), &[Mode::Archive, Mode::Hex]);
		assert_eq!(Kind::Archive.modes(false), &[Mode::Archive, Mode::Hex]);
		assert_eq!(Kind::Archive.default_mode(true), Mode::Archive);
		assert_eq!(Kind::Archive.icon(), stencil_icons::Icon::Box);
		assert!(!Kind::Archive.label().is_empty());
		assert_eq!(Mode::parse(Mode::Archive.name()), Some(Mode::Archive));
		assert_eq!(Mode::Archive.name(), "archive");
	}

	#[test]
	fn diagram_extensions_guess_diagram_and_modes() {
		for name in [
			"flow.mmd",
			"FLOW.MMD",
			"arch.mermaid",
			"ARCH.MERMAID",
			"deps.dot",
			"DEPS.DOT",
			"graph.gv",
			"GRAPH.GV",
		] {
			assert_eq!(Kind::guess(Path::new(name)), Kind::Diagram, "{name}");
		}
		assert!(Kind::Diagram.is_text());
		assert_eq!(Kind::Diagram.modes(true), &[Mode::Diagram, Mode::Source, Mode::Hex]);
		assert_eq!(Kind::Diagram.modes(false), &[Mode::Diagram, Mode::Source, Mode::Hex]);
		assert_eq!(Kind::Diagram.default_mode(true), Mode::Diagram);
		assert_eq!(Kind::Diagram.default_mode(false), Mode::Diagram);
		assert_eq!(Kind::Diagram.icon(), stencil_icons::Icon::Diagram);
		assert!(!Kind::Diagram.label().is_empty());
		assert_eq!(Mode::Diagram.name(), "diagram");
		assert_eq!(Mode::parse("diagram"), Some(Mode::Diagram));
	}

	#[test]
	fn threemf_and_amf_guess_model() {
		for name in ["part.3mf", "PART.3MF", "part.amf", "PART.AMF", "part.amf.gz", "part.3mf.gz"] {
			assert_eq!(Kind::guess(Path::new(name)), Kind::Model, "{name}");
		}
	}

	#[test]
	fn x3d_off_and_pointclouds_guess_model() {
		for name in [
			"scene.x3d",
			"scene.x3dz",
			"scene.x3d.gz",
			"mesh.off",
			"mesh.off.gz",
			"scan.xyz",
			"scan.xyz.gz",
			"scan.pts",
			"scan.pts.gz",
			"cloud.pcd",
			"cloud.pcd.gz",
			"lidar.las",
			"lidar.las.gz",
		] {
			assert_eq!(Kind::guess(Path::new(name)), Kind::Model, "{name}");
		}
	}

	#[test]
	fn slides_extensions_guess_slides_and_modes() {
		assert_eq!(Kind::guess(Path::new("deck.pptx")), Kind::Slides);
		assert_eq!(Kind::guess(Path::new("DECK.PPTX")), Kind::Slides);
		assert!(!Kind::Slides.is_text());
		assert_eq!(Kind::Slides.modes(true), &[Mode::Slides, Mode::Hex]);
		assert_eq!(Kind::Slides.modes(false), &[Mode::Slides, Mode::Hex]);
		assert_eq!(Kind::Slides.default_mode(true), Mode::Slides);
		assert_eq!(Kind::Slides.default_mode(false), Mode::Slides);
		assert_eq!(Kind::Slides.icon(), stencil_icons::Icon::Layers);
		assert!(!Kind::Slides.label().is_empty());
		assert_eq!(Mode::Slides.name(), "slides");
		assert_eq!(Mode::parse("slides"), Some(Mode::Slides));
	}

	#[test]
	fn font_extensions_guess_font_and_modes() {
		for name in [
			"Geist.ttf",
			"GEIST.TTF",
			"Inter.otf",
			"PingFang.ttc",
			"NotoSans.otc",
			"web.woff",
			"web.woff2",
			"WEB.WOFF2",
		] {
			assert_eq!(Kind::guess(Path::new(name)), Kind::Font, "{name}");
		}
		assert!(!Kind::Font.is_text());
		assert_eq!(Kind::Font.modes(true), &[Mode::Font, Mode::Hex]);
		assert_eq!(Kind::Font.modes(false), &[Mode::Font, Mode::Hex]);
		assert_eq!(Kind::Font.default_mode(true), Mode::Font);
		assert_eq!(Kind::Font.default_mode(false), Mode::Font);
		assert_eq!(Kind::Font.icon(), stencil_icons::Icon::Type);
		assert!(!Kind::Font.label().is_empty());
		assert_eq!(Mode::Font.name(), "font");
		assert_eq!(Mode::parse("font"), Some(Mode::Font));
	}

	#[test]
	fn git_rule_files_and_workflows_by_path() {
		let guess = |name: &str| Kind::guess(Path::new(name));
		// Workflows are manifests only under `.github/workflows`.
		assert_eq!(guess(".github/workflows/ci.yml"), Kind::Manifest);
		assert_eq!(guess("repo/.github/workflows/Release.YAML"), Kind::Manifest);
		assert_eq!(guess("workflows/ci.yml"), Kind::Data);
		assert_eq!(guess(".github/ci.yml"), Kind::Data);
		assert_eq!(guess(".github/workflows/notes.md"), Kind::Markdown);
		// Other GitHub YAML is plain data (its schema comes from the catalog).
		assert_eq!(guess(".github/dependabot.yml"), Kind::Data);
		assert_eq!(guess("action.yml"), Kind::Data);
		// Ignore and attributes files, by whole name or git's own paths.
		for name in [
			".gitignore",
			"crates/tern/.gitignore",
			".dockerignore",
			".gitattributes",
			".git/info/exclude",
			"repo/.git/info/attributes",
		] {
			assert_eq!(guess(name), Kind::Rules, "{name}");
		}
		assert_ne!(guess("info/exclude"), Kind::Rules);
		assert_ne!(guess(".git/exclude"), Kind::Rules);
		assert!(Kind::Rules.is_text());
		assert_eq!(Kind::Rules.default_mode(false), Mode::Rules);
		assert_eq!(Mode::parse(Mode::Rules.name()), Some(Mode::Rules));
	}

	#[test]
	fn data_names_win_over_extensions() {
		let guess = |name: &str| Kind::guess(Path::new(name));
		// Whole names first: a manifest or lockfile is not generic data.
		assert_eq!(guess("Cargo.toml"), Kind::Manifest);
		assert_eq!(guess("crates/app/CARGO.TOML"), Kind::Manifest);
		assert_eq!(guess("web/package.json"), Kind::Manifest);
		assert_eq!(guess("cargo.lock"), Kind::Lockfile);
		assert_eq!(guess("Cargo.lock"), Kind::Lockfile);
		assert_eq!(guess("package-lock.json"), Kind::Lockfile);
		assert_eq!(guess("pnpm-lock.yaml"), Kind::Lockfile);
		assert_eq!(guess("yarn.lock"), Kind::Lockfile);
		// Other lockfiles take their base syntax; unknown `.lock` files and
		// look-alikes stay text.
		assert_eq!(guess("flake.lock"), Kind::Data);
		assert_eq!(guess("deps.lock"), Kind::Code);
		assert_eq!(guess("Cargo.toml.orig"), Kind::Code);
		// Dotfiles named without a telling extension.
		assert_eq!(guess(".env"), Kind::Data);
		assert_eq!(guess(".env.local"), Kind::Data);
		assert_eq!(guess("app/.env.production"), Kind::Data);
		assert_eq!(guess(".editorconfig"), Kind::Data);
		assert_eq!(guess(".gitmodules"), Kind::Data);
		// Extensions.
		for name in ["a.json", "tsconfig.json", "b.JSONC", "c.jsonl", "d.toml", "e.yml", "f.ini"] {
			assert_eq!(guess(name), Kind::Data, "{name}");
		}
		for name in ["a.bson", "b.msgpack", "c.CBOR"] {
			assert_eq!(guess(name), Kind::BinaryData, "{name}");
		}
		assert!(Kind::Data.is_text() && Kind::Manifest.is_text() && Kind::Lockfile.is_text());
		assert!(!Kind::BinaryData.is_text());
		assert_eq!(Kind::Data.default_mode(false), Mode::Source);
		assert_eq!(Kind::Manifest.default_mode(false), Mode::Form);
		assert_eq!(Kind::Lockfile.default_mode(false), Mode::Packages);
		assert_eq!(Kind::BinaryData.default_mode(false), Mode::Outline);
		for mode in [Mode::Outline, Mode::Form, Mode::Packages] {
			assert_eq!(Mode::parse(mode.name()), Some(mode));
		}
	}
}
