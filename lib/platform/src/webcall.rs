//! Driving a web view's page: operations that answer ([`WebCall`], answered
//! as [`WebViewEvent::Answer`](crate::WebViewEvent::Answer)) and what a driven
//! page reports on its own ([`WebPageEvent`], as
//! [`WebViewEvent::Page`](crate::WebViewEvent::Page)). It is the vocabulary an
//! agent's browser or a test drives an embedded page with.
//!
//! [`Host::webview_call`](crate::Host::webview_call) runs a call on a web
//! view. Its answer arrives with the caller's id, or at once from the call
//! when the host answers without the page (an unknown view, a capability the
//! host lacks). A page becomes *driven* with its first call: from then on it
//! reports [`WebPageEvent`]s, and the host keeps the settings calls made
//! ([`WebCall::Scripts`], [`WebCall::Dialogs`], …). A page nobody drives
//! behaves exactly as the engine shows it.
//!
//! Scripts talk back through two message handlers a driven page gets, in
//! the page's world and in the host's isolated world:
//! `webkit.messageHandlers.stencil.postMessage(text)` reports
//! [`WebPageEvent::Message`], and
//! `webkit.messageHandlers.stencilFrame.postMessage(name)` names the frame
//! it runs in ([`WebPageEvent::Frame`]), so [`WebCall::Eval`] can run there.
//! Only string messages are reported.

use std::path::PathBuf;

use crate::{Modifiers, PointerButton, Rect};

/// The JavaScript world a script runs in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebWorld {
	/// The page's own globals.
	#[default]
	Page,
	/// The host's isolated world: the page's DOM with globals of its own,
	/// which the page's scripts can neither see nor change. They persist
	/// for the document's life.
	Isolated,
}

/// How [`WebCall::Capture`] encodes its image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageEncoding {
	/// Lossless PNG.
	#[default]
	Png,
	/// JPEG at this quality (1–100).
	Jpeg(u8),
}

impl ImageEncoding {
	/// File format produced by the capture encoder.
	pub const fn file_type(self) -> stencil_filetype::FileType {
		match self {
			Self::Png => stencil_filetype::FileType::Png,
			Self::Jpeg(_) => stencil_filetype::FileType::Jpeg,
		}
	}
}

