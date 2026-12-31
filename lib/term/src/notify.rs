//! Desktop notifications: the OSC 9, OSC 99 and OSC 777 protocols.
//!
//! Every entry point takes the complete OSC payload *including* the numeric
//! code and its `;` — what the parser's `Osc` event carries — and returns
//! [`NotifyAction`]s for the embedder. Replies are OSC payloads: the embedder
//! frames them as `ESC ] <payload> ST` and writes them to the child.

mod filter;

use std::fmt;

use stencil_cache::Lru;
use stencil_encoding::base64::{Decoder, decode_python_bounded};

pub use self::filter::{FilterError, NotificationFilter};

/// The urgency of a notification (OSC 99's `u` key).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Urgency {
	/// `u=0`, for information that can wait.
	Low,
	/// `u=1`, the default.
	#[default]
	Normal,
	/// `u=2`, for urgent messages.
	Critical,
}

impl Urgency {
	/// The urgency for a `u` key value; `None` for anything else.
	const fn from_code(code: i64) -> Option<Self> {
		match code {
			0 => Some(Self::Low),
			1 => Some(Self::Normal),
			2 => Some(Self::Critical),
			_ => None,
		}
	}
}

/// When the terminal should honor a notification (OSC 99's `o` key): the
/// embedder applies this, it needs to know whether the window has focus and is
/// visible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Occasion {
	/// `o=always`, the default: show it whatever the window is doing.
	#[default]
	Always,
	/// `o=unfocused`: only when the window does not have the keyboard focus.
	Unfocused,
	/// `o=invisible`: only when the window is unfocused and not visible.
	Invisible,
}

impl Occasion {
	/// The occasion for an `o` key value; `None` for anything else.
	fn from_value(value: &str) -> Option<Self> {
		match value {
			"always" => Some(Self::Always),
			"unfocused" => Some(Self::Unfocused),
			"invisible" => Some(Self::Invisible),
			_ => None,
		}
	}
}

/// What the terminal does when the user activates a notification (OSC 99's `a`
/// key). Focus is the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NotifyActions(u8);

impl NotifyActions {
	/// `focus`: bring the window the notification came from to the front.
	pub const FOCUS: Self = Self(1);
	/// `report`: send `OSC 99 ; i=<id> ; [<button>] ST` back to the program.
	pub const REPORT: Self = Self(2);

	/// Whether every action of `other` is requested.
	pub const fn contains(self, other: Self) -> bool {
		self.0 & other.0 == other.0
	}

	/// Adds the actions of `other`.
	pub const fn insert(&mut self, other: Self) {
		self.0 |= other.0;
	}

	/// Removes the actions of `other`.
	pub const fn remove(&mut self, other: Self) {
		self.0 &= !other.0;
	}
}

impl Default for NotifyActions {
	/// kitty's default: focus the window, do not report.
	fn default() -> Self {
		Self::FOCUS
	}
}

impl std::ops::BitOr for NotifyActions {
	type Output = Self;

	fn bitor(self, rhs: Self) -> Self {
		Self(self.0 | rhs.0)
	}
}

impl std::ops::BitOrAssign for NotifyActions {
	fn bitor_assign(&mut self, rhs: Self) {
		self.0 |= rhs.0;
	}
}

/// The state of `ConEmu`'s `OSC 9;4` progress report, which kitty shows as a
/// progress bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ProgressState {
	/// `0`: no progress to report, clear the indicator.
	#[default]
	Unset,
	/// `1`: progress at a certain percentage.
	Set,
	/// `2`: the operation failed.
	Error,
	/// `3`: the operation is running, progress unknown.
	Indeterminate,
	/// `4`: the operation is paused.
	Paused,
}

/// Capabilities of the embedder's notification service, reported to programs by
/// the OSC 99 capability query. The default is the full support kitty's Linux
/// desktop integration has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotifySupport {
	/// Whether a notification body is displayed at all; a platform without
	/// bodies only shows the title.
	pub body:         bool,
	/// Whether notification buttons are displayed.
	pub buttons:      bool,
	/// Whether the platform tells the terminal when a notification is closed.
	pub close_events: bool,
}

impl Default for NotifySupport {
	fn default() -> Self {
		Self { body: true, buttons: true, close_events: true }
	}
}

/// A notification to show, with all its chunks assembled and the protocol's
/// defaults applied.
///
/// The embedder decides whether to actually show it: the `o` occasion needs to
/// know about focus and visibility, which this module does not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
	/// The program's identifier (`i`), empty when it sent none.
	pub id:              String,
	/// The title. A notification always has one: a body without a title is
	/// promoted to the title, and nothing at all means nothing is shown.
	pub title:           String,
	/// The body, empty when the program sent none.
	pub body:            String,
	/// The application name (`f`), for filtering and for finding an icon.
	pub app_name:        String,
	/// The notification types (`t`), for filtering.
	pub types:           Vec<String>,
	/// The icon names the program asked for (`n`), most preferred first.
	pub icon_names:      Vec<String>,
	/// The icon image (PNG, JPEG or GIF) transmitted with the notification or
	/// found in the icon cache by its `g` key.
	pub icon_data:       Option<Vec<u8>>,
	/// Button labels; activating one reports its 1-based number.
	pub buttons:         Vec<String>,
	/// The sound to play (`s`); `system` when the program sent none.
	pub sound:           String,
	/// The urgency, `normal` when the program sent none.
	pub urgency:         Urgency,
	/// When to honor the request.
	pub occasion:        Occasion,
	/// How long to show it for, in milliseconds: `-1` leaves it to the
	/// platform, `0` means never expire.
	pub timeout_ms:      i32,
	/// What to do when the user activates it.
	pub actions:         NotifyActions,
	/// Whether the program wants an escape code when the notification closes
	/// (`c=1`).
	pub close_reporting: bool,
}

impl Notification {
	/// Whether activating the notification sends a report to the program.
	pub const fn report_requested(&self) -> bool {
		self.actions.contains(NotifyActions::REPORT)
	}

	/// Whether activating the notification focuses the window it came from.
	pub const fn focus_requested(&self) -> bool {
		self.actions.contains(NotifyActions::FOCUS)
	}

	/// The identifier replies use: the `i` key, or `0` when the program sent
	/// none (the protocol's backwards compatibility rule).
	pub fn id_or_zero(&self) -> &str {
		if self.id.is_empty() { "0" } else { &self.id }
	}
}

/// What the embedder must do for one notification escape code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NotifyAction {
	/// Show this notification; if its id is not empty it replaces any
	/// notification with the same id that is still displayed.
	Show(Notification),
	/// Close the notification with this id (`p=close`). Nothing happens when
	/// no such notification is displayed.
	Close(String),
	/// Send these bytes to the program, framed as `ESC ] <payload> ST`.
	Reply(Vec<u8>),
	/// Show this progress in the window's progress indicator (`ConEmu`'s
	/// `OSC 9;4`). Expiry policy is the embedder's: kitty clears a stale
	/// report after 60 seconds, or 5 seconds after reaching 100%.
	Progress {
		/// What the program reported.
		state:   ProgressState,
		/// The percentage to display, 0-100.
		percent: u8,
	},
}

