//! What the terminal asks of its embedder: notifications of state changes
//! and requests only the UI can serve (bell, titles, clipboard, desktop
//! notifications, drags, …). Drained with [`crate::Screen::take_events`].

use std::path::PathBuf;

use crate::{
	clipboard::{ClipboardTarget, PermissionRequest, ReadRequest},
	dnd::DndAction,
	notify::{Notification, ProgressState},
	pointer::PointerShape,
	resume::Report as ResumeReport,
	status::Update,
	surface::{NamedMedia, SurfaceId},
	transfer::TransferRequest,
};

/// One thing the embedder should react to, in the order the program caused
/// them.
///
/// Events only report; answering a request is done with the matching
/// [`crate::Screen`] method (`notification_activated`, `clipboard_read_data`,
/// `resolve_clipboard_permission`, `permit_transfer`, …).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Event {
	/// BEL: ring the bell (audible or visual, the embedder's choice).
	Bell,
	/// OSC 0/1/2 changed the window or icon title (the other one is carried
	/// along so the embedder can set both at once, as kitty does).
	TitleChanged {
		/// The sanitized window title (OSC 0/2).
		title: String,
		/// The sanitized icon title (OSC 0/1).
		icon:  String,
	},
	/// OSC 7 reported the shell's working directory; `None` clears it (the
	/// reported URL carried no usable path).
	CwdChanged {
		/// The percent-decoded path.
		path: Option<PathBuf>,
		/// The URL's host (`file://HOST/path`), `None` when it named none or
		/// `localhost`: a shell on another machine (`ssh` in a local pane)
		/// reports a path that is not on this one.
		host: Option<String>,
	},
	/// OSC 9/99/777 asked for a desktop notification; show `notification`
	/// (replacing a displayed one with the same non-empty id) and keep it for
	/// [`crate::Screen::notification_activated`] /
	/// [`crate::Screen::notification_closed`].
	Notification(Notification),
	/// OSC 99 asked to close the displayed notification with this id.
	CloseNotification(String),
	/// The current program status record changed. Program reports (OSC
	/// 7501), legacy progress, shell prompts, process exits and full resets
	/// can change it; [`crate::Screen::status`] has every record.
	Status(Update),
	/// An authenticated OSC 7577 program resume report arrived (set, clear,
	/// or a rejected report whose owner's records must be removed).
	Resume(ResumeReport),
	/// OSC 9;4 (`ConEmu`) reported progress for the taskbar/dock.
	Progress {
		/// The new state.
		state:   ProgressState,
		/// The percentage, 0..=100.
		percent: u8,
	},
	/// OSC 22 changed the mouse pointer shape; apply `shape` to the OS
	/// pointer (unless the embedder has its own reason to override it, e.g. a
	/// selection drag or a hovered hyperlink).
	PointerShape(PointerShape),
	/// OSC 52/5522 copied data to a selection: set `target` to `data`, the
	/// MIME type → bytes pairs in preference order.
	ClipboardWrite {
		/// The selection to set.
		target: ClipboardTarget,
		/// The data, most preferred MIME type first.
		data:   Vec<(String, Vec<u8>)>,
	},
	/// OSC 52/5522 asked to read a selection; answer with
	/// [`crate::Screen::clipboard_read`] (or
	/// [`crate::Screen::clipboard_read_denied`]).
	ClipboardRead(ReadRequest),
	/// OSC 52/5522 needs the user's answer before touching a selection;
	/// answer with [`crate::Screen::resolve_clipboard_permission`].
	ClipboardPermission(PermissionRequest),
	/// OSC 72: something the embedder must do for drag and drop. Never
	/// [`DndAction::Reply`], which is written straight to the program.
	Dnd(DndAction),
	/// OSC 5113: a file transfer is waiting for the user's permission;
	/// answer with [`crate::Screen::permit_transfer`].
	TransferRequest(TransferRequest),
	/// OSC 1337 `SetUserVar`: a user variable was set (`Some`) or removed
	/// (`None`).
	UserVar {
		/// The variable's name.
		name:  String,
		/// Its value, or `None` when the program removed it.
		value: Option<String>,
	},
	/// DCS `@kitty-cmd`: a kitty remote-control command (the JSON after the
	/// prefix). The terminal core never executes these; an embedder that
	/// implements the remote-control protocol may.
	RemoteControl(Vec<u8>),
	/// OSC 133;C: a command started (the shell reported the command line).
	CommandStarted {
		/// The command line, decoded: the
		/// shell sends it as one `%q`-encoded (or URL-escaped) value, which
		/// is unquoted (percent decoded) here. Empty when the shell sent
		/// none.
		cmdline: String,
		/// The shell's last reported working directory at the start marker.
		cwd:     Option<PathBuf>,
	},
	/// OSC 133 A or D: the previous command finished (its output started at
	/// the last OSC 133;C).
	CommandFinished {
		/// The exit status reported by OSC 133 D, 0 when it sent none.
		exit_status: i32,
	},
	/// A color escape code changed the terminal's colors (OSC 4/10/11/12/17/
	/// 19/21/104, the color stack, or a configuration reload): repaint.
	ColorsChanged,
	/// A TSP surface opened, applied a frame, changed state, was adopted, or
	/// was dropped ([`crate::Surfaces::get`] then answers `None`).
	SurfaceChanged(SurfaceId),
	/// A frame added a `media` node naming a file (with its subtree) or
	/// pointed one at another file. An embedder that shows such files as
	/// they were when named (not when they scroll into view) reads it now.
	/// A restored snapshot names none: its files may have changed since.
	MediaNamed(NamedMedia),
	/// APC `cmp;q`: the shell asks for a native completion popover. Only the
	/// window showing the pane answers, with [`crate::completion::ack`] and
	/// then [`crate::completion::pick`] or [`crate::completion::dismiss`].
	Completion(crate::completion::Request),
	/// APC `cmp;end;<id>`: the shell's widget for request `id` stopped
	/// waiting (answered, timed out or input reached it) and reads no more:
	/// a popover still showing the request closes unanswered.
	CompletionEnded(u64),
	/// APC `cmp;found`: the candidates the shell's widget found for the
	/// filter of its request's popover ([`crate::completion::find`]); they
	/// replace those it showed.
	CompletionFound(crate::completion::Found),
	/// The shell reported its state for a native prompt: at a new prompt
	/// (`npp;s`, `new_prompt`) or while it is up (`npp;m`). Tern's segment
	/// engine watches it.
	PromptState {
		/// What the shell reported.
		state:      crate::prompt_bar::model::ShellState,
		/// It is the next prompt's (`s`), not a change while it is up (`m`).
		new_prompt: bool,
	},
}