/// An operation on a web view's page
/// ([`Host::webview_call`](crate::Host::webview_call)); what each answers is
/// a [`WebAnswer`].
#[derive(Clone, Debug, PartialEq)]
pub enum WebCall {
	/// Find case-insensitively, wrapping. `None` starts a query, `Some`
	/// steps backwards (`true`) or forwards, and empty text ends the search.
	/// Answers [`WebAnswer::Find`] when the engine reports a count, else
	/// [`WebAnswer::Done`].
	Find {
		/// The literal text.
		text:      String,
		/// The direction for a step, or `None` for a new query.
		backwards: Option<bool>,
	},
	/// Calls `function` (the source of a JavaScript function expression)
	/// with `args` (the text of a JSON array) in `frame` (`None`: the main
	/// frame; else a name a [`WebPageEvent::Frame`] reported) and `world`,
	/// awaiting a returned promise. Answers [`WebAnswer::Value`] with the
	/// result as JSON text (`None` for `undefined`); a thrown value answers
	/// an error carrying its message and stack.
	Eval {
		/// The function's source.
		function: String,
		/// Its arguments as a JSON array.
		args:     String,
		/// Where its globals are.
		world:    WebWorld,
		/// The frame it runs in.
		frame:    Option<String>,
	},
	/// An image of the page: of `rect` (page CSS px from the viewport's top
	/// left; `None`: the viewport), or of the whole document with `full`, at
	/// `scale` device pixels per CSS px. Answers [`WebAnswer::Image`].
	Capture {
		/// The area.
		rect:   Option<Rect>,
		/// The whole document rather than the viewport.
		full:   bool,
		/// Device pixels per CSS px.
		scale:  f64,
		/// The image's encoding.
		format: ImageEncoding,
	},
	/// The whole document as a PDF. Answers [`WebAnswer::Pdf`].
	Pdf,
	/// Plays trusted input into the page, in order, in page CSS px, without
	/// taking keyboard focus from the app. Answers [`WebAnswer::Done`] once
	/// the page has it.
	Input(Vec<WebInput>),
	/// An editing command on the page's selection (copy, cut and paste use
	/// the system clipboard). Answers [`WebAnswer::Done`].
	Edit(WebEdit),
	/// Every cookie of the page's website data store. Answers
	/// [`WebAnswer::Cookies`].
	Cookies,
	/// Stores a cookie. Answers [`WebAnswer::Done`].
	SetCookie(WebCookie),
	/// Deletes the cookie called `name` of `domain` and `path` (none such is
	/// no error). Answers [`WebAnswer::Done`].
	DeleteCookie {
		/// Its name.
		name:   String,
		/// Its domain, as stored.
		domain: String,
		/// Its path.
		path:   String,
	},
	/// Replaces the app's scripts run in every document the page loads from
	/// now on (the host's own stay). Answers [`WebAnswer::Done`].
	Scripts(Vec<WebScript>),
	/// The user agent pages see (`None`: the default, the app's
	/// [`WebViewPolicy::user_agent`](crate::WebViewPolicy::user_agent)).
	/// Answers [`WebAnswer::Done`].
	Agent(Option<String>),
	/// The appearance pages see through `prefers-color-scheme` (`Some(true)`:
	/// dark; `None`: the window's). Answers [`WebAnswer::Done`].
	Appearance(Option<bool>),
	/// The CSS media type pages see (`print`, `screen`; `None`: the
	/// engine's). Answers [`WebAnswer::Done`].
	Media(Option<String>),
	/// Reports JavaScript dialogs ([`WebPageEvent::Dialog`]), each kept open
	/// until [`WebCall::Dialog`] answers it; `false` gives the engine's
	/// answers again (an alert is dismissed, a confirm refused, a prompt
	/// canceled). Answers [`WebAnswer::Done`].
	Dialogs(bool),
	/// Answers the open dialog: accepted (a prompt with `text`, else its
	/// default) or dismissed. Answers [`WebAnswer::Done`]; an error when no
	/// dialog is open.
	Dialog {
		/// Accept rather than dismiss.
		accept: bool,
		/// A prompt's answer.
		text:   Option<String>,
	},
	/// Answers the open file chooser ([`WebPageEvent::Chooser`]) with these
	/// files, or cancels it (`None`). Answers [`WebAnswer::Done`]; an error
	/// when no chooser is open.
	Files(Option<Vec<PathBuf>>),
	/// Saves downloads into this directory and reports them
	/// ([`WebPageEvent::Download`]); `None`: the engine's default. Answers
	/// [`WebAnswer::Done`].
	Downloads(Option<PathBuf>),
	/// Restricts navigations and network subresource loads to HTTP(S) URLs
	/// without user information at these hosts (exact host names or
	/// `*.example.com` for a domain and its subdomains). Reports blocked
	/// navigations ([`WebPageEvent::Blocked`]); `None` clears the restriction.
	/// Answers [`WebAnswer::Done`] once in force.
	Allow(Option<Vec<String>>),
	/// Answers HTTP authentication challenges with this user name and
	/// password (`None`: the engine's default). Answers [`WebAnswer::Done`].
	Credentials(Option<(String, String)>),
	/// Accepts invalid TLS certificates (`false`: the engine's checks).
	/// Answers [`WebAnswer::Done`].
	Insecure(bool),
}

/// One step of trusted input ([`WebCall::Input`]).
#[derive(Clone, Debug, PartialEq)]
pub enum WebInput {
	/// The pointer moves to `(x, y)` (page CSS px), or presses or releases
	/// `button` there; `clicks` counts a press's clicks (2 for a double
	/// click's second press).
	Mouse {
		/// Move, press or release.
		action: PointerAction,
		/// Horizontal position.
		x:      f64,
		/// Vertical position.
		y:      f64,
		/// The button pressed, released or held.
		button: PointerButton,
		/// The press's click count.
		clicks: u32,
		/// The modifiers held.
		mods:   Modifiers,
	},
	/// The wheel over `(x, y)` scrolls by `(dx, dy)` CSS px (positive:
	/// right, down).
	Wheel {
		/// Horizontal position.
		x:    f64,
		/// Vertical position.
		y:    f64,
		/// Horizontal distance.
		dx:   f64,
		/// Vertical distance.
		dy:   f64,
		/// The modifiers held.
		mods: Modifiers,
	},
	/// A key goes down or up. `key` is its DOM key value (`a`, `A`, `Enter`,
	/// `ArrowLeft`, `Shift`, `F5`), `code` its DOM code where the key value
	/// is ambiguous (`KeyA`, `Numpad1`), `text` what a press types (default:
	/// `key` when it is one character; none for named keys).
	Key {
		/// Down rather than up.
		down: bool,
		/// The DOM key value.
		key:  String,
		/// The DOM code.
		code: Option<String>,
		/// The text a press types.
		text: Option<String>,
		/// The modifiers held.
		mods: Modifiers,
	},
	/// Text inserted at the page's selection as typing inserts it (an input
	/// method's commit), without key events.
	Text(String),
}