/// Strips every character outside `a-zA-Z0-9-_+.` and truncates to 512
/// characters.
pub(crate) fn sanitize_id(value: &str) -> String {
	value
		.chars()
		.filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '.'))
		.take(512)
		.collect()
}

/// The longest title or body the terminal keeps, in characters.
const TEXT_LIMIT: usize = 1024;
/// The longest button label, in characters.
const BUTTON_LIMIT: usize = 256;
/// The number of buttons kept.
const MAX_BUTTONS: usize = 8;
/// Per list (`n`, `t`) and per decoded metadata value (`n`, `t`, `f`, `s`).
const MAX_METADATA_ITEMS: usize = 32;
const MAX_METADATA_BYTES: usize = 1024;
/// The number of notifications tracked for `p=alive` and `p=close`.
const MAX_LIVE: usize = 128;
/// The most icon data cached per notification payload, in bytes.
const MAX_PAYLOAD: usize = 4 * 1024 * 1024;
/// The most icon data cached in total, in bytes.
const MAX_ICON_CACHE: usize = 128 * 1024 * 1024;

/// The `p` key: what the escape code's payload carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PayloadKind {
	/// An unknown type: the payload is ignored, for forward compatibility.
	#[default]
	Unknown,
	/// `title`: the notification's title.
	Title,
	/// `body`: the notification's body.
	Body,
	/// `?`: a capability query.
	Query,
	/// `close`: close a previous notification.
	Close,
	/// `icon`: icon image data.
	Icon,
	/// `alive`: ask which notifications are still displayed.
	Alive,
	/// `buttons`: the button labels.
	Buttons,
}

impl PayloadKind {
	/// The kind a `p` key value names; unknown values are
	/// [`PayloadKind::Unknown`].
	fn from_value(value: &str) -> Self {
		match value {
			"title" => Self::Title,
			"body" => Self::Body,
			"?" => Self::Query,
			"close" => Self::Close,
			"icon" => Self::Icon,
			"alive" => Self::Alive,
			"buttons" => Self::Buttons,
			_ => Self::Unknown,
		}
	}

	/// Whether the payload is text that is appended to a field.
	const fn is_text(self) -> bool {
		matches!(self, Self::Title | Self::Body | Self::Buttons)
	}
}

/// Collects the bytes of one payload, with kitty's cap: once more than
/// [`MAX_PAYLOAD`] bytes have been collected, the rest counts as truncated and
/// is dropped.
#[derive(Debug)]
struct DataStore {
	buf:       Vec<u8>,
	size:      usize,
	truncated: usize,
}

impl DataStore {
	/// An empty store.
	const fn new() -> Self {
		Self { buf: Vec::new(), size: 0, truncated: 0 }
	}

	/// Adds one chunk (or counts it as truncated).
	fn push(&mut self, data: &[u8]) {
		if data.is_empty() {
			return;
		}
		if self.size > MAX_PAYLOAD {
			self.truncated += data.len();
		} else {
			self.size += data.len();
			self.buf.extend_from_slice(data);
		}
	}

	/// The collected bytes and how many were dropped.
	fn finish(self) -> (Vec<u8>, usize) {
		(self.buf, self.truncated)
	}
}

/// One payload's bytes: either raw text or base64 chunks still being decoded
/// across escape codes.
#[derive(Debug)]
struct PayloadBuffer {
	store:   DataStore,
	decoder: Decoder,
}

impl PayloadBuffer {
	/// An empty buffer.
	fn new() -> Self {
		Self { store: DataStore::new(), decoder: Decoder::default() }
	}

	/// Adds raw text; any partial base64 quantum from an earlier chunk is
	/// dropped, as kitty does when a payload switches encoding.
	fn add_plain(&mut self, data: &[u8]) {
		self.decoder.reset();
		self.store.push(data);
	}

	/// Adds base64 data, dropping the chunk when it is not valid base64.
	fn add_base64(&mut self, data: &[u8]) {
		if let Some(decoded) = self.decoder.feed(data) {
			self.store.push(&decoded);
		}
	}

	/// The decoded bytes and how many were dropped.
	fn finish(self) -> (Vec<u8>, usize) {
		self.store.finish()
	}
}

/// A notification being assembled: OSC 99 may send its fields across several
/// escape codes, and the program can update a notification it already sent.
#[derive(Debug)]
struct Pending {
	// The fields that end up on the notification.
	title:           String,
	body:            String,
	buttons:         Vec<String>,
	icon_data:       Option<Vec<u8>>,
	icon_names:      Vec<String>,
	app_name:        String,
	types:           Vec<String>,
	sound:           String,
	id:              String,
	actions:         NotifyActions,
	// Fields that distinguish "not sent" from their default.
	urgency:         Option<Urgency>,
	occasion:        Option<Occasion>,
	timeout_ms:      i32,
	close_reporting: Option<bool>,
	icon_data_key:   String,
	// Assembly state.
	kind:            PayloadKind,
	buffer:          Option<PayloadBuffer>,
	done:            bool,
}

impl Pending {
	/// A new, empty notification: the defaults are `p=title`, `d=1`, no
	/// urgency, no occasion, `w=-1` and the focus action.
	fn new() -> Self {
		Self {
			title:           String::new(),
			body:            String::new(),
			buttons:         Vec::new(),
			icon_data:       None,
			icon_names:      Vec::new(),
			app_name:        String::new(),
			types:           Vec::new(),
			sound:           String::new(),
			id:              String::new(),
			actions:         NotifyActions::default(),
			urgency:         None,
			occasion:        None,
			// Unset: kitty uses -2 so that a chunked notification can pass an
			// explicit `w=-1` through to [`Notification::timeout_ms`].
			timeout_ms:      -2,
			close_reporting: None,
			icon_data_key:   String::new(),
			kind:            PayloadKind::Title,
			buffer:          None,
			done:            true,
		}
	}

