//! File views on `stencil-ui`, built on `stencil-code`'s code view: the file
//! view that hosts them, the hex view, the image and 3D model views, the
//! editorial Markdown editor, the Word document view, the compare view and
//! the phone's CSV table.

pub mod archive_view;
pub mod av;
pub mod compare;
pub mod data;
pub mod diagram_file;
pub mod doc_import;
pub mod docx;
pub mod epub;
pub mod facts;
mod facts_audio;
mod facts_calendar_contact;
mod facts_crypto_plist;
mod facts_exec;
mod facts_lnk;
mod facts_midi;
mod facts_ml;
mod facts_openpgp;
mod facts_torrent;
mod facts_video;
pub mod file;
pub mod font_file;
pub mod hex;
mod host;
mod i18n;
pub mod mail;
pub mod markdown;
pub mod markup;
mod markup_adoc;
mod markup_man;
mod markup_mediawiki;
mod markup_org_rst;
pub mod media;
pub mod odt;
pub mod pdf;
mod pictures;
pub mod rtf;
pub mod slides;
mod sniff;
pub mod table;
mod touch_git;

pub use archive_view::{ArchiveHandle, ArchiveView};
pub use av::{AudioHandle, AudioView, Handoff, VideoHandle, VideoView};
pub use compare::{CompareHandle, CompareView};
pub use data::{DataHandle, DataView};
pub use diagram_file::DiagramFileView;
pub use docx::DocxView;
pub use file::{
	Bar, Failure, FailureKind, FileView, GitChanges, Load, Position, Prefs, SaveFailed, Status,
	human_size,
};
pub use font_file::FontView;
pub use hex::{ByteSource, DiskBytes, HexHandle, HexView};
pub use host::{
	ContextCommand, Crumb, EditorAction, EditorData, EditorPolicy, EditorSource, FileAction,
	FileHandle, GitOp, MenuEntry, SaveRequest, VideoFocus, apply_edit, context_command,
	encoding_entries, line_ending_entries,
};
pub use markdown::{MarkdownEditor, MarkdownHandle};
pub use markup::MarkupView;
pub use media::{
	ExternalHandle, ImageFacts, ImageHandle, ImageView, Media, MediaFacts, MediaHandle, MediaView,
	ModelDetails, ModelFacts, ModelHandle, ModelMaterial, ModelView, Zoom,
};
pub use pdf::{PdfFacts, PdfHandle, PdfMark, PdfPassage, PdfSpan, PdfView, PdfZoom};
pub use slides::{SlidesHandle, SlidesView};
pub use sniff::{MAGIC_RULES, MagicRule, SNIFF_LEN, sniff};
use stencil_ui::{Sheet, sheet};
pub use table::{TableHandle, TableView};

/// The views' stylesheets in cascade order, the code view's last; hosts add
/// them after kit's (Tern: after its own).
pub const SHEETS: &[Sheet] = &[
	sheet!("../styles/file.css"),
	sheet!("../styles/media.css"),
	sheet!("../styles/mdedit.css"),
	sheet!("../styles/pdf.css"),
	sheet!("../styles/slides.css"),
	sheet!("../styles/archive.css"),
	sheet!("../styles/font.css"),
	sheet!("../styles/av.css"),
	sheet!("../styles/data.css"),
	sheet!("../styles/data-form.css"),
	sheet!("../styles/data-just.css"),
	sheet!("../styles/data-rules.css"),
	sheet!("../styles/data-workflow.css"),
	stencil_code::SHEET,
];
