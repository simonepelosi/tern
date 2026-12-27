//! Native dialogs (Electron's `dialog`): file pickers
//! ([`Host::open_dialog`](crate::Host::open_dialog),
//! [`Host::save_dialog`](crate::Host::save_dialog),
//! [`Host::save_file`](crate::Host::save_file)) and message boxes
//! ([`Host::message_box`](crate::Host::message_box)).
//!
//! Dialogs are asynchronous: each call returns a [`DialogId`] and the answer
//! arrives later as [`Event::Dialog`](crate::Event::Dialog). macOS shows
//! them as sheets on the window; Windows as modal dialogs owned by it; the
//! web as the browser's file chooser and an in-page modal.

use std::{
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};

use crate::Blob;

/// Identifies one dialog request in its
/// [`Event::Dialog`](crate::Event::Dialog).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DialogId(pub u64);

impl DialogId {
	/// A process-unique id.
	#[cfg_attr(test, allow(dead_code, reason = "hosts allocate ids"))]
	pub(crate) fn next() -> Self {
		static NEXT: AtomicU64 = AtomicU64::new(1);
		Self(NEXT.fetch_add(1, Ordering::Relaxed))
	}
}

/// A file type choice: `Images` with `["png", "jpg"]` (`*` matches any).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileFilter {
	/// Shown name.
	pub name:       String,
	/// Extensions without dots.
	pub extensions: Vec<String>,
}

/// What an [`OpenDialog`] picks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pick {
	/// Files.
	#[default]
	Files,
	/// Directories (not on the web).
	Directories,
	/// Files or directories (macOS; Windows and the web pick files).
	Both,
}

/// Where an [`OpenDialog`] takes what it picks from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickSource {
	/// The file picker. iOS copies the chosen files and answers with their
	/// paths; Android answers with their contents as [`Blob`]s.
	#[default]
	Files,
	/// The photo library, where the device has one: iOS's Photos picker and
	/// Android's photo picker answer with the chosen pictures as [`Blob`]s
	/// (JPEG or PNG; a HEIC photo comes as JPEG). Elsewhere the file picker,
	/// `filters` naming the image types.
	Photos,
	/// The camera, where the device has one: iOS's and Android's camera
	/// take one picture and answer with it as a JPEG [`Blob`], upright
	/// (iOS without a camera, as the simulator is, shows the photo library
	/// instead). Elsewhere the file picker, as [`PickSource::Photos`].
	Camera,
}

/// An open-file (or folder) dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenDialog {
	/// Window title (Windows) or prompt heading.
	pub title:       Option<String>,
	/// Text above the browser (macOS).
	pub message:     Option<String>,
	/// Confirm button label.
	pub button:      Option<String>,
	/// Directory it starts in.
	pub directory:   Option<PathBuf>,
	/// What it picks.
	pub pick:        Pick,
	/// Several items may be chosen.
	pub multiple:    bool,
	/// File types; the first is selected (empty: any file).
	pub filters:     Vec<FileFilter>,
	/// Hidden files are listed.
	pub show_hidden: bool,
	/// Where it picks from.
	pub source:      PickSource,
}

/// A save-file dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveDialog {
	/// Window title (Windows) or prompt heading.
	pub title:       Option<String>,
	/// Text above the browser (macOS).
	pub message:     Option<String>,
	/// Confirm button label.
	pub button:      Option<String>,
	/// Directory it starts in.
	pub directory:   Option<PathBuf>,
	/// Proposed file name.
	pub name:        Option<String>,
	/// File types; the first is selected and its first extension appended
	/// when the name has none.
	pub filters:     Vec<FileFilter>,
	/// Hidden files are listed.
	pub show_hidden: bool,
}

/// The icon and tone of a [`MessageBox`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MessageKind {
	/// No icon (the app icon on macOS).
	#[default]
	None,
	/// Information.
	Info,
	/// A question.
	Question,
	/// A warning (macOS: caution badge).
	Warning,
	/// An error.
	Error,
}

/// A modal alert with buttons (Electron `showMessageBox`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageBox {
	/// Icon and tone.
	pub kind:     MessageKind,
	/// Window title (Windows, the web).
	pub title:    Option<String>,
	/// The main message.
	pub message:  String,
	/// Secondary text.
	pub detail:   Option<String>,
	/// Button labels in reading order (`&` marks a Windows access key);
	/// empty shows one `OK`.
	pub buttons:  Vec<String>,
	/// The button Return chooses.
	pub default:  usize,
	/// The button Escape (or closing the box) chooses; `None`: Escape does
	/// nothing where the platform allows.
	pub cancel:   Option<usize>,
	/// A checkbox (label, initially checked), e.g. "Don't ask again".
	pub checkbox: Option<(String, bool)>,
}

/// The answer to a dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogResult {
	/// An [`OpenDialog`] closed: chosen paths (native) or contents (the web,
	/// which reveals no paths); both empty when canceled.
	Open {
		/// Chosen paths.
		files: Vec<PathBuf>,
		/// Chosen files' contents (the web).
		blobs: Vec<Blob>,
	},
	/// A [`SaveDialog`] closed: the chosen path, `None` when canceled (always
	/// `None` on the web, which cannot name paths: use
	/// [`Host::save_file`](crate::Host::save_file)).
	Save(Option<PathBuf>),
	/// [`Host::save_file`](crate::Host::save_file) finished: `Ok(true)`
	/// written, `Ok(false)` canceled, `Err` with the system's message.
	Written(Result<bool, String>),
	/// A [`MessageBox`] closed.
	Message {
		/// Index of the chosen button.
		button:  usize,
		/// The checkbox state (false without one).
		checked: bool,
	},
	/// The host could not show the [`MessageBox`]; no button was chosen.
	Unshown,
}

/// A programmatic response to a native dialog, delivered by its normal
/// completion path after the dialog closes.
#[derive(Clone, Copy, Debug)]
pub enum DialogResponse<'a> {
	/// Choose these paths in an open panel.
	Open(&'a [PathBuf]),
	/// Choose this path in a save panel.
	Save(&'a Path),
	/// Cancel the panel or choose an alert's cancel button.
	Cancel,
	/// Choose an alert button, optionally changing its checkbox first.
	Button {
		/// Zero-based button index.
		index:   usize,
		/// Checkbox state; `None` leaves it unchanged.
		checked: Option<bool>,
	},
}

/// Bytes [`Host::save_file`](crate::Host::save_file) writes.
pub type Contents = Arc<[u8]>;