	/// Parses the metadata section, returning the payload kind and whether the
	/// payload is base64. `None` when the metadata is malformed (a part without
	/// `=`), in which case the whole escape code is ignored.
	///
	/// `prev` is the notification still being assembled for the same screen:
	/// when it was not marked done and has the same id, its fields are merged
	/// into this one, so a chunked notification behaves as a single one.
	fn parse_metadata(
		&mut self,
		metadata: &str,
		prev: Option<&mut Self>,
	) -> Option<(PayloadKind, bool)> {
		let mut kind = PayloadKind::Title;
		let mut encoded = false;
		for part in metadata.split(':') {
			if part.is_empty() {
				continue;
			}
			let (key, value) = part.split_once('=')?;
			match key {
				"p" => kind = PayloadKind::from_value(value),
				"i" => self.id = sanitize_id(value),
				"e" => encoded = value == "1",
				"d" => self.done = value != "0",
				"a" => self.parse_actions(value),
				"o" => {
					if let Some(occasion) = Occasion::from_value(value) {
						self.occasion = Some(occasion);
					}
				},
				"u" => {
					if let Some(urgency) = value.parse().ok().and_then(Urgency::from_code) {
						self.urgency = Some(urgency);
					}
				},
				"c" => self.close_reporting = Some(value != "0"),
				"g" => self.icon_data_key = sanitize_id(value),
				"n" => {
					if self.icon_names.len() < MAX_METADATA_ITEMS
						&& let Some(name) = decode_str(value)
					{
						self.icon_names.push(name);
					}
				},
				"f" => {
					if let Some(name) = decode_str(value) {
						self.app_name = name;
					}
				},
				"t" => {
					if self.types.len() < MAX_METADATA_ITEMS
						&& let Some(kind) = decode_str(value)
					{
						self.types.push(kind);
					}
				},
				"w" => {
					if let Ok(value) = value.parse::<i64>() {
						self.timeout_ms = value.max(-1) as i32;
					}
				},
				"s" => {
					if let Some(name) = decode_str(value) {
						self.sound = name;
					}
				},
				_ => (),
			}
		}
		if let Some(prev) = prev.filter(|prev| !prev.done && prev.id == self.id) {
			self.merge(prev);
		}
		Some((kind, encoded))
	}

	/// Applies an `a` key value: a comma separated list of `focus`/`report`,
	/// each optionally prefixed with `-` to turn it off.
	fn parse_actions(&mut self, value: &str) {
		for action in value.split(',') {
			// kitty strips every leading sign, so `--focus` turns focus off
			// and `+focus` turns it on.
			let remove = action.starts_with('-');
			let action = action.trim_start_matches(['-', '+']);
			let action = match action {
				"focus" => NotifyActions::FOCUS,
				"report" => NotifyActions::REPORT,
				_ => continue,
			};
			if remove {
				self.actions.remove(action);
			} else {
				self.actions.insert(action);
			}
		}
	}

	/// Inherits the fields of the notification the program is continuing or
	/// replacing, as kitty does for a not-yet-done notification with the same
	/// id.
	fn merge(&mut self, prev: &mut Self) {
		self.actions.insert(prev.actions);
		self.title = std::mem::take(&mut prev.title);
		self.body = std::mem::take(&mut prev.body);
		if self.occasion.is_none() {
			self.occasion = prev.occasion;
		}
		if self.urgency.is_none() {
			self.urgency = prev.urgency;
		}
		if self.close_reporting.is_none() {
			self.close_reporting = prev.close_reporting;
		}
		if self.icon_data_key.is_empty() {
			self.icon_data_key = std::mem::take(&mut prev.icon_data_key);
		}
		for (old, new) in
			[(&mut prev.icon_names, &mut self.icon_names), (&mut prev.types, &mut self.types)]
		{
			if old.is_empty() {
				continue;
			}
			new.truncate(MAX_METADATA_ITEMS - old.len());
			old.append(new);
			*new = std::mem::take(old);
		}
		if self.app_name.is_empty() {
			self.app_name = std::mem::take(&mut prev.app_name);
		}
		self.buttons = std::mem::take(&mut prev.buttons);
		if self.sound.is_empty() {
			self.sound = std::mem::take(&mut prev.sound);
		}
		if self.timeout_ms < -1 {
			self.timeout_ms = prev.timeout_ms;
		}
		self.icon_data = prev.icon_data.take();
	}

	/// Stores one chunk of a payload: for the same payload kind as the
	/// previous notification the buffer carries over, so text and base64 data
	/// can be split anywhere; otherwise the previous buffer is committed first.
	fn set_payload(
		&mut self,
		kind: PayloadKind,
		encoded: bool,
		payload: &[u8],
		prev: Option<&mut Self>,
	) {
		match prev {
			Some(prev) if prev.kind == kind => {
				self.kind = kind;
				self.buffer = prev.buffer.take();
			},
			Some(prev) => {
				if let Some(buffer) = prev.buffer.take() {
					self.kind = prev.kind;
					let (data, truncated) = buffer.finish();
					self.commit(&data, truncated);
				}
			},
			None => (),
		}
		if self.buffer.is_none() {
			self.kind = kind;
			self.buffer = Some(PayloadBuffer::new());
		}
		if let Some(buffer) = self.buffer.as_mut() {
			if encoded {
				buffer.add_base64(payload);
			} else {
				buffer.add_plain(payload);
			}
		}
	}

	/// Appends a finished payload to the field it belongs to.
	fn commit(&mut self, data: &[u8], truncated: usize) {
		if data.is_empty() {
			return;
		}
		match self.kind {
			kind if kind.is_text() => {
				let text = if truncated > 0 {
					" too long, truncated".to_owned()
				} else {
					String::from_utf8_lossy(data).into_owned()
				};
				match kind {
					PayloadKind::Title => append_limited(&mut self.title, &text, TEXT_LIMIT),
					PayloadKind::Body => append_limited(&mut self.body, &text, TEXT_LIMIT),
					PayloadKind::Buttons => {
						for label in text
							.split('\u{2028}')
							.filter(|label| !label.is_empty())
							.take(MAX_BUTTONS - self.buttons.len())
						{
							self
								.buttons
								.push(label.chars().take(BUTTON_LIMIT).collect());
						}
					},
					_ => (),
				}
			},
			// A truncated icon is dropped entirely (kitty logs it).
			PayloadKind::Icon if truncated == 0 => self.icon_data = Some(data.to_vec()),
			_ => (),
		}
	}

	/// Turns the assembled notification into one the embedder can show, or
	/// `None` when it has no text at all (which the protocol says to ignore).
	fn finalize(mut self, icons: &mut IconCache) -> Option<Notification> {
		if let Some(buffer) = self.buffer.take() {
			let (data, truncated) = buffer.finish();
			self.commit(&data, truncated);
		}
		if !self.icon_data_key.is_empty()
			&& let Some(data) = self.icon_data.clone()
		{
			icons.insert(&self.icon_data_key, data);
		}
		let icon_data = self
			.icon_data
			.take()
			.or_else(|| icons.get(&self.icon_data_key).map(<[u8]>::to_vec));
		let (mut title, mut body) = if self.title.is_empty() {
			(self.body, String::new())
		} else {
			(self.title, self.body)
		};
		sanitize_text(&mut title);
		sanitize_text(&mut body);
		if title.is_empty() {
			return None;
		}
		Some(Notification {
			id: self.id,
			title,
			body,
			app_name: self.app_name,
			types: self.types,
			icon_names: self.icon_names,
			icon_data,
			buttons: self.buttons,
			sound: if self.sound.is_empty() {
				"system".to_owned()
			} else {
				self.sound
			},
			urgency: self.urgency.unwrap_or_default(),
			occasion: self.occasion.unwrap_or_default(),
			timeout_ms: self.timeout_ms.max(-1),
			actions: self.actions,
			close_reporting: self.close_reporting.unwrap_or(false),
		})
	}
}