/// What a [`WebInput::Mouse`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerAction {
	/// The pointer moves (holding the button, a drag).
	Move,
	/// The button goes down.
	Down,
	/// The button goes up.
	Up,
}

/// An editing command ([`WebCall::Edit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebEdit {
	/// Copies the selection to the system clipboard.
	Copy,
	/// Cuts the selection to the system clipboard.
	Cut,
	/// Pastes the system clipboard at the selection.
	Paste,
	/// Selects everything in the focused field or document.
	SelectAll,
	/// Undoes the last edit.
	Undo,
	/// Redoes the last undone edit.
	Redo,
}

/// A cookie of a page's website data store.
#[derive(Clone, Debug, PartialEq)]
pub struct WebCookie {
	/// Its name.
	pub name:      String,
	/// Its value.
	pub value:     String,
	/// Its domain (a leading `.` includes subdomains).
	pub domain:    String,
	/// Its path.
	pub path:      String,
	/// When it expires, in seconds since the Unix epoch; `None` at the end
	/// of the session.
	pub expires:   Option<f64>,
	/// Hidden from scripts.
	pub http_only: bool,
	/// Sent over secure connections only.
	pub secure:    bool,
	/// `Lax`, `Strict` or `None`, when set.
	pub same_site: Option<String>,
}

/// A script the app runs in every document a page loads
/// ([`WebCall::Scripts`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebScript {
	/// Its source.
	pub source:     String,
	/// Where its globals are.
	pub world:      WebWorld,
	/// Every frame's document, not only the main frame's.
	pub all_frames: bool,
	/// Once the document is parsed (`DOMContentLoaded`), rather than before
	/// any of its own scripts run.
	pub at_end:     bool,
}

/// What a [`WebCall`] answers.
#[derive(Clone, PartialEq)]
pub enum WebAnswer {
	/// A find result. Some engines only know a count for no matches.
	Find {
		/// Number of matches on the page.
		count:   usize,
		/// One-based index when the engine reports one.
		current: Option<usize>,
	},
	/// It took effect.
	Done,
	/// [`WebCall::Eval`]'s result as JSON text (`None`: `undefined`).
	Value(Option<String>),
	/// [`WebCall::Capture`]'s image.
	Image {
		/// The encoded image.
		data:   Vec<u8>,
		/// Its MIME type.
		mime:   &'static str,
		/// Width in pixels.
		width:  u32,
		/// Height in pixels.
		height: u32,
	},
	/// [`WebCall::Pdf`]'s document.
	Pdf(Vec<u8>),
	/// [`WebCall::Cookies`]'s cookies.
	Cookies(Vec<WebCookie>),
}

impl std::fmt::Debug for WebAnswer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Done => f.write_str("Done"),
			Self::Find { count, current } => {
				f.debug_tuple("Find").field(count).field(current).finish()
			},
			Self::Value(value) => f.debug_tuple("Value").field(value).finish(),
			Self::Image { data, mime, width, height } => {
				write!(f, "Image({mime} {width}x{height}, {} bytes)", data.len())
			},
			Self::Pdf(data) => write!(f, "Pdf({} bytes)", data.len()),
			Self::Cookies(cookies) => f.debug_tuple("Cookies").field(cookies).finish(),
		}
	}
}

/// Engines exposing WebKit's native find only through the DOM (the remote
/// web engine protocol). Run in the isolated world so page scripts cannot
/// replace `find`. Reset the selection on a new query, not on a step.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) const FIND_SCRIPT: &str = "(text, backwards) => {
	if (backwards == null || !text) window.getSelection()?.removeAllRanges();
	return !text || window.find(text, false, !!backwards, true, false, true);
}";