/// Appends `text` to `target`, keeping at most `limit` characters.
fn append_limited(target: &mut String, text: &str, limit: usize) {
	target.push_str(text);
	truncate_chars(target, limit);
}

/// Shortens `text` to at most `limit` characters.
fn truncate_chars(text: &mut String, limit: usize) {
	if let Some((cut, _)) = text.char_indices().nth(limit) {
		text.truncate(cut);
	}
}

/// Removes the control codes that must not reach a desktop notification: C0
/// except `\n`, and C1.
fn sanitize_text(text: &mut String) {
	text.retain(|c| !matches!(c, '\u{0}'..='\u{9}' | '\u{b}'..='\u{1f}' | '\u{7f}'..='\u{9f}'));
}

/// Decodes a base64 metadata value to text; `None` when it is not valid base64
/// or not UTF-8, in which case the value is ignored.
fn decode_str(value: &str) -> Option<String> {
	String::from_utf8(decode_python_bounded(value.as_bytes(), MAX_METADATA_BYTES)?).ok()
}

/// Icon data received with a notification, keyed by the `g` key the program
/// chose, so later notifications can refer to it without retransmitting. The
/// least recently used entries are evicted past [`MAX_ICON_CACHE`] bytes.
struct IconCache {
	entries: Lru<String, Vec<u8>>,
}

impl fmt::Debug for IconCache {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("IconCache")
			.field("entries", &self.entries.len())
			.field("bytes", &self.entries.weight())
			.finish()
	}
}

impl IconCache {
	/// An empty cache.
	fn new() -> Self {
		Self { entries: Lru::new(MAX_ICON_CACHE) }
	}

	/// Stores (or replaces) the data for `key`; an icon over the budget is kept
	/// alone.
	fn insert(&mut self, key: &str, data: Vec<u8>) {
		let weight = data.len().min(MAX_ICON_CACHE);
		self.entries.insert(key.to_owned(), data, weight);
	}

	/// The data for `key`, marking it as recently used.
	fn get(&mut self, key: &str) -> Option<&[u8]> {
		self.entries.get(key).map(|data| data.as_slice())
	}

	/// Forgets everything.
	fn clear(&mut self) {
		self.entries.clear();
	}
}

/// The notification state of one screen: chunked OSC 99 assembly, the
/// notifications that can still be closed, the icon cache and the `ConEmu`
/// progress report.
#[derive(Debug)]
pub(crate) struct Notifications {
	support:          NotifySupport,
	icons:            IconCache,
	pending:          Option<Pending>,
	/// Identifiers of the notifications that are displayed, oldest first.
	live:             Vec<String>,
	progress:         ProgressState,
	progress_percent: u8,
}

impl Notifications {
	/// Empty state with full platform support.
	pub(crate) fn new() -> Self {
		Self {
			support:          NotifySupport::default(),
			icons:            IconCache::new(),
			pending:          None,
			live:             Vec::new(),
			progress:         ProgressState::Unset,
			progress_percent: 0,
		}
	}

	/// Sets what the platform can do, which changes the capability query reply.
	pub(crate) const fn set_support(&mut self, support: NotifySupport) {
		self.support = support;
	}

	/// Forgets everything (a terminal reset): the pending notification, the
	/// tracked ids, the icon cache and the progress.
	pub(crate) fn reset(&mut self) {
		self.icons.clear();
		self.pending = None;
		self.live.clear();
		self.set_progress(ProgressState::Unset, 0);
	}

	/// The progress last reported (state and percent); `None` once cleared.
	pub(crate) fn progress(&self) -> Option<(ProgressState, u8)> {
		(self.progress != ProgressState::Unset).then_some((self.progress, self.progress_percent))
	}

	/// Puts the progress at `state` and `percent` without a report: a
	/// snapshot's, or [`ProgressState::Unset`] to clear it.
	pub(crate) const fn set_progress(&mut self, state: ProgressState, percent: u8) {
		self.progress = state;
		self.progress_percent = percent;
	}

	/// Forgets a notification's id, so it is neither closed nor reported alive
	/// again.
	fn forget(&mut self, id: &str) {
		if let Some(at) = self.live.iter().position(|live| live == id) {
			self.live.remove(at);
		}
	}

	/// Tracks a notification id, evicting the oldest past [`MAX_LIVE`] like
	/// kitty's in-progress list.
	fn track(&mut self, id: &str) {
		if id.is_empty() {
			return;
		}
		self.forget(id);
		self.live.push(id.to_owned());
		if self.live.len() > MAX_LIVE {
			self.live.remove(0);
		}
	}

	/// Finishes an assembled notification: `Show` when it has any text.
	fn show(&mut self, pending: Pending) -> Vec<NotifyAction> {
		let Some(notification) = pending.finalize(&mut self.icons) else {
			return Vec::new();
		};
		self.track(&notification.id);
		vec![NotifyAction::Show(notification)]
	}

	/// OSC 9: the payload is the notification body (`iTerm2`'s protocol),
	/// except that `4;…` is `ConEmu`'s progress report, which kitty treats as
	/// progress and never as a notification. (`9;…`, `ConEmu`'s working
	/// directory, never comes here: the screen keeps it.)
	pub(crate) fn osc9(&mut self, payload: &[u8]) -> Vec<NotifyAction> {
		let _span =
			tracing::trace_span!("notification", kind = "osc9", bytes = payload.len()).entered();
		let Some(data) = payload.strip_prefix(b"9;") else {
			return Vec::new();
		};
		if let Some(fields) = data.strip_prefix(b"4;") {
			let update = self.progress_update(fields);
			if update.is_none() {
				tracing::debug!(kind = "osc9", bytes = fields.len(), "malformed progress report");
			}
			return update.into_iter().collect();
		}
		let mut pending = Pending::new();
		pending.title = String::from_utf8_lossy(data).into_owned();
		self.show(pending)
	}

	/// `OSC 9;4;<state>[;<percent>]`: the `ConEmu` progress report. Only
	/// states 1 and 4 read the percent; the others ignore what follows, so
	/// omp's `9;4;0;` clears.
	fn progress_update(&mut self, fields: &[u8]) -> Option<NotifyAction> {
		let number = |field: &[u8]| std::str::from_utf8(field).ok()?.trim().parse::<i64>().ok();
		let mut fields = fields.split(|&c| c == b';');
		let state = number(fields.next()?)?;
		// `Some(None)`: a malformed percent.
		let percent = fields.next().map(number);
		let clamp = |percent: i64| u8::try_from(percent.clamp(0, 100)).unwrap_or(100);
		match state {
			0 => {
				self.progress = ProgressState::Unset;
				self.progress_percent = 0;
			},
			1 => {
				let percent = percent.unwrap_or(Some(-1))?;
				self.progress = ProgressState::Set;
				self.progress_percent = clamp(percent);
			},
			2 => {
				self.progress = ProgressState::Error;
				self.progress_percent = 0;
			},
			3 => {
				self.progress = ProgressState::Indeterminate;
				self.progress_percent = 0;
			},
			// A paused report without a percentage keeps the last one.
			4 => {
				let percent = percent.map_or(Some(None), |p| p.map(Some))?;
				self.progress = ProgressState::Paused;
				if let Some(percent) = percent.filter(|percent| *percent > -1) {
					self.progress_percent = clamp(percent);
				}
			},
			// Unknown states are ignored (kitty logs them).
			_ => return None,
		}
		Some(NotifyAction::Progress { state: self.progress, percent: self.progress_percent })
	}

	/// OSC 777: `notify;title;body`, the rxvt-unicode protocol. Other uses of
	/// OSC 777 are ignored.
	pub(crate) fn osc777(&mut self, payload: &[u8]) -> Vec<NotifyAction> {
		let _span =
			tracing::trace_span!("notification", kind = "osc777", bytes = payload.len()).entered();
		let Some(data) = payload.strip_prefix(b"777;") else {
			return Vec::new();
		};
		let Some(data) = data.strip_prefix(b"notify;") else {
			return Vec::new();
		};
		let (title, body) = split_once(data, b';');
		let mut pending = Pending::new();
		pending.title = String::from_utf8_lossy(title).into_owned();
		pending.body = String::from_utf8_lossy(body).into_owned();
		self.show(pending)
	}

	/// OSC 99: the full notification protocol, `metadata;payload`.
	pub(crate) fn osc99(&mut self, payload: &[u8]) -> Vec<NotifyAction> {
		let _span =
			tracing::trace_span!("notification", kind = "osc99", bytes = payload.len()).entered();
		let Some(data) = payload.strip_prefix(b"99;") else {
			return Vec::new();
		};
		let (metadata, payload) = split_once(data, b';');
		let mut pending = Pending::new();
		let mut prev = self.pending.take();
		let Some((kind, encoded)) =
			pending.parse_metadata(&String::from_utf8_lossy(metadata), prev.as_mut())
		else {
			tracing::debug!(kind = "osc99", bytes = metadata.len(), "malformed notification metadata");
			return Vec::new();
		};
		match kind {
			PayloadKind::Query => return vec![NotifyAction::Reply(self.query_reply(&pending.id))],
			PayloadKind::Alive => {
				if pending.id.is_empty() {
					return Vec::new();
				}
				let ids = self.live.join(",");
				return vec![NotifyAction::Reply(
					format!("99;i={}:p=alive;{ids}", pending.id).into_bytes(),
				)];
			},
			PayloadKind::Close => {
				if pending.id.is_empty() || !self.live.contains(&pending.id) {
					return Vec::new();
				}
				self.forget(&pending.id);
				return vec![NotifyAction::Close(pending.id)];
			},
			PayloadKind::Unknown => pending.set_payload(kind, encoded, b"", prev.as_mut()),
			_ => pending.set_payload(kind, encoded, payload, prev.as_mut()),
		}
		if !pending.done {
			self.pending = Some(pending);
			return Vec::new();
		}
		self.show(pending)
	}

	/// The OSC 99 capability query reply, listing what the platform supports.
	fn query_reply(&self, id: &str) -> Vec<u8> {
		let mut kinds = vec!["title"];
		if self.support.body {
			kinds.push("body");
		}
		kinds.extend_from_slice(&["?", "close", "icon", "alive"]);
		if self.support.buttons {
			kinds.push("buttons");
		}
		let close = if self.support.close_events {
			":c=1"
		} else {
			""
		};
		format!(
			"99;i={}:p=?;a=focus,report:o=always,unfocused,invisible:u=0,1,2:p={}{close}:w=1:\
			 s=system,silent,error,info,question,warn,warning",
			if id.is_empty() { "0" } else { id },
			kinds.join(",")
		)
		.into_bytes()
	}

	/// The escape code to send when the user activates `notification`, if it
	/// asked for one (`a=report`); the button number is 1 based, and absent
	/// when the notification as a whole was activated.
	///
	/// Activating also counts as closing the notification: unless it wants a
	/// close report it stops being tracked, so `p=alive` will not list it.
	pub(crate) fn activation_reply(
		&mut self,
		notification: &Notification,
		button: Option<u8>,
	) -> Option<Vec<u8>> {
		if !notification.close_reporting {
			self.forget(&notification.id);
		}
		if !notification.report_requested() {
			return None;
		}
		let button = button.map_or_default(|button| button.to_string());
		Some(format!("99;i={};{button}", notification.id_or_zero()).into_bytes())
	}

	/// The escape code to send when `notification` closes, if it asked for one
	/// (`c=1`). `untracked` is for platforms that cannot report closes at all,
	/// where the reply keeps the protocol's `untracked` marker.
	pub(crate) fn closed(
		&mut self,
		notification: &Notification,
		untracked: bool,
	) -> Option<Vec<u8>> {
		self.forget(&notification.id);
		if !notification.close_reporting {
			return None;
		}
		let tag = if untracked { "untracked" } else { "" };
		Some(format!("99;i={}:p=close;{tag}", notification.id_or_zero()).into_bytes())
	}
}

/// Splits `data` at the first `sep`; the second half is empty when there is
/// none.
fn split_once(data: &[u8], sep: u8) -> (&[u8], &[u8]) {
	match data.iter().position(|&c| c == sep) {
		Some(at) => (&data[..at], &data[at + 1..]),
		None => (data, &[]),
	}
}

#[cfg(test)]
mod tests {
	use stencil_encoding::base64::{Engine as _, STANDARD};

	use super::*;

	/// The single notification of `show`, or a panic.
	fn shown(actions: Vec<NotifyAction>) -> Notification {
		let [NotifyAction::Show(notification)] = actions.as_slice() else {
			panic!("expected one notification, got {actions:?}");
		};
		notification.clone()
	}

	/// The reply payload of the only action, or a panic.
	fn replied(actions: &[NotifyAction]) -> &[u8] {
		let [NotifyAction::Reply(payload)] = actions else {
			panic!("expected one reply, got {actions:?}");
		};
		payload
	}

	#[test]
	fn osc9_is_a_plain_title() {
		let mut n = Notifications::new();
		let notification = shown(n.osc9(b"9;Mission complete"));
		assert_eq!(notification.title, "Mission complete");
		assert_eq!(notification.body, "");
		assert_eq!(notification.id, "");
		assert_eq!(notification.actions, NotifyActions::FOCUS);
		assert_eq!(notification.urgency, Urgency::Normal);
		assert_eq!(notification.occasion, Occasion::Always);
		assert_eq!(notification.timeout_ms, -1);
		assert_eq!(notification.sound, "system");
		// Control codes are stripped (C0 except newline, and C1).
		let notification = shown(n.osc9(b"9;a\x07b\x1b[31mc\n1\r2"));
		assert_eq!(notification.title, "ab[31mc\n12");
		// An empty payload says nothing.
		assert!(n.osc9(b"9;").is_empty());
		assert!(n.osc9(b"1;not ours").is_empty());
	}