/// `WKWebView` has the same find selector on both Apple platforms. A
/// successful search reports only that it found a match, not how many.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) fn wk_find(
	web: &objc2::runtime::AnyObject,
	text: &str,
	backwards: Option<bool>,
	answer: impl Fn(WebAnswer) + 'static,
) {
	use objc2::{
		msg_send,
		rc::Retained,
		runtime::{AnyClass, AnyObject},
	};
	let class = AnyClass::get(c"WKFindConfiguration").expect("WebKit defines it");
	let clear = text.is_empty();
	let done = block2::RcBlock::new(move |result: *mut AnyObject| {
		// SAFETY: WebKit passes a live WKFindResult on the main thread.
		let found: bool = unsafe { msg_send![result, matchFound] };
		answer(if clear || found {
			WebAnswer::Done
		} else {
			WebAnswer::Find { count: 0, current: None }
		});
	});
	let text = objc2_foundation::NSString::from_str(text);
	// SAFETY: both callers pass a live WKWebView on the main thread.
	// WebKit copies the completion block and configuration.
	unsafe {
		let config: Retained<AnyObject> = msg_send![class, new];
		let _: () = msg_send![&*config, setCaseSensitive: false];
		let _: () = msg_send![&*config, setWraps: true];
		let _: () = msg_send![&*config, setBackwards: backwards.unwrap_or(false)];
		let _: () =
			msg_send![web, findString: &*text, withConfiguration: &*config, completionHandler: &*done];
	}
}

/// What a driven page reports on its own
/// ([`WebViewEvent::Page`](crate::WebViewEvent::Page)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebPageEvent {
	/// A script posted `body` to the `stencil` message handler, in `world`,
	/// from a frame (`main`: the main frame) showing `url`.
	Message {
		/// The posted text.
		body:  String,
		/// The world it was posted from.
		world: WebWorld,
		/// Posted from the main frame.
		main:  bool,
		/// The frame's address.
		url:   String,
	},
	/// A script named its frame `name` (the `stencilFrame` handler):
	/// [`WebCall::Eval`] runs there by that name from now on.
	Frame {
		/// The name.
		name: String,
		/// It is the main frame.
		main: bool,
		/// The frame's address.
		url:  String,
	},
	/// A JavaScript dialog waits for [`WebCall::Dialog`] (while
	/// [`WebCall::Dialogs`] reports them).
	Dialog {
		/// Which dialog.
		kind:    DialogKind,
		/// Its message.
		message: String,
		/// A prompt's default answer.
		default: Option<String>,
		/// The address of the frame that opened it.
		url:     String,
	},
	/// A file input asks for files; [`WebCall::Files`] answers.
	Chooser {
		/// It takes several files.
		multiple:    bool,
		/// It takes directories.
		directories: bool,
	},
	/// A download (while [`WebCall::Downloads`] saves them) started,
	/// finished or failed.
	Download {
		/// The host's id for it, the same in all its reports.
		id:    u64,
		/// Where it comes from.
		url:   String,
		/// Where it is saved, once known.
		path:  Option<PathBuf>,
		/// How it is doing.
		state: DownloadState,
	},
	/// A navigation's response arrived, for the main frame or a frame.
	Response {
		/// Its address.
		url:     String,
		/// The HTTP status (0 when not HTTP).
		status:  u16,
		/// Its MIME type.
		mime:    String,
		/// Its headers.
		headers: Vec<(String, String)>,
		/// It is the main frame's.
		main:    bool,
	},
	/// A main-frame navigation committed to this address: the new document
	/// replaced the old.
	Committed(String),
	/// The main frame's document at this address finished loading (its
	/// `load` event).
	Loaded(String),
	/// [`WebCall::Allow`] blocked a navigation to this address.
	Blocked(String),
}

/// Which JavaScript dialog ([`WebPageEvent::Dialog`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogKind {
	/// `alert()`.
	Alert,
	/// `confirm()`.
	Confirm,
	/// `prompt()`.
	Prompt,
	/// Leaving a page whose `beforeunload` handler asks to stay.
	BeforeUnload,
}

/// How a download is doing ([`WebPageEvent::Download`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadState {
	/// It started.
	Started,
	/// It is saved.
	Finished,
	/// It failed, with the engine's message.
	Failed(String),
}

/// The answer of hosts that cannot drive web pages.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn unsupported() -> Result<WebAnswer, String> {
	tracing::debug!("a web page call is not supported on this platform");
	Err(stencil_i18n::tr!("web_error.drive_unsupported").into_owned())
}