	#[test]
	fn osc9_progress_reports() {
		let mut n = Notifications::new();
		assert_eq!(n.osc9(b"9;4;1;50"), vec![NotifyAction::Progress {
			state:   ProgressState::Set,
			percent: 50,
		}]);
		// Out of range percentages are clamped, missing ones mean zero.
		assert_eq!(n.osc9(b"9;4;1;150"), vec![NotifyAction::Progress {
			state:   ProgressState::Set,
			percent: 100,
		}]);
		assert_eq!(n.osc9(b"9;4;1"), vec![NotifyAction::Progress {
			state:   ProgressState::Set,
			percent: 0,
		}]);
		// An empty percentage is malformed, so the whole report is ignored.
		assert!(n.osc9(b"9;4;1;").is_empty());
		// States 2 and 3 reset the percentage.
		assert_eq!(n.osc9(b"9;4;2"), vec![NotifyAction::Progress {
			state:   ProgressState::Error,
			percent: 0,
		}]);
		assert_eq!(n.osc9(b"9;4;3"), vec![NotifyAction::Progress {
			state:   ProgressState::Indeterminate,
			percent: 0,
		}]);
		// A paused report without a percentage keeps the previous one.
		assert_eq!(n.osc9(b"9;4;4;77"), vec![NotifyAction::Progress {
			state:   ProgressState::Paused,
			percent: 77,
		}]);
		assert_eq!(n.osc9(b"9;4;4"), vec![NotifyAction::Progress {
			state:   ProgressState::Paused,
			percent: 77,
		}]);
		assert_eq!(n.osc9(b"9;4;0"), vec![NotifyAction::Progress {
			state:   ProgressState::Unset,
			percent: 0,
		}]);
		// omp clears with an empty percent.
		n.osc9(b"9;4;3");
		assert_eq!(n.osc9(b"9;4;0;"), vec![NotifyAction::Progress {
			state:   ProgressState::Unset,
			percent: 0,
		}]);
		// Unknown states, malformed reports and empty reports are ignored (but
		// `9;4` alone is a notification titled "4").
		assert!(n.osc9(b"9;4;9").is_empty());
		assert!(n.osc9(b"9;4;x").is_empty());
		assert!(n.osc9(b"9;4;1;x").is_empty());
		assert!(n.osc9(b"9;4;").is_empty());
		assert_eq!(shown(n.osc9(b"9;4")).title, "4");
	}

	#[test]
	fn osc777_needs_the_notify_prefix() {
		let mut n = Notifications::new();
		let notification = shown(n.osc777(b"777;notify;Build done;3 errors, 1 warning"));
		assert_eq!(notification.title, "Build done");
		assert_eq!(notification.body, "3 errors, 1 warning");
		// No body at all.
		let notification = shown(n.osc777(b"777;notify;Only a title"));
		assert_eq!(notification.title, "Only a title");
		assert_eq!(notification.body, "");
		assert!(n.osc777(b"777;other;hello").is_empty());
		// An empty title falls back to the body, and both empty shows nothing.
		let notification = shown(n.osc777(b"777;notify;;body only"));
		assert_eq!(notification.title, "body only");
		assert!(n.osc777(b"777;notify;").is_empty());
	}

	#[test]
	fn osc99_chunks_a_title_and_body_across_escape_codes() {
		let mut n = Notifications::new();
		// From the protocol documentation.
		assert!(n.osc99(b"99;i=1:d=0;Hello world").is_empty());
		let notification = shown(n.osc99(b"99;i=1:p=body;This is cool"));
		assert_eq!(notification.id, "1");
		assert_eq!(notification.title, "Hello world");
		assert_eq!(notification.body, "This is cool");
	}

	#[test]
	fn osc99_continues_the_same_payload_kind() {
		let mut n = Notifications::new();
		assert!(n.osc99(b"99;i=1:d=0;a").is_empty());
		assert!(n.osc99(b"99;i=1:d=0;b").is_empty());
		let notification = shown(n.osc99(b"99;i=1;c"));
		assert_eq!(notification.title, "abc");
	}

	#[test]
	fn osc99_base64_payloads_stream_across_chunks() {
		let mut n = Notifications::new();
		// "hello" split inside a quantum.
		assert!(n.osc99(b"99;i=1:d=0:e=1;aGVs").is_empty());
		let notification = shown(n.osc99(b"99;i=1:e=1;bG8="));
		assert_eq!(notification.title, "hello");
		// Invalid base64 drops that chunk only.
		assert!(n.osc99(b"99;i=2:d=0;hel").is_empty());
		let notification = shown(n.osc99(b"99;i=2;lo"));
		assert_eq!(notification.title, "hello");
	}

	#[test]
	fn osc99_metadata_parsing() {
		let mut n = Notifications::new();
		let notification = shown(
			n.osc99(b"99;i=abc-1.2_3+.x:u=2:o=unfocused:w=5000:c=1:a=report,-focus:f=RWRpdG9y:t=dHlwZQ==:t=d2Fybg==:s=ZXJyb3I=:n=ZXJyb3I=:n=ZGlhbG9n;hello"),
		);
		assert_eq!(notification.id, "abc-1.2_3+.x");
		assert_eq!(notification.urgency, Urgency::Critical);
		assert_eq!(notification.occasion, Occasion::Unfocused);
		assert_eq!(notification.timeout_ms, 5000);
		assert!(notification.close_reporting);
		assert_eq!(notification.actions, NotifyActions::REPORT);
		assert_eq!(notification.app_name, "Editor");
		assert_eq!(notification.types, vec!["type".to_owned(), "warn".to_owned()]);
		assert_eq!(notification.sound, "error");
		assert_eq!(notification.icon_names, vec!["error".to_owned(), "dialog".to_owned()]);
		// Invalid values for known keys are ignored, unknown keys too.
		let mut n = Notifications::new();
		let notification = shown(n.osc99(b"99;i=1:u=7:o=sometimes:w=oops:n=!:f=!:z=1;hi"));
		assert_eq!(notification.urgency, Urgency::Normal);
		assert_eq!(notification.occasion, Occasion::Always);
		assert_eq!(notification.timeout_ms, -1);
		assert_eq!(notification.sound, "system");
		assert!(notification.app_name.is_empty());
		assert!(notification.types.is_empty());
		// Base64 values that decode to nothing at all are still accepted as
		// empty strings, as in kitty.
		assert_eq!(notification.icon_names, vec![String::new()]);
		// A `-1` timeout means the platform decides; anything below that is
		// clamped to it.
		let notification = shown(n.osc99(b"99;i=2:w=-99;hi"));
		assert_eq!(notification.timeout_ms, -1);
	}

	#[test]
	fn osc99_actions_are_added_and_removed_in_order() {
		let mut n = Notifications::new();
		// Focus is the default, so `a=report` adds to it.
		let notification = shown(n.osc99(b"99;a=report;both"));
		assert_eq!(notification.actions, NotifyActions::FOCUS | NotifyActions::REPORT);
		// Every leading sign counts.
		let notification = shown(n.osc99(b"99;a=--focus,-report;neither"));
		assert!(!notification.actions.contains(NotifyActions::FOCUS));
		assert!(!notification.actions.contains(NotifyActions::REPORT));
		// An unknown action name is ignored.
		let notification = shown(n.osc99(b"99;a=shout;focus again"));
		assert_eq!(notification.actions, NotifyActions::FOCUS);
	}

	#[test]
	fn osc99_malformed_metadata_is_ignored() {
		let mut n = Notifications::new();
		assert!(n.osc99(b"99;i=1:d=0;hello").is_empty());
		// A part without `=` makes the whole escape code malformed, and like
		// kitty it consumes the notification that was being assembled.
		assert!(n.osc99(b"99;oops;hello").is_empty());
		let notification = shown(n.osc99(b"99;i=1; again"));
		assert_eq!(notification.title, " again");
		// A missing `;` is malformed metadata too, not a title.
		assert!(n.osc99(b"99;i=2:hello").is_empty());
	}

	#[test]
	fn osc99_payload_buffer_carries_over_even_across_ids() {
		let mut n = Notifications::new();
		assert!(n.osc99(b"99;i=1:d=0:u=2;first").is_empty());
		// The metadata is only inherited when the ids match, but the payload
		// buffer of the same payload type is carried over regardless (kitty
		// keys it on the payload type alone).
		let notification = shown(n.osc99(b"99;i=2;second"));
		assert_eq!(notification.id, "2");
		assert_eq!(notification.title, "firstsecond");
		assert_eq!(notification.urgency, Urgency::Normal);
	}

	#[test]
	fn osc99_buttons_are_split_on_the_line_separator() {
		let mut n = Notifications::new();
		// Buttons arrive as their own payload, after the title that starts the
		// notification.
		assert!(n.osc99(b"99;i=1:d=0;Build failed").is_empty());
		let payload = "Retry\u{2028}Abort\u{2028}\u{2028}Details";
		let notification = shown(n.osc99(format!("99;i=1:p=buttons;{payload}").as_bytes()));
		assert_eq!(notification.title, "Build failed");
		assert_eq!(notification.buttons, vec![
			"Retry".to_owned(),
			"Abort".to_owned(),
			"Details".to_owned()
		]);
		// At most 8 buttons, each at most 256 characters.
		assert!(n.osc99(b"99;i=2:d=0;again").is_empty());
		let long = "x".repeat(300);
		let payload: Vec<String> = std::iter::repeat_n(long, 10).collect();
		let notification =
			shown(n.osc99(format!("99;i=2:p=buttons;{}", payload.join("\u{2028}")).as_bytes()));
		assert_eq!(notification.buttons.len(), 8);
		assert_eq!(notification.buttons[0].chars().count(), 256);
		// A buttons-only notification has no title, so nothing is shown.
		assert!(n.osc99(b"99;i=3:p=buttons;Retry").is_empty());
	}

	#[test]
	fn osc99_text_is_limited_to_1024_characters() {
		let mut n = Notifications::new();
		let long = "é".repeat(2000);
		let notification = shown(n.osc99(format!("99;i=1;{long}").as_bytes()));
		assert_eq!(notification.title.chars().count(), TEXT_LIMIT);
	}

	#[test]
	fn osc99_wrapped_base64_counts_only_decoded_metadata() {
		for len in [MAX_METADATA_BYTES, MAX_METADATA_BYTES + 1] {
			let input = "x".repeat(len);
			let mut wrapped = STANDARD.encode(&input);
			wrapped.insert_str(76, "\r\n");
			assert_eq!(decode_str(&wrapped), (len == MAX_METADATA_BYTES).then_some(input));
		}
	}

	#[test]
	fn osc99_single_chunk_limits_keep_the_first_names_and_types() {
		let mut n = Notifications::new();
		let names: Vec<_> = (0..MAX_METADATA_ITEMS + 2).map(|i| i.to_string()).collect();
		let mut data = String::from("99;i=1");
		for name in &names {
			let value = STANDARD.encode(name);
			data.push_str(&format!(":n={value}:t={value}"));
		}
		data.push_str(";title");
		let shown = shown(n.osc99(data.as_bytes()));
		assert_eq!(shown.types, names[..MAX_METADATA_ITEMS]);
		assert_eq!(shown.icon_names, names[..MAX_METADATA_ITEMS]);
	}

	#[test]
	fn osc99_buttons_share_the_limit_across_payloads() {
		let mut n = Notifications::new();
		n.osc99(b"99;i=1:d=0;title");
		n.osc99("99;i=1:d=0:p=buttons;1\u{2028}2".as_bytes());
		n.osc99(b"99;i=1:d=0:p=body;body");
		let rest = (3..=10)
			.map(|i| i.to_string())
			.collect::<Vec<_>>()
			.join("\u{2028}");
		let notification = shown(n.osc99(format!("99;i=1:p=buttons;{rest}").as_bytes()));
		assert_eq!(notification.buttons, ["1", "2", "3", "4", "5", "6", "7", "8"]);
	}

	#[test]
	fn osc99_continuations_reuse_icons_and_bound_metadata() {
		let mut n = Notifications::new();
		n.osc99(b"99;i=1:d=0:p=icon;icon");
		n.osc99(b"99;i=1:d=0:n=Zmlyc3Q=:f=RWRpdG9y:s=ZXJyb3I=;title");
		let icon = |n: &Notifications| {
			n.pending
				.as_ref()
				.unwrap()
				.icon_data
				.as_ref()
				.unwrap()
				.as_ptr()
		};
		let original = icon(&n);
		for _ in 0..=MAX_METADATA_ITEMS {
			n.osc99(b"99;i=1:d=0:n=bmV4dA==:t=dHlwZQ==;");
			assert_eq!(icon(&n), original);
		}
		let long = STANDARD.encode(vec![b'x'; MAX_METADATA_BYTES + 1]);
		let notification = shown(n.osc99(format!("99;i=1:f={long}:s={long};").as_bytes()));
		assert_eq!(notification.icon_data.as_deref(), Some(b"icon".as_slice()));
		assert_eq!(notification.icon_names.len(), MAX_METADATA_ITEMS);
		assert_eq!(notification.icon_names[0], "first");
		assert_eq!(notification.icon_names[1], "next");
		assert_eq!(notification.types.len(), MAX_METADATA_ITEMS);
		assert_eq!(notification.app_name, "Editor");
		assert_eq!(notification.sound, "error");
	}

	#[test]
	fn osc99_icon_data_and_cache() {
		let mut n = Notifications::new();
		let png = b"\x89PNG\r\n\x1a\nrest of the icon".to_vec();
		let mut osc = b"99;i=1:p=icon:e=1:g=icon-key;".to_vec();
		osc.extend_from_slice(STANDARD.encode(&png).as_bytes());
		// An icon-only notification has no title, so nothing is shown, but the
		// data is cached under the `g` key for later notifications.
		assert!(n.osc99(&osc).is_empty());
		let notification = shown(n.osc99(b"99;i=2:g=icon-key;with an icon"));
		assert_eq!(notification.title, "with an icon");
		assert_eq!(notification.icon_data.as_deref(), Some(png.as_slice()));
		// An icon sent without a key is used but not cached.
		let mut osc = b"99;i=3:p=icon:e=1;".to_vec();
		osc.extend_from_slice(STANDARD.encode(&png).as_bytes());
		assert!(n.osc99(&osc).is_empty());
		let notification = shown(n.osc99(b"99;i=4:g=icon-key;still cached"));
		assert_eq!(notification.icon_data.as_deref(), Some(png.as_slice()));
	}

	#[test]
	fn osc99_capability_query_reply() {
		let mut n = Notifications::new();
		let reply = n.osc99(b"99;i=myid:p=?;");
		assert_eq!(
			reply,
			vec![NotifyAction::Reply(
				b"99;i=myid:p=?;a=focus,report:o=always,unfocused,invisible:u=0,1,2:p=title,body,?,close,icon,alive,buttons:c=1:w=1:s=system,silent,error,info,question,warn,warning".to_vec()
			)]
		);
		// An unidentified query is answered with the backwards compatible id.
		assert_eq!(
			n.osc99(b"99;p=?;"),
			vec![NotifyAction::Reply(
				b"99;i=0:p=?;a=focus,report:o=always,unfocused,invisible:u=0,1,2:p=title,body,?,close,icon,alive,buttons:c=1:w=1:s=system,silent,error,info,question,warn,warning".to_vec()
			)]
		);
		// A platform without bodies, buttons or close events reports so.
		let mut n = Notifications::new();
		n.set_support(NotifySupport {
			body:         false,
			buttons:      false,
			close_events: false,
		});
		assert_eq!(
			n.osc99(b"99;p=?;"),
			vec![NotifyAction::Reply(
				b"99;i=0:p=?;a=focus,report:o=always,unfocused,invisible:u=0,1,2:p=title,?,close,icon,alive:w=1:s=system,silent,error,info,question,warn,warning".to_vec()
			)]
		);
	}

	#[test]
	fn osc99_alive_close_and_activation_replies() {
		let mut n = Notifications::new();
		assert_eq!(n.osc99(b"99;i=first;one").len(), 1);
		let notification = shown(n.osc99(b"99;i=second:c=1:a=report,finish;two"));
		assert!(notification.close_reporting);
		// Only the actions asked for are reported.
		assert!(notification.report_requested() && notification.focus_requested());
		assert_eq!(notification.actions, NotifyActions::FOCUS | NotifyActions::REPORT);
		// Both ids are alive, oldest first.
		assert_eq!(replied(&n.osc99(b"99;i=probe:p=alive;")), b"99;i=probe:p=alive;first,second");
		// An unidentified alive query is not answered.
		assert!(n.osc99(b"99;p=alive;").is_empty());
		// Activating reports the (absent) button and keeps the notification
		// alive, because a close report was requested.
		assert_eq!(n.activation_reply(&notification, None), Some(b"99;i=second;".to_vec()));
		assert_eq!(replied(&n.osc99(b"99;i=probe:p=alive;")), b"99;i=probe:p=alive;first,second");
		// Activating a button reports its number (1 based).
		assert_eq!(n.activation_reply(&notification, Some(2)), Some(b"99;i=second;2".to_vec()));
		// Without `a=report` there is nothing to send, and activating untracks.
		let plain = shown(n.osc99(b"99;i=third:p=body;again"));
		assert_eq!(n.activation_reply(&plain, None), None);
		assert_eq!(replied(&n.osc99(b"99;i=probe:p=alive;")), b"99;i=probe:p=alive;first,second");
		// A notification that did not ask for close events sends nothing.
		assert_eq!(n.closed(&plain, false), None);
		// Closing reports the close, which also untracks the id. The marker is
		// for platforms that cannot report closes at all.
		assert_eq!(n.closed(&notification, true), Some(b"99;i=second:p=close;untracked".to_vec()));
		assert_eq!(n.closed(&notification, false), Some(b"99;i=second:p=close;".to_vec()));
		assert_eq!(replied(&n.osc99(b"99;i=probe:p=alive;")), b"99;i=probe:p=alive;first");
		// `p=close` closes a displayed notification, once, and only when it has
		// an id.
		assert_eq!(n.osc99(b"99;i=first:p=close;"), vec![NotifyAction::Close("first".to_owned())]);
		assert!(n.osc99(b"99;i=first:p=close;").is_empty());
		assert!(n.osc99(b"99;p=close;").is_empty());
	}

	#[test]
	fn osc99_updating_a_notification_starts_from_scratch() {
		let mut n = Notifications::new();
		let notification = shown(n.osc99(b"99;i=job:a=report:c=1:u=2;first"));
		assert_eq!(notification.title, "first");
		// A later notification with the same id replaces it, but does not
		// inherit anything: only a notification that is still being assembled
		// is merged into the next chunk.
		let notification = shown(n.osc99(b"99;i=job;second"));
		assert_eq!(notification.title, "second");
		assert_eq!(notification.urgency, Urgency::Normal);
		assert!(!notification.report_requested());
		assert!(!notification.close_reporting);
		// The live list only has the id once.
		assert_eq!(replied(&n.osc99(b"99;i=probe:p=alive;")), b"99;i=probe:p=alive;job");
	}

	#[test]
	fn icon_cache_evicts_and_replaces() {
		let mut cache = IconCache::new();
		cache.insert("a", vec![1; 8]);
		cache.insert("b", vec![2; 8]);
		assert_eq!(cache.get("a"), Some([1u8; 8].as_slice()));
		cache.insert("a", vec![3; 4]);
		assert_eq!(cache.get("a"), Some([3u8; 4].as_slice()));
		assert_eq!(cache.get("missing"), None);
		cache.clear();
		assert_eq!(cache.get("b"), None);
	}

	#[test]
	fn sanitize_id_keeps_the_allowed_characters_only() {
		assert_eq!(sanitize_id("a b/c:d_e-f+g.h!"), "abcd_e-f+g.h");
		assert_eq!(sanitize_id(&"x".repeat(600)).chars().count(), 512);
	}

	#[test]
	fn reset_forgets_everything() {
		let mut n = Notifications::new();
		let _ = n.osc99(b"99;i=1:d=0;half");
		let _ = n.osc99(b"99;i=2:hello");
		n.reset();
		// No notification is alive any more.
		assert_eq!(replied(&n.osc99(b"99;i=probe:p=alive;")), b"99;i=probe:p=alive;");
		// The pending notification is gone: the next chunk starts fresh.
		let notification = shown(n.osc99(b"99;i=1;rest"));
		assert_eq!(notification.title, "rest");
	}
}
