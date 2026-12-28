//! kitty's drag-and-drop protocol (OSC 72), terminal side.
//!
//! The program on the pseudoterminal registers as a drop target (`t=a`) and/or
//! as a drag source (`t=o`). Everything that touches the operating system stays
//! with the embedder: it reports the OS drag events ([`Dnd::drag_enter`],
//! [`Dnd::drag_move`], [`Dnd::drag_leave`], [`Dnd::drop`]), performs the OS
//! drags ([`DndAction::StartDrag`]) and answers the requests the core cannot
//! satisfy by itself — reading dropped data ([`Dnd::drop_data`]), reading paths
//! of a dropped `text/uri-list` entry ([`Dnd::path_data`]) and reporting the
//! outcome of a started drag ([`Dnd::drag_started`]).
//!
//! Every escape code to write to the program is a complete sequence in
//! [`DndAction::Reply`]; the caller writes it to the pty verbatim.

use std::{
	collections::VecDeque,
	fmt::Write as _,
	io::Write as _,
	path::{Path, PathBuf},
};

use stencil_color::{Rgb8, Rgba8};
use stencil_encoding::base64::{Engine as _, STANDARD_NO_PAD, decode_forgiving};
use stencil_image::{Bitmap, Format, Limits};

/// The OSC number that carries the protocol.
const DND_CODE: u32 = 72;
/// Largest payload one escape code may carry, counted after encoding.
const MAX_CHUNK: usize = 4096;
/// Raw bytes whose base64 encoding is exactly [`MAX_CHUNK`] bytes.
const MAX_BASE64_CHUNK: usize = 3072;
/// Cap on the MIME lists a program may send.
const MIME_LIST_CAP: usize = 1024 * 1024;
/// Cap on the data pre-sent for a drag (`kitty` guarantees at least 64 MiB).
const PRESENT_DATA_CAP: usize = 64 * 1024 * 1024;
/// Cap on the decoded images of one drag, in bytes.
const DECODED_IMAGES_CAP: usize = 2 * PRESENT_DATA_CAP;
/// Cap on queued drop data requests before the drop is denied with `EMFILE`.
const MAX_DATA_REQUESTS: usize = 128;
/// Number of drag image slots.
const MAX_IMAGES: usize = 16;

/// A drop operation, from the `o` key.
///
/// [`DropOps::Both`] is only meaningful where the *allowed* operations are
/// reported; the operation a client actually chose is never
/// [`DropOps::Both`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DropOps {
	/// `0`: the drop was not accepted (or no operation).
	#[default]
	None,
	/// `1`: copy the data.
	Copy,
	/// `2`: move the data.
	Move,
	/// `3`: copy or move, at the client's discretion.
	Both,
}

impl DropOps {
	/// The `o` key value.
	#[must_use]
	pub const fn bits(self) -> u32 {
		match self {
			Self::None => 0,
			Self::Copy => 1,
			Self::Move => 2,
			Self::Both => 3,
		}
	}

	/// The value of an `o` key that allows both operations.
	#[must_use]
	pub const fn from_bits(v: u32) -> Self {
		match v {
			1 => Self::Copy,
			2 => Self::Move,
			3 => Self::Both,
			_ => Self::None,
		}
	}

	/// The value of an `o` key that names the operation a client chose:
	/// anything but `1` and `2` means "not accepted".
	#[must_use]
	pub const fn from_chosen(v: u32) -> Self {
		match v {
			1 => Self::Copy,
			2 => Self::Move,
			_ => Self::None,
		}
	}
}

/// A POSIX error name, the payload of an error reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Errno {
	/// `EPERM`: the operation is not permitted.
	Eperm,
	/// `ENOENT`: no such file or directory.
	Enoent,
	/// `EIO`: an input/output error.
	Eio,
	/// `EINVAL`: an invalid argument.
	Einval,
	/// `EMFILE`: too many open files (too many queued requests).
	Emfile,
	/// `ENOMEM`: out of memory.
	Enomem,
	/// `EFBIG`: the data is too large.
	Efbig,
	/// `EISDIR`: the path is a directory.
	Eisdir,
	/// `ENOSPC`: no space left.
	Enospc,
	/// `EUNKNOWN`: any other error.
	Unknown,
}

impl Errno {
	/// The wire name of the error.
	#[must_use]
	pub const fn name(self) -> &'static str {
		match self {
			Self::Eperm => "EPERM",
			Self::Enoent => "ENOENT",
			Self::Eio => "EIO",
			Self::Einval => "EINVAL",
			Self::Emfile => "EMFILE",
			Self::Enomem => "ENOMEM",
			Self::Efbig => "EFBIG",
			Self::Eisdir => "EISDIR",
			Self::Enospc => "ENOSPC",
			Self::Unknown => "EUNKNOWN",
		}
	}
}

/// The MIME types an OS drag offers, and the operations it allows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DropOffer {
	/// The MIME types available for dropping, in the order the OS reports them.
	pub mimes:     Vec<String>,
	/// The operations the OS allows.
	pub ops:       DropOps,
	/// Whether the drag was started by this very window. Terminals must refuse
	/// to hand out file contents in that case, so that a program cannot read
	/// files by starting its own drag.
	pub from_self: bool,
}

/// What the embedder found at a path it was asked to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FsObject {
	/// A regular file, and its contents.
	File(Vec<u8>),
	/// A symbolic link, and its target.
	Symlink(Vec<u8>),
	/// A directory, and the names of its entries (files, directories and links).
	Dir(Vec<Vec<u8>>),
}

/// One image to associate with a drag the terminal starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DragImage {
	/// Straight (non-premultiplied) pixels, `width * height` of them.
	Rgb {
		/// Width in pixels.
		width:  u32,
		/// Height in pixels.
		height: u32,
		/// The pixels, row-major.
		pixels: Vec<Rgba8>,
	},
	/// Text the embedder must render itself, at `base_font_size * width /
	/// height`. The embedder owns the fonts, so the core cannot render this.
	Text {
		/// The UTF-8 text to draw on one line.
		text:    Vec<u8>,
		/// Wanted font size relative to the base size, numerator.
		width:   i32,
		/// Wanted font size relative to the base size, denominator.
		height:  i32,
		/// Background opacity, `o / 1024` (`0` is transparent).
		opacity: u32,
	},
}

/// A drag the embedder must start in the OS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DragRequest {
	/// The MIME types the drag offers, in the order the program gave them.
	pub mimes:    Vec<String>,
	/// The operations the program supports.
	pub ops:      DropOps,
	/// Data the program pre-sent for a MIME type, to be handed to the OS up
	/// front (some platforms cannot ask for data once the drag has started).
	pub pre_sent: Vec<(String, Vec<u8>)>,
	/// The images the program attached; the first one is the default.
	pub images:   Vec<DragImage>,
}

/// The data the terminal has for a MIME type of a drag it started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DragData {
	/// Bytes the embedder should hand to the OS. Call again for more: the data
	/// may arrive in several parts.
	Available(Vec<u8>),
	/// The program has been asked for the data and has not answered yet.
	Pending,
	/// The program has sent everything for this MIME type.
	Done,
	/// Reading the data failed.
	Failed(Errno),
}

/// A status change of an OS drag the terminal started, as reported by the
/// embedder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DragNotify {
	/// A drop target accepted the drag; the MIME type it wants, if known.
	Accepted(Option<String>),
	/// The operation the drop target will perform has changed.
	OpsChanged(DropOps),
	/// The drop target received the data.
	Dropped,
	/// The drag ended.
	Finished {
		/// Whether the user canceled the drag instead of completing it.
		canceled: bool,
	},
}

/// Something the terminal wants done, in reply to a program escape code.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DndAction {
	/// Write these bytes to the program's pty verbatim.
	Reply(Vec<u8>),
	/// Register these MIME types with the OS, so that it delivers drops of
	/// private or unregistered types on platforms that require it.
	RegisterMimes(Vec<String>),
	/// Tell the OS which MIME types and operation the client accepted.
	DropStatusUpdate {
		/// The operation the client will perform, or [`DropOps::None`].
		ops:   DropOps,
		/// The accepted MIME types, most preferred first.
		mimes: Vec<String>,
	},
	/// Tell the OS that the drop is complete, with the operation that was taken.
	FinishDrop(DropOps),
	/// Fetch the data of `mime` from the OS, then call [`Dnd::drop_data`].
	FetchDropData {
		/// The MIME type to read.
		mime: String,
	},
	/// Read `path` if needed, then call [`Dnd::path_data`].
	ReadPath {
		/// The absolute path to read.
		path: PathBuf,
	},
	/// Start an OS drag.
	StartDrag(DragRequest),
	/// Show another of the drag images; out of range means no image.
	ChangeDragImage(usize),
	/// The data of this MIME type became available: call [`Dnd::drag_data`].
	DragDataReady(String),
	/// Cancel the OS drag in progress.
	CancelDrag,
}

/// The states of the drag-source side, in increasing order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum DragState {
	/// Not offering drags, or an offer that was not started.
	#[default]
	None,
	/// Receiving the MIME types, data and images of an offer.
	Building,
	/// The OS drag is running.
	Started,
	/// A drop target took the data.
	Dropped,
}

/// A drop data request from the program: `t=r`.
///
/// Which key carries what depends on the shape of the request: `x` alone is
/// the index of an offered MIME type, `x` and `y` together address an entry of
/// the `text/uri-list`, and `Y` carries a directory handle with `x` the index
/// of the entry within it. A request with all three zero means "the drop is
/// finished", and its `o` key carries the operation that was performed.
#[derive(Clone, Copy, Debug, Default)]
struct Request {
	x:    i32,
	y:    i32,
	y_up: i32,
}

/// What the core is waiting for before it can answer a queued request.
enum Pending {
	/// The OS data of the drop's MIME type.
	DropData { mime: String },
	/// The contents of a path, for a `text/uri-list` entry or a directory entry.
	Path { path: PathBuf },
}

/// A directory the client has been given a handle for, while it reads a
/// dropped directory tree.
struct DirHandle {
	id:      u32,
	path:    PathBuf,
	entries: Vec<Vec<u8>>,
}

/// The drop-target half of the protocol.
#[derive(Default)]
struct DropTarget {
	wanted:             bool,
	client_id:          u32,
	is_remote_client:   bool,
	hovered:            bool,
	dropped:            bool,
	from_self:          bool,
	/// Accumulates the MIME list of a chunked `t=a`.
	registered:         Vec<u8>,
	offered:            Vec<String>,
	accepted:           Vec<String>,
	accepted_ops:       DropOps,
	accept_in_progress: bool,
	accept_buf:         Vec<u8>,
	accept_ops:         DropOps,
	uri_list:           Vec<u8>,
	queue:              VecDeque<Request>,
	dir_handles:        Vec<DirHandle>,
	next_handle:        u32,
	pending:            Option<Pending>,
}

impl DropTarget {
	/// Forgets everything about the drag in progress, keeping the registration.
	fn reset(&mut self) {
		let (wanted, client_id, remote) = (self.wanted, self.client_id, self.is_remote_client);
		*self = Self::default();
		self.wanted = wanted;
		self.client_id = client_id;
		self.is_remote_client = remote;
	}

	/// The `x`/`y`/`Y` keys of the request that is being answered.
	fn request_keys(&self) -> String {
		let Some(req) = self.queue.front() else {
			return String::new();
		};
		let mut s = String::new();
		if req.x != 0 {
			let _ = write!(s, ":x={}", req.x);
		}
		if req.y != 0 {
			let _ = write!(s, ":y={}", req.y);
		}
		if req.y_up != 0 {
			let _ = write!(s, ":Y={}", req.y_up);
		}
		s
	}

	/// The keys of an arbitrary request, for an error caused by the request
	/// itself (which is not queued).
	fn keys_of(req: Request) -> String {
		let mut old = VecDeque::new();
		old.push_back(req);
		Self { queue: old, ..Self::default() }.request_keys()
	}
}

/// One MIME type of a drag the program offers.
#[derive(Default)]
struct DragItem {
	mime:      String,
	/// Accumulated base64 text of pre-sent data.
	pre_sent:  Vec<u8>,
	/// Decoded pre-sent data, and how much of it the embedder already read.
	decoded:   Vec<u8>,
	read_pos:  usize,
	/// Accumulated base64 text of data streamed after the drag started.
	streamed:  Vec<u8>,
	requested: bool,
	complete:  bool,
	error:     Option<Errno>,
}

/// One image of a drag the program offers.
#[derive(Default)]
struct ImageSlot {
	started: bool,
	fmt:     u32,
	width:   u32,
	height:  u32,
	opacity: u32,
	b64:     Vec<u8>,
}

/// The drag-source half of the protocol.
#[derive(Default)]
struct DragSource {
	can_offer:        bool,
	is_remote_client: bool,
	client_id:        u32,
	state:            DragState,
	/// An offer has been handed to the embedder and is waiting for
	/// [`Dnd::drag_started`].
	start_pending:    bool,
	mimes_buf:        Vec<u8>,
	items:            Vec<DragItem>,
	allowed_ops:      DropOps,
	images:           Vec<ImageSlot>,
	pre_sent_total:   usize,
	images_total:     usize,
	img_idx:          usize,
}

impl DragSource {
	/// Forgets the current offer, keeping whether the program offers drags.
	fn free_offer(&mut self) {
		let can_offer = self.can_offer;
		let remote = self.is_remote_client;
		*self = Self::default();
		self.can_offer = can_offer;
		self.is_remote_client = remote;
	}

	/// Splits the accumulated MIME list into items.
	fn build_items(&mut self) {
		self.items = self
			.mimes_buf
			.split(|&b| b == b' ')
			.filter(|s| !s.is_empty())
			.map(|s| DragItem { mime: String::from_utf8_lossy(s).into_owned(), ..DragItem::default() })
			.collect();
	}

	/// The index of a MIME type of the current offer.
	fn item_index(&self, mime: &str) -> Option<usize> {
		self.items.iter().position(|i| i.mime == mime)
	}
}

/// A parsed OSC 72 metadata block.
#[derive(Clone, Copy, Debug, Default)]
struct Header {
	/// The `t` key, `0` when absent or unknown.
	ty:        u8,
	more:      bool,
	client_id: u32,
	operation: u32,
	x:         i32,
	y:         i32,
	px:        i32,
	py:        i32,
}

/// The state of a chunked transfer.
#[derive(Default)]
struct Chunking {
	active: bool,
	header: Header,
}

/// The terminal side of the drag-and-drop protocol.
///
/// Kept crate-internal: the integration wave exposes it to the embedder
/// through `Screen`, next to the terminal it belongs to.
#[derive(Default)]
pub(crate) struct Dnd {
	drop:             DropTarget,
	drag:             DragSource,
	chunk:            Chunking,
	local_machine_id: Option<Vec<u8>>,
}

impl Dnd {
	/// Whether the program currently accepts drops.
	#[must_use]
	pub const fn wants_drops(&self) -> bool {
		self.drop.wanted
	}

	/// Whether the program offers drags (it sent `t=o:x=1` and no `t=o:x=2`).
	#[must_use]
	pub const fn can_offer_drags(&self) -> bool {
		self.drag.can_offer
	}

	/// Sets the local machine id, the hashed form of a stable machine
	/// identifier, without the `1:` version prefix. The embedder computes it
	/// (it needs an HMAC) and the core uses it to tell whether a client that
	/// sent a machine id runs on this machine.
	pub fn set_local_machine_id(&mut self, id: &[u8]) {
		self.local_machine_id = Some(id.to_vec());
	}

	/// Handles one OSC 72 escape code: the bytes that follow `ESC ] 72 ;`,
	/// with the string terminator removed.
	pub fn osc72(&mut self, buf: &[u8]) -> Vec<DndAction> {
		let _span = tracing::trace_span!("osc72", bytes = buf.len()).entered();
		let Some((header, payload)) = parse(buf) else {
			tracing::debug!(kind = "osc72", bytes = buf.len(), "malformed drag and drop request");
			return Vec::new();
		};
		let (header, payload) = if self.chunk.active {
			let mut merged = self.chunk.header;
			merged.more = header.more;
			self.chunk.active = header.more;
			(merged, payload)
		} else {
			if header.more {
				self.chunk.active = true;
				self.chunk.header = header;
			}
			(header, payload)
		};
		self.dispatch(header, payload)
	}

	/// Dispatches one (possibly partial) command.
	fn dispatch(&mut self, h: Header, payload: &[u8]) -> Vec<DndAction> {
		match h.ty {
			b'a' => {
				if h.x == 1 {
					self.register_machine_id(payload);
					Vec::new()
				} else {
					self.register_window(payload, true, h.client_id, h.more)
				}
			},
			b'A' => self.register_window(&[], false, h.client_id, false),
			b'm' => self.set_drop_status(h.operation, payload, h.more),
			b'r' => self.enqueue_request(Request { x: h.x, y: h.y, y_up: h.py }, h.operation),
			b'o' => match h.x {
				1 => self.start_offering(payload, h.client_id),
				2 => {
					self.drag.free_offer();
					self.drag.can_offer = false;
					self.drag.is_remote_client = false;
					Vec::new()
				},
				0 => self.add_mimes(h.operation, h.client_id, payload, h.more),
				_ => Vec::new(),
			},
			b'p' => {
				if h.x >= 0 {
					self.add_pre_sent_data(h.x, payload)
				} else {
					let idx = h.x.unsigned_abs();
					self.add_image(idx, h, payload)
				}
			},
			b'P' => {
				if h.x >= 0 {
					self.change_image(h.x)
				} else {
					self.start_drag()
				}
			},
			b'e' => self.item_data(h.y, Some(h.more), payload),
			b'E' => {
				if h.y == -1 {
					self.cancel_offer()
				} else {
					self.item_data(h.y, None, payload)
				}
			},
			// Remote file data (`t=k`) is only useful to an embedder that
			// materializes it into a temporary directory; see the module docs.
			b'k' => Vec::new(),
			b'q' => vec![DndAction::Reply(emit("t=q", h.client_id, &[], false, false))],
			_ => Vec::new(),
		}
	}

	// ---- drop target: registration ----

	/// `t=a` / `t=A`: start or stop accepting drops.
	fn register_window(
		&mut self,
		payload: &[u8],
		on: bool,
		client_id: u32,
		more: bool,
	) -> Vec<DndAction> {
		self.drop.wanted = on;
		self.drop.client_id = client_id;
		self.drop.is_remote_client = false;
		if !on {
			self.drop = DropTarget::default();
			return Vec::new();
		}
		if !payload.is_empty() && self.drop.registered.len() + payload.len() <= MIME_LIST_CAP {
			self.drop.registered.extend_from_slice(payload);
		}
		if more {
			return Vec::new();
		}
		if self.drop.registered.is_empty() {
			return Vec::new();
		}
		let mimes: Vec<String> = String::from_utf8_lossy(&self.drop.registered)
			.split_whitespace()
			.map(ToString::to_string)
			.collect();
		self.drop.registered.clear();
		vec![DndAction::RegisterMimes(mimes)]
	}

	/// `t=a:x=1`: the client tells us which machine it runs on.
	fn register_machine_id(&mut self, payload: &[u8]) {
		self.drop.is_remote_client = !is_same_machine(payload, self.local_machine_id.as_deref());
	}

	// ---- drop target: OS drag events ----

	/// The OS drag entered the window.
	pub fn drag_enter(
		&mut self,
		cell: (i32, i32),
		pixels: (i32, i32),
		offer: &DropOffer,
	) -> Vec<DndAction> {
		self.move_on_child(cell, pixels, offer, false)
	}

	/// The OS drag moved within the window.
	pub fn drag_move(
		&mut self,
		cell: (i32, i32),
		pixels: (i32, i32),
		offer: &DropOffer,
	) -> Vec<DndAction> {
		self.move_on_child(cell, pixels, offer, false)
	}

	/// The OS drag left the window.
	pub fn drag_leave(&mut self) -> Vec<DndAction> {
		let mut out = Vec::new();
		if self.drop.wanted {
			out.push(DndAction::Reply(emit("t=m:x=-1:y=-1", self.drop.client_id, &[], false, false)));
		}
		self.drop.hovered = false;
		self.drop.dropped = false;
		self.drop.offered.clear();
		out
	}

	/// The user dropped the drag on the window.
	pub fn drop(
		&mut self,
		cell: (i32, i32),
		pixels: (i32, i32),
		offer: &DropOffer,
	) -> Vec<DndAction> {
		self.move_on_child(cell, pixels, offer, true)
	}

	/// Sends a `t=m`/`t=M` event to the program.
	fn move_on_child(
		&mut self,
		cell: (i32, i32),
		pixels: (i32, i32),
		offer: &DropOffer,
		is_drop: bool,
	) -> Vec<DndAction> {
		let mut out = Vec::new();
		if !self.drop.wanted {
			return out;
		}
		if !self.drop.hovered {
			self.drop.reset();
			self.drop.hovered = true;
		}
		self.drop.from_self = offer.from_self;
		if is_drop {
			self.drop.dropped = true;
			self.drop.hovered = false;
		}
		let changed = self.drop.offered != offer.mimes;
		if changed {
			self.drop.offered.clone_from(&offer.mimes);
		}
		let header = format!(
			"t={}:x={}:y={}:X={}:Y={}:o={}",
			if is_drop { 'M' } else { 'm' },
			cell.0,
			cell.1,
			pixels.0,
			pixels.1,
			offer.ops.bits()
		);
		// The MIME list is mandatory for a drop, and otherwise only sent when it
		// changes, as the protocol asks.
		let payload = if is_drop || changed {
			mime_list(&self.drop.offered)
		} else {
			Vec::new()
		};
		out.push(DndAction::Reply(emit(&header, self.drop.client_id, &payload, false, false)));
		out
	}

	// ---- drop target: client replies ----

	/// `t=m:o=…`: the client says whether it accepts the drop, and which MIME
	/// types it wants.
	fn set_drop_status(&mut self, operation: u32, payload: &[u8], more: bool) -> Vec<DndAction> {
		let mut out = Vec::new();
		if !self.drop.accept_in_progress {
			self.drop.accepted.clear();
			self.drop.accept_buf.clear();
			self.drop.accept_in_progress = true;
			self.drop.accepted_ops = DropOps::from_chosen(operation);
			self.drop.accept_ops = DropOps::from_chosen(operation);
		}
		if !payload.is_empty() {
			if self.drop.accept_buf.len() + payload.len() > MIME_LIST_CAP {
				return out;
			}
			self.drop.accept_buf.extend_from_slice(payload);
		}
		if more {
			return out;
		}
		self.drop.accept_in_progress = false;
		self.drop.accepted_ops = self.drop.accept_ops;
		self.drop.accepted = String::from_utf8_lossy(&self.drop.accept_buf)
			.split(' ')
			.filter(|s| !s.is_empty())
			.map(ToString::to_string)
			.collect();
		out.push(DndAction::DropStatusUpdate {
			ops:   self.drop.accepted_ops,
			mimes: self.drop.accepted.clone(),
		});
		out
	}

	/// The MIME types of `offered` the client accepted, most preferred first.
	/// Everything the client did not accept is dropped.
	#[must_use]
	pub fn accepted_mimes_in_order(&self, offered: &[String]) -> Vec<String> {
		if self.drop.accept_in_progress {
			return offered.to_vec();
		}
		if self.drop.accepted_ops == DropOps::None {
			return Vec::new();
		}
		if self.drop.accepted.is_empty() {
			return offered.to_vec();
		}
		let mut out = offered.to_vec();
		out.retain(|m| self.drop.accepted.iter().any(|a| a == m));
		out.sort_by_key(|m| {
			self
				.drop
				.accepted
				.iter()
				.position(|a| a == m)
				.unwrap_or(usize::MAX)
		});
		out
	}

	/// `t=r`: a data request, or the end of the drop.
	fn enqueue_request(&mut self, req: Request, operation: u32) -> Vec<DndAction> {
		let mut out = Vec::new();
		if req.x == 0 && req.y == 0 && req.y_up == 0 {
			let ops = DropOps::from_chosen(operation);
			self.drop.accepted_ops = ops;
			self.drop.queue.clear();
			self.drop.pending = None;
			self.drop.reset();
			out.push(DndAction::FinishDrop(ops));
			return out;
		}
		if self.drop.queue.len() >= MAX_DATA_REQUESTS {
			out.push(DndAction::Reply(error_reply(
				&format!("t=R{}", DropTarget::keys_of(req)),
				self.drop.client_id,
				Errno::Emfile.name(),
				Some("too many drop data requests"),
			)));
			self.drop.queue.clear();
			self.drop.pending = None;
			out.push(DndAction::FinishDrop(self.drop.accepted_ops));
			return out;
		}
		let was_empty = self.drop.queue.is_empty();
		self.drop.queue.push_back(req);
		if was_empty {
			out.extend(self.pump());
		}
		out
	}

	/// Answers queued requests until one needs the embedder.
	fn pump(&mut self) -> Vec<DndAction> {
		let mut out = Vec::new();
		loop {
			let Some(req) = self.drop.queue.front().copied() else {
				return out;
			};
			if req.y_up != 0 {
				if self.dir_request(req, &mut out) {
					continue;
				}
				return out;
			}
			if req.y != 0 {
				if self.uri_request(req, &mut out) {
					continue;
				}
				return out;
			}
			if req.x != 0 {
				if self.mime_request(req, &mut out) {
					continue;
				}
				return out;
			}
			self.drop.queue.pop_front();
		}
	}

	/// A request for an entry of a directory listing. Returns `true` when it was
	/// answered without help.
	fn dir_request(&mut self, req: Request, out: &mut Vec<DndAction>) -> bool {
		let handle = u32::try_from(req.y_up).ok();
		let found = handle.and_then(|id| self.drop.dir_handles.iter().find(|h| h.id == id));
		let Some(h) = found else {
			self.error(req, Errno::Einval, Some("parent directory handle not found"), out);
			self.drop.queue.pop_front();
			return true;
		};
		let path = h.path.clone();
		let entries = h.entries.len();
		if req.x == 0 {
			self.drop.dir_handles.retain(|d| Some(d.id) != handle);
			self.drop.queue.pop_front();
			return true;
		}
		let Ok(entry) = usize::try_from(req.x - 1) else {
			self.error(
				req,
				Errno::Einval,
				Some("entry index out of bounds for parent directory"),
				out,
			);
			self.drop.queue.pop_front();
			return true;
		};
		if entry >= entries {
			self.error(
				req,
				Errno::Einval,
				Some("entry index out of bounds for parent directory"),
				out,
			);
			self.drop.queue.pop_front();
			return true;
		}
		let name = self
			.drop
			.dir_handles
			.iter()
			.find(|d| Some(d.id) == handle)
			.map_or_default(|d| d.entries[entry].clone());
		let path = join_raw(&path, &name);
		out.push(DndAction::ReadPath { path: path.clone() });
		self.drop.pending = Some(Pending::Path { path });
		false
	}

	/// A request for a `text/uri-list` entry. Returns `true` when answered.
	fn uri_request(&mut self, req: Request, out: &mut Vec<DndAction>) -> bool {
		if self.drop.uri_list.is_empty() {
			self.error(req, Errno::Einval, Some("drop data uri list empty"), out);
			self.drop.queue.pop_front();
			return true;
		}
		if self.drop.from_self {
			self.error(req, Errno::Eperm, Some("cannot drop into self window"), out);
			self.drop.queue.pop_front();
			return true;
		}
		let mime_ok = usize::try_from(req.x)
			.ok()
			.and_then(|i| i.checked_sub(1))
			.and_then(|i| self.drop.offered.get(i))
			.is_some_and(|m| stencil_filetype::mime::is(m, stencil_filetype::mime::TEXT_URI_LIST));
		if !mime_ok {
			self.error(req, Errno::Einval, Some("drop data mime index out of bounds"), out);
			self.drop.queue.pop_front();
			return true;
		}
		if req.y < 1 {
			self.error(req, Errno::Einval, Some("drop data file url index out of bounds"), out);
			self.drop.queue.pop_front();
			return true;
		}
		match nth_file_url(&self.drop.uri_list, (req.y - 1) as usize) {
			Err(e) => {
				self.error(req, e, None, out);
				self.drop.queue.pop_front();
				true
			},
			Ok(path) => {
				out.push(DndAction::ReadPath { path: path.clone() });
				self.drop.pending = Some(Pending::Path { path });
				false
			},
		}
	}

	/// A request for the data of one of the offered MIME types. Returns `true`
	/// when answered.
	fn mime_request(&mut self, req: Request, out: &mut Vec<DndAction>) -> bool {
		let idx = usize::try_from(req.x).ok().filter(|i| *i >= 1);
		let Some(mime) = idx.and_then(|i| self.drop.offered.get(i - 1)).cloned() else {
			self.error(req, Errno::Enoent, Some("drop data request index out of bounds"), out);
			self.drop.queue.pop_front();
			return true;
		};
		self.drop.pending = Some(Pending::DropData { mime: mime.clone() });
		out.push(DndAction::FetchDropData { mime });
		false
	}

	/// Adds an error reply for the request being answered and pops it.
	fn error(&self, req: Request, errno: Errno, desc: Option<&str>, out: &mut Vec<DndAction>) {
		out.push(DndAction::Reply(error_reply(
			&format!("t=R{}", DropTarget::keys_of(req)),
			self.drop.client_id,
			errno.name(),
			desc,
		)));
	}

	/// The embedder's answer to [`DndAction::FetchDropData`].
	pub fn drop_data(&mut self, result: Result<Vec<u8>, Errno>) -> Vec<DndAction> {
		let mut out = Vec::new();
		let Some(Pending::DropData { mime }) = self.drop.pending.take() else {
			return out;
		};
		let Some(req) = self.drop.queue.front().copied() else {
			return out;
		};
		match result {
			Err(e) => self.error(req, e, None, &mut out),
			Ok(data) => {
				let mut header = String::from("t=r");
				let uri_list = stencil_filetype::mime::is(&mime, stencil_filetype::mime::TEXT_URI_LIST);
				if uri_list && self.drop.is_remote_client {
					header.push_str(":X=1");
				}
				header.push_str(&DropTarget::keys_of(req));
				if uri_list {
					self.drop.uri_list.extend_from_slice(&data);
				}
				out.push(DndAction::Reply(emit(&header, self.drop.client_id, &data, true, true)));
			},
		}
		self.drop.queue.pop_front();
		out.extend(self.pump());
		out
	}

	/// The embedder's answer to [`DndAction::ReadPath`].
	pub fn path_data(&mut self, result: Result<FsObject, Errno>) -> Vec<DndAction> {
		let mut out = Vec::new();
		let Some(Pending::Path { path }) = self.drop.pending.take() else {
			return out;
		};
		let Some(req) = self.drop.queue.front().copied() else {
			return out;
		};
		match result {
			Err(e) => self.error(req, e, None, &mut out),
			Ok(FsObject::File(data)) => {
				let header = format!("t=r{}", DropTarget::keys_of(req));
				out.push(DndAction::Reply(emit(&header, self.drop.client_id, &data, true, true)));
			},
			Ok(FsObject::Symlink(target)) => {
				let header = format!("t=r{}:X=1", DropTarget::keys_of(req));
				out.push(DndAction::Reply(emit(&header, self.drop.client_id, &target, true, true)));
			},
			Ok(FsObject::Dir(entries)) => {
				self.drop.next_handle = self.drop.next_handle.max(1) + 1;
				if self.drop.next_handle < 2 {
					self.drop.next_handle = 2;
				}
				let id = self.drop.next_handle;
				self
					.drop
					.dir_handles
					.push(DirHandle { id, path, entries: entries.clone() });
				let header = format!("t=r{}:X={id}", DropTarget::keys_of(req));
				let listing = null_separated(&entries);
				out.push(DndAction::Reply(emit(&header, self.drop.client_id, &listing, true, true)));
			},
		}
		self.drop.queue.pop_front();
		out.extend(self.pump());
		out
	}

	// ---- drag source ----

	/// The embedder saw the gesture that starts a drag; the program may now
	/// offer one.
	pub fn drag_gesture(&self, cell: (i32, i32), pixels: (i32, i32)) -> Vec<DndAction> {
		if !self.drag.can_offer {
			return Vec::new();
		}
		let header = format!("t=o:x={}:y={}:X={}:Y={}", cell.0, cell.1, pixels.0, pixels.1);
		vec![DndAction::Reply(emit(&header, self.drag.client_id, &[], false, false))]
	}

	/// `t=o:x=1`: the client offers drags, and tells us which machine it is on.
	fn start_offering(&mut self, machine_id: &[u8], client_id: u32) -> Vec<DndAction> {
		self.drag.can_offer = true;
		if client_id != 0 {
			self.drag.client_id = client_id;
		}
		self.drag.is_remote_client = !is_same_machine(machine_id, self.local_machine_id.as_deref());
		Vec::new()
	}

	/// `t=o:o=…`: the client offers the MIME types of a drag.
	fn add_mimes(
		&mut self,
		operation: u32,
		client_id: u32,
		payload: &[u8],
		more: bool,
	) -> Vec<DndAction> {
		if !self.drag.can_offer {
			return self.abort(Errno::Einval, "cannot add drag source mimes as not offerring drag");
		}
		if operation != 0 && self.drag.allowed_ops == DropOps::None {
			self.drag.allowed_ops = DropOps::from_bits(operation);
		}
		if self.drag.allowed_ops == DropOps::None {
			return self.abort(
				Errno::Einval,
				"cannot add drag source mimes as allowed operations are not set",
			);
		}
		if self.drag.state > DragState::Building {
			return self.abort(
				Errno::Einval,
				"cannot add drag source mimes as drag source is not being built",
			);
		}
		self.drag.state = DragState::Building;
		self.drag.client_id = client_id;
		if self.drag.mimes_buf.len() + payload.len() > MIME_LIST_CAP {
			return self.abort(Errno::Efbig, "drag source mimes size too large");
		}
		self.drag.mimes_buf.extend_from_slice(payload);
		if !more {
			self.drag.build_items();
			self.drag.pre_sent_total = 0;
		}
		Vec::new()
	}

	/// `t=p:x=…`: pre-sent data for one of the offered MIME types.
	fn add_pre_sent_data(&mut self, idx: i32, payload: &[u8]) -> Vec<DndAction> {
		if self.drag.state != DragState::Building {
			return self.abort(
				Errno::Einval,
				"drag source not being currently built, cannot add pre-sent data",
			);
		}
		let Some(item) = usize::try_from(idx)
			.ok()
			.and_then(|i| self.drag.items.get_mut(i))
		else {
			return self.abort(Errno::Einval, "pre-sent data item idx too large");
		};
		if self.drag.pre_sent_total + payload.len() > PRESENT_DATA_CAP {
			return self.abort(Errno::Efbig, "too much pre-sent data");
		}
		self.drag.pre_sent_total += payload.len();
		item.pre_sent.extend_from_slice(payload);
		Vec::new()
	}

	/// `t=p:x=-…`: one image of the drag, or one of its chunks.
	///
	/// The index is the negated `x` key, so the first image the program sends
	/// (`x=-1`) lives at index 1; `t=P:x=0` nevertheless selects index 0, as
	/// kitty does.
	fn add_image(&mut self, idx: u32, h: Header, payload: &[u8]) -> Vec<DndAction> {
		let idx = idx as usize;
		if self.drag.state != DragState::Building {
			return self.abort(
				Errno::Einval,
				"cannot add drag thumbnail as drag source not currently being built",
			);
		}
		if idx + 1 >= MAX_IMAGES {
			return self.abort(Errno::Efbig, "too many drag thumbnails");
		}
		if self.drag.images_total + payload.len() > PRESENT_DATA_CAP {
			return self.abort(Errno::Efbig, "drag thumbnails too large");
		}
		if self.drag.images.len() <= idx {
			self.drag.images.resize_with(idx + 1, ImageSlot::default);
		}
		let fmt = h.y.unsigned_abs();
		let width = h.px.unsigned_abs();
		let height = h.py.unsigned_abs();
		let Some(img) = self.drag.images.get_mut(idx) else {
			return self.abort(Errno::Efbig, "too many drag thumbnails");
		};
		if !img.started {
			if fmt != 0 && fmt != 24 && fmt != 32 && fmt != 100 {
				return self.abort(Errno::Einval, "unknown drag thumbnail format");
			}
			if fmt != 0 && (width < 1 || height < 1) {
				return self.abort(Errno::Einval, "invalid drag thumbnail image dimensions");
			}
			img.started = true;
			img.fmt = fmt;
			img.width = width;
			img.height = height;
			img.opacity = h.operation;
		}
		self.drag.images_total += payload.len();
		img.b64.extend_from_slice(payload);
		Vec::new()
	}

	/// `t=P:x=…`: select an image, or start the drag.
	fn change_image(&mut self, idx: i32) -> Vec<DndAction> {
		let Ok(idx) = usize::try_from(idx) else {
			return Vec::new();
		};
		self.drag.img_idx = idx;
		if self.drag.state == DragState::Started {
			vec![DndAction::ChangeDragImage(idx)]
		} else {
			Vec::new()
		}
	}

	/// Validates the whole offer and hands it to the embedder.
	fn start_drag(&mut self) -> Vec<DndAction> {
		if self.drag.state != DragState::Building || self.drag.start_pending {
			return self.abort(Errno::Einval, "cannot start drag as drag source is not being built");
		}
		let mut images = Vec::new();
		let mut total = 0usize;
		for slot in &self.drag.images {
			if !slot.started {
				continue;
			}
			let Ok(raw) = decode_forgiving(&slot.b64) else {
				return self.abort(Errno::Einval, "could not base64 decode drag thumbnail data");
			};
			let image = match image_data(slot, raw, DECODED_IMAGES_CAP - total) {
				Ok(image) => image,
				Err(Errno::Efbig) => {
					return self.abort(Errno::Efbig, "too large a drag thumbnail");
				},
				Err(e) => return self.abort(e, "invalid drag thumbnail"),
			};
			let len = match &image {
				DragImage::Rgb { pixels, .. } => size_of_val(pixels.as_slice()),
				DragImage::Text { text, .. } => text.len(),
			};
			total += len;
			if total > DECODED_IMAGES_CAP {
				return self.abort(Errno::Efbig, "too large a drag thumbnail");
			}
			images.push(image);
		}
		let mut pre_sent = Vec::new();
		for item in &mut self.drag.items {
			if item.pre_sent.is_empty() {
				continue;
			}
			let Ok(data) = decode_forgiving(&item.pre_sent) else {
				return self.abort(Errno::Einval, "error while decoding base64 pre-sent data");
			};
			item.decoded.clone_from(&data);
			pre_sent.push((item.mime.clone(), data));
		}
		self.drag.start_pending = true;
		vec![DndAction::StartDrag(DragRequest {
			mimes: self.drag.items.iter().map(|i| i.mime.clone()).collect(),
			ops: self.drag.allowed_ops,
			pre_sent,
			images,
		})]
	}

	/// The embedder's answer to [`DndAction::StartDrag`].
	pub fn drag_started(&mut self, result: Result<(), Errno>) -> Vec<DndAction> {
		if !self.drag.start_pending {
			return Vec::new();
		}
		self.drag.start_pending = false;
		match result {
			Ok(()) => {
				self.drag.state = DragState::Started;
				vec![DndAction::Reply(error_reply("t=E", self.drag.client_id, "OK", None))]
			},
			Err(e) => {
				let out =
					vec![DndAction::Reply(error_reply("t=E", self.drag.client_id, e.name(), None))];
				self.drag.free_offer();
				out
			},
		}
	}

	/// `t=e`/`t=E`: data the client sent for one of the MIME types it offers, or
	/// an error for it.
	fn item_data(&mut self, idx: i32, has_more: Option<bool>, payload: &[u8]) -> Vec<DndAction> {
		if self.drag.state < DragState::Started || self.drag.items.is_empty() {
			return self.abort(
				Errno::Einval,
				"cannot process drag source item data as drag has not been started",
			);
		}
		let Some(item) = usize::try_from(idx)
			.ok()
			.and_then(|i| self.drag.items.get_mut(i))
		else {
			return self.abort(
				Errno::Einval,
				"cannot process drag source item data as item index is out of bounds",
			);
		};
		let mime = item.mime.clone();
		match has_more {
			None => {
				item.error = Some(parse_errno_name(payload));
				item.streamed.clear();
				vec![DndAction::DragDataReady(mime)]
			},
			Some(false) if payload.is_empty() => {
				item.complete = true;
				vec![DndAction::DragDataReady(mime)]
			},
			Some(_) => {
				item.streamed.extend_from_slice(payload);
				vec![DndAction::DragDataReady(mime)]
			},
		}
	}

	/// `t=E:y=-1`: the client cancels the whole drag.
	fn cancel_offer(&mut self) -> Vec<DndAction> {
		let active = self.drag.state >= DragState::Started;
		self.drag.free_offer();
		if active {
			vec![DndAction::CancelDrag]
		} else {
			Vec::new()
		}
	}

	/// The embedder asks for the data of a MIME type of the running drag.
	pub fn drag_data(&mut self, mime: &str) -> (Vec<DndAction>, DragData) {
		if self.drag.state < DragState::Started {
			return (Vec::new(), DragData::Failed(Errno::Enoent));
		}
		let Some(idx) = self.drag.item_index(mime) else {
			return (Vec::new(), DragData::Failed(Errno::Enoent));
		};
		let item = &mut self.drag.items[idx];
		if let Some(e) = item.error {
			return (Vec::new(), DragData::Failed(e));
		}
		if item.read_pos < item.decoded.len() {
			let out = item.decoded[item.read_pos..].to_vec();
			item.read_pos = item.decoded.len();
			return (Vec::new(), DragData::Available(out));
		}
		// Only whole base64 groups can be decoded while the transfer is
		// running, so a chunk that ends mid-group stays buffered until the
		// rest of it arrives. The last chunk of a transfer may be short, since
		// the encoder strips its padding.
		let usable = if item.complete {
			item.streamed.len()
		} else {
			item.streamed.len() - item.streamed.len() % 4
		};
		if usable > 0 {
			let text: Vec<u8> = item.streamed.drain(..usable).collect();
			let Ok(data) = decode_forgiving(&text) else {
				return (Vec::new(), DragData::Failed(Errno::Einval));
			};
			return (Vec::new(), DragData::Available(data));
		}
		if item.complete {
			return (Vec::new(), DragData::Done);
		}
		if !item.requested {
			item.requested = true;
			let header = format!("t=e:x=5:y={idx}");
			return (
				vec![DndAction::Reply(emit(&header, self.drag.client_id, &[], false, false))],
				DragData::Pending,
			);
		}
		(Vec::new(), DragData::Pending)
	}

	/// A status change of the OS drag the terminal started.
	pub fn drag_notify(&mut self, ev: DragNotify) -> Vec<DndAction> {
		if self.drag.state < DragState::Started {
			return Vec::new();
		}
		let mut out = Vec::new();
		let mut header = String::new();
		let finished = matches!(ev, DragNotify::Finished { .. });
		match ev {
			DragNotify::Accepted(mime) => {
				header.push_str("t=e:x=1");
				if let Some(idx) = mime.as_deref().and_then(|m| self.drag.item_index(m)) {
					let _ = write!(header, ":y={idx}");
				}
			},
			DragNotify::OpsChanged(ops) => {
				header.push_str("t=e:x=2");
				let bits = match ops {
					DropOps::Move => 2,
					_ => 1,
				};
				let _ = write!(header, ":o={bits}");
			},
			DragNotify::Dropped => {
				self.drag.state = DragState::Dropped;
				header.push_str("t=e:x=3");
			},
			DragNotify::Finished { canceled } => {
				let _ = write!(header, "t=e:x=4:y={}", u8::from(canceled));
			},
		}
		out.push(DndAction::Reply(emit(&header, self.drag.client_id, &[], false, false)));
		if finished {
			self.drag.free_offer();
		}
		out
	}

	/// The drag the terminal started ended.
	pub fn drag_finished(&mut self, canceled: bool) -> Vec<DndAction> {
		self.drag_notify(DragNotify::Finished { canceled })
	}

	/// Sends an error to the program and throws the offer away.
	fn abort(&mut self, errno: Errno, desc: &str) -> Vec<DndAction> {
		let out =
			vec![DndAction::Reply(error_reply("t=E", self.drag.client_id, errno.name(), Some(desc)))];
		self.drag.free_offer();
		out
	}
}

// ---- wire format ----

/// Parses a metadata block and returns it with the payload.
fn parse(buf: &[u8]) -> Option<(Header, &[u8])> {
	#[derive(Clone, Copy, PartialEq)]
	enum St {
		Key,
		Equal,
		Uint,
		Int,
		Flag,
		After,
		Payload,
	}
	let mut h = Header::default();
	let mut pos = 0usize;
	let mut state = if buf.first() == Some(&b';') {
		St::After
	} else {
		St::Key
	};
	let mut value_state = St::Flag;
	let mut key = 0u8;
	while pos < buf.len() {
		match state {
			St::Key => {
				key = buf[pos];
				pos += 1;
				state = St::Equal;
				value_state = match key {
					b't' => St::Flag,
					b'm' | b'i' | b'o' => St::Uint,
					b'x' | b'y' | b'X' | b'Y' => St::Int,
					_ => return None,
				};
			},
			St::Equal => {
				if buf[pos] != b'=' {
					return None;
				}
				pos += 1;
				state = value_state;
			},
			St::Flag => {
				let v = buf[pos];
				pos += 1;
				if key == b't' {
					if !b"AEMPRaekmopqr".contains(&v) {
						return None;
					}
					h.ty = v;
				}
				state = St::After;
			},
			St::Uint => {
				let v = read_uint(buf, &mut pos)?;
				match key {
					b'm' => h.more = v != 0,
					b'i' => h.client_id = v,
					b'o' => h.operation = v,
					_ => {},
				}
				state = St::After;
			},
			St::Int => {
				let neg = buf.get(pos) == Some(&b'-');
				if neg {
					pos += 1;
				}
				let v = read_uint(buf, &mut pos)?;
				let v = v as i32;
				let v = if neg { 0i32.wrapping_sub(v) } else { v };
				match key {
					b'x' => h.x = v,
					b'y' => h.y = v,
					b'X' => h.px = v,
					b'Y' => h.py = v,
					_ => {},
				}
				state = St::After;
			},
			St::After => {
				let c = buf[pos];
				pos += 1;
				state = match c {
					b':' => St::Key,
					b';' => St::Payload,
					_ => return None,
				};
			},
			St::Payload => return Some((h, &buf[pos..])),
		}
	}
	match state {
		St::Equal | St::Int | St::Uint | St::Flag => None,
		_ => Some((h, &[])),
	}
}

/// Reads at most ten decimal digits, as the protocol requires.
fn read_uint(buf: &[u8], pos: &mut usize) -> Option<u32> {
	let start = *pos;
	let end = (*pos + 10).min(buf.len());
	let mut val: u64 = 0;
	let mut i = start;
	while i < end {
		let d = buf[i].wrapping_sub(b'0');
		if d > 9 {
			break;
		}
		val = val * 10 + u64::from(d);
		i += 1;
	}
	if i == start {
		return None;
	}
	*pos = i;
	u32::try_from(val).ok()
}

/// Builds one or more complete escape codes carrying `payload`.
///
/// `terminate` makes the payload a stream: every chunk is marked as continuing
/// and an empty `m=0` chunk closes it, as the protocol specifies. Otherwise the
/// last chunk ends the payload and no empty chunk is sent.
fn emit(header: &str, client_id: u32, payload: &[u8], base64: bool, terminate: bool) -> Vec<u8> {
	let base_header = if client_id == 0 {
		header.to_owned()
	} else {
		format!("{header}:i={client_id}")
	};
	let start = |out: &mut Vec<u8>| {
		let _ = write!(out, "\x1b]{DND_CODE};{base_header}");
	};
	let mut out = Vec::new();
	if payload.is_empty() {
		start(&mut out);
		if terminate {
			out.extend_from_slice(b":m=0");
		}
		out.push(0x1b);
		out.push(b'\\');
		return out;
	}
	let limit = if base64 { MAX_BASE64_CHUNK } else { MAX_CHUNK };
	let chunks = payload.len().div_ceil(limit);
	for (i, chunk) in payload.chunks(limit).enumerate() {
		start(&mut out);
		if i + 1 == chunks && !terminate {
			out.extend_from_slice(b":m=0;");
		} else {
			out.extend_from_slice(b":m=1;");
		}
		if base64 {
			out.extend_from_slice(STANDARD_NO_PAD.encode(chunk).as_bytes());
		} else {
			out.extend_from_slice(chunk);
		}
		out.push(0x1b);
		out.push(b'\\');
	}
	if terminate {
		start(&mut out);
		out.extend_from_slice(b":m=0");
		out.push(0x1b);
		out.push(b'\\');
	}
	out
}

/// An error reply, with the `x`, `y` and `Y` keys already in `header`.
fn error_reply(header: &str, client_id: u32, name: &str, desc: Option<&str>) -> Vec<u8> {
	let payload = match desc {
		Some(d) if !d.is_empty() => format!("{name}:{d}"),
		_ => name.to_owned(),
	};
	emit(header, client_id, payload.as_bytes(), false, false)
}

/// The space-separated MIME list, with the trailing space kitty sends.
fn mime_list(mimes: &[String]) -> Vec<u8> {
	let mut out = Vec::with_capacity(mimes.iter().map(|m| m.len() + 1).sum());
	for m in mimes {
		out.extend_from_slice(m.as_bytes());
		out.push(b' ');
	}
	out
}

/// The `\0`-separated directory listing the protocol uses (no trailing `\0`).
fn null_separated(entries: &[Vec<u8>]) -> Vec<u8> {
	let total: usize = entries.iter().map(|e| e.len() + 1).sum();
	let mut out = Vec::with_capacity(total.saturating_sub(1));
	for (i, e) in entries.iter().enumerate() {
		if i > 0 {
			out.push(0);
		}
		out.extend_from_slice(e);
	}
	out
}

/// Whether a client that sent `machine_id` runs on this machine.
fn is_same_machine(machine_id: &[u8], local: Option<&[u8]>) -> bool {
	if machine_id.is_empty() {
		return true;
	}
	if machine_id.len() < 20 || !machine_id.starts_with(b"1:") {
		return false;
	}
	local.is_some_and(|l| l == &machine_id[2..])
}

/// The `n`th `file://` path of a `text/uri-list`, with its comments and blank
/// lines skipped.
fn nth_file_url(list: &[u8], n: usize) -> Result<PathBuf, Errno> {
	let mut seen = 0usize;
	for line in list.split(|&b| b == b'\n') {
		let line = trim(line);
		if line.is_empty() || line[0] == b'#' {
			continue;
		}
		if seen == n {
			return file_url_to_path(line);
		}
		seen += 1;
	}
	Err(Errno::Enoent)
}

/// The path of one `file://` URL.
fn file_url_to_path(url: &[u8]) -> Result<PathBuf, Errno> {
	let Some(rest) = url.strip_prefix(b"file://") else {
		return Err(Errno::Unknown);
	};
	let Some(slash) = rest.iter().position(|&b| b == b'/') else {
		return Err(Errno::Einval);
	};
	let host = &rest[..slash];
	if !host.is_empty() && !host.eq_ignore_ascii_case(b"localhost") {
		return Err(Errno::Unknown);
	}
	let path = &rest[slash..];
	let end = path
		.iter()
		.position(|&b| b == b'?' || b == b'#')
		.unwrap_or(path.len());
	let bytes = stencil_encoding::percent::decode(&path[..end]);
	Ok(stencil_os::path::from_vec(bytes.into_owned()))
}

/// Strips trailing whitespace from a URI list line.
const fn trim(mut line: &[u8]) -> &[u8] {
	while let Some((&last, rest)) = line.split_last() {
		if last == b' ' || last == b'\t' || last == b'\r' {
			line = rest;
		} else {
			break;
		}
	}
	line
}

/// Appends a raw file name to a directory path (dropped file names are not
/// necessarily valid UTF-8).
fn join_raw(dir: &Path, name: &[u8]) -> PathBuf {
	dir.join(stencil_os::path::from_bytes(name))
}

/// The error of an error payload sent by the program.
fn parse_errno_name(data: &[u8]) -> Errno {
	for (name, e) in [
		(&b"ENOENT"[..], Errno::Enoent),
		(&b"EPERM"[..], Errno::Eperm),
		(&b"EINVAL"[..], Errno::Einval),
		(&b"ENOMEM"[..], Errno::Enomem),
		(&b"EFBIG"[..], Errno::Efbig),
		(&b"EIO"[..], Errno::Eio),
		(&b"EMFILE"[..], Errno::Emfile),
	] {
		if data.starts_with(name) {
			return e;
		}
	}
	Errno::Eio
}

/// Validates the data of one image slot and converts it for the embedder.
///
/// # Errors
/// [`Errno::Efbig`] when a PNG's header states more than `max_bytes` of
/// pixels, before any is allocated; [`Errno::Einval`] when the data is
/// malformed or does not match the slot.
fn image_data(slot: &ImageSlot, raw: Vec<u8>, max_bytes: usize) -> Result<DragImage, Errno> {
	let squared = |w: u32, h: u32, mul: u64| u64::from(w) * u64::from(h) * mul;
	match slot.fmt {
		// Text is rendered by the embedder, which owns the fonts.
		0 => Ok(DragImage::Text {
			text:    raw,
			width:   slot.width.cast_signed(),
			height:  slot.height.cast_signed(),
			opacity: slot.opacity,
		}),
		24 => {
			if squared(slot.width, slot.height, 3) != raw.len() as u64 {
				return Err(Errno::Einval);
			}
			let pixels = raw
				.as_chunks::<3>()
				.0
				.iter()
				.map(|&rgb| Rgb8(rgb).opaque())
				.collect();
			Ok(DragImage::Rgb { width: slot.width, height: slot.height, pixels })
		},
		32 => {
			if squared(slot.width, slot.height, 4) != raw.len() as u64 {
				return Err(Errno::Einval);
			}
			let pixels = Rgba8::vec_from_bytes(raw);
			Ok(DragImage::Rgb { width: slot.width, height: slot.height, pixels })
		},
		100 => {
			let limits = Limits { pixels: (max_bytes / size_of::<Rgba8>()) as u64, ..Limits::NONE };
			let Bitmap { width, height, pixels } = stencil_image::decode(Format::Png, &raw, limits)
				.map_err(|e| match e {
					stencil_image::Error::TooLarge => Errno::Efbig,
					stencil_image::Error::Malformed(_) => Errno::Einval,
				})?;
			Ok(DragImage::Rgb { width, height, pixels })
		},
		_ => Err(Errno::Einval),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An offer of `mimes` allowing copy or move, not from this window.
	fn offer(mimes: &[&str]) -> DropOffer {
		DropOffer {
			mimes:     mimes.iter().map(ToString::to_string).collect(),
			ops:       DropOps::Both,
			from_self: false,
		}
	}

	/// The escape codes of a list of actions.
	fn reply(actions: &[DndAction]) -> Vec<u8> {
		actions
			.iter()
			.filter_map(|a| match a {
				DndAction::Reply(bytes) => Some(bytes.clone()),
				_ => None,
			})
			.collect::<Vec<_>>()
			.concat()
	}

	/// The streamed answer to a data request: `m=1` chunks and an `m=0` close.
	fn stream(header: &str, payload: &[u8]) -> Vec<u8> {
		let mut out = Vec::new();
		for chunk in payload.chunks(MAX_BASE64_CHUNK) {
			out.extend_from_slice(format!("\x1b]72;{header}:m=1;").as_bytes());
			out.extend_from_slice(STANDARD_NO_PAD.encode(chunk).as_bytes());
			out.extend_from_slice(b"\x1b\\");
		}
		out.extend_from_slice(format!("\x1b]72;{header}:m=0\x1b\\").as_bytes());
		out
	}

	/// The number of escape codes in `bytes`: every one has two `ESC` bytes,
	/// one to introduce it and one for the string terminator.
	fn escapes(bytes: &[u8]) -> usize {
		(bytes.split(|&b| b == 0x1b).count() - 1) / 2
	}

	#[test]
	fn query_echoes_the_client_id() {
		let mut d = Dnd::default();
		assert_eq!(d.osc72(b"t=q"), vec![DndAction::Reply(b"\x1b]72;t=q\x1b\\".to_vec())]);
		assert_eq!(d.osc72(b"t=q:i=7"), vec![DndAction::Reply(b"\x1b]72;t=q:i=7\x1b\\".to_vec())]);
	}

	#[test]
	fn opt_in_opt_out_and_chunked_registration() {
		let mut d = Dnd::default();
		assert!(!d.wants_drops());
		assert_eq!(d.osc72(b"t=a;text/plain text/uri-list"), vec![DndAction::RegisterMimes(vec![
			"text/plain".to_owned(),
			"text/uri-list".to_owned()
		])]);
		assert!(d.wants_drops());
		assert_eq!(d.osc72(b"t=A"), Vec::new());
		assert!(!d.wants_drops());
		// The list may be split over as many escape codes as it needs.
		assert_eq!(d.osc72(b"t=a:m=1;text/pl"), Vec::new());
		assert_eq!(d.osc72(b"t=a:m=0;ain text/html"), vec![DndAction::RegisterMimes(vec![
			"text/plain".to_owned(),
			"text/html".to_owned()
		])]);
		// A payload may contain any byte, colons and semicolons included.
		assert_eq!(d.osc72(b"t=a;weird/a:b"), vec![DndAction::RegisterMimes(vec![
			"weird/a:b".to_owned()
		])]);
	}

	#[test]
	fn nothing_is_sent_before_the_program_opts_in() {
		let mut d = Dnd::default();
		let o = offer(&["text/plain"]);
		assert!(d.drag_enter((0, 0), (0, 0), &o).is_empty());
		assert!(d.drop((0, 0), (0, 0), &o).is_empty());
		assert!(d.drag_leave().is_empty());
	}

	#[test]
	fn enter_move_leave_and_drop_reach_the_program() {
		let mut d = Dnd::default();
		d.osc72(b"t=a:i=5;text/plain text/uri-list");
		let o = offer(&["text/plain", "text/uri-list"]);
		assert_eq!(
			reply(&d.drag_enter((3, 4), (120, 60), &o)),
			b"\x1b]72;t=m:x=3:y=4:X=120:Y=60:o=3:i=5:m=0;text/plain text/uri-list \x1b\\"
		);
		// The list is only resent when it changes.
		assert_eq!(
			reply(&d.drag_move((5, 6), (200, 100), &o)),
			b"\x1b]72;t=m:x=5:y=6:X=200:Y=100:o=3:i=5\x1b\\"
		);
		// A drop always carries the full list.
		assert_eq!(
			reply(&d.drop((5, 6), (200, 100), &o)),
			b"\x1b]72;t=M:x=5:y=6:X=200:Y=100:o=3:i=5:m=0;text/plain text/uri-list \x1b\\"
		);
		assert_eq!(reply(&d.drag_leave()), b"\x1b]72;t=m:x=-1:y=-1:i=5\x1b\\");
	}

	#[test]
	fn a_changed_mime_list_is_resent() {
		let mut d = Dnd::default();
		d.osc72(b"t=a");
		d.drag_enter((0, 0), (0, 0), &offer(&["a/b"]));
		let moved = d.drag_move((1, 1), (2, 2), &offer(&["a/b", "c/d"]));
		assert_eq!(reply(&moved), b"\x1b]72;t=m:x=1:y=1:X=2:Y=2:o=3:m=0;a/b c/d \x1b\\");
	}

	#[test]
	fn client_accepts_and_receives_its_data() {
		let mut d = Dnd::default();
		d.osc72(b"t=a:i=5;text/plain text/uri-list");
		let o = offer(&["text/plain", "text/uri-list"]);
		d.drag_enter((3, 4), (120, 60), &o);
		d.drop((3, 4), (120, 60), &o);
		assert_eq!(d.osc72(b"t=m:o=1;text/uri-list text/plain"), vec![DndAction::DropStatusUpdate {
			ops:   DropOps::Copy,
			mimes: vec!["text/uri-list".to_owned(), "text/plain".to_owned()],
		}]);
		// The OS list is filtered and reordered to match the client's wish.
		assert_eq!(
			d.accepted_mimes_in_order(&["text/plain".to_owned(), "text/uri-list".to_owned()]),
			vec!["text/uri-list".to_owned(), "text/plain".to_owned()]
		);
		// The index is into the list the OS offered, not into the accepted one.
		assert_eq!(d.osc72(b"t=r:x=1"), vec![DndAction::FetchDropData {
			mime: "text/plain".to_owned(),
		}]);
		assert_eq!(
			reply(&d.drop_data(Ok(b"hello".to_vec()))),
			b"\x1b]72;t=r:x=1:i=5:m=1;aGVsbG8\x1b\\\x1b]72;t=r:x=1:i=5:m=0\x1b\\"
		);
		// Finishing the drop reports the operation to the OS.
		assert_eq!(d.osc72(b"t=r:o=2"), vec![DndAction::FinishDrop(DropOps::Move)]);
	}

	#[test]
	fn data_longer_than_a_chunk_is_split() {
		let mut d = Dnd::default();
		d.osc72(b"t=a:i=5;text/plain");
		d.drag_enter((0, 0), (0, 0), &offer(&["text/plain"]));
		d.osc72(b"t=r:x=1");
		let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
		let got = reply(&d.drop_data(Ok(data.clone())));
		assert_eq!(STANDARD_NO_PAD.encode(&data[..MAX_BASE64_CHUNK]).len(), MAX_CHUNK);
		assert_eq!(got, stream("t=r:x=1:i=5", &data));
		// Two data chunks plus the closing chunk.
		assert_eq!(escapes(&got), 3);
	}

	#[test]
	fn malformed_metadata_is_ignored() {
		let mut d = Dnd::default();
		for bad in [
			&b"z=1;x"[..],
			b"t=",
			b"t=a:m",
			b"t=a:o=abc",
			b"t=a:o=4294967296",
			b"t=a:x=99999999999",
			b"t=a:m=1:o",
			b"t=a:x=1-2",
			b"t=Z",
			b"a",
		] {
			assert_eq!(d.osc72(bad), Vec::new(), "input: {:?}", String::from_utf8_lossy(bad));
		}
		assert!(!d.wants_drops());
		assert!(!d.can_offer_drags());
		// A valid command after the bad ones still works.
		assert_eq!(d.osc72(b"t=a;text/plain"), vec![DndAction::RegisterMimes(vec![
			"text/plain".to_owned()
		])]);
	}

	#[test]
	fn out_of_range_data_request_is_an_error() {
		let mut d = Dnd::default();
		d.osc72(b"t=a:i=5;text/plain");
		d.drag_enter((0, 0), (0, 0), &offer(&["text/plain"]));
		assert_eq!(
			reply(&d.osc72(b"t=r:x=9")),
			b"\x1b]72;t=R:x=9:i=5:m=0;ENOENT:drop data request index out of bounds\x1b\\"
		);
	}

	#[test]
	fn too_many_requests_end_the_drop_with_emfile() {
		let mut d = Dnd::default();
		d.osc72(b"t=a:i=5;text/plain");
		d.drag_enter((0, 0), (0, 0), &offer(&["text/plain"]));
		assert_eq!(d.osc72(b"t=r:x=1"), vec![DndAction::FetchDropData {
			mime: "text/plain".to_owned(),
		}]);
		// Requests are queued while the first one is still being fetched.
		for _ in 1..MAX_DATA_REQUESTS {
			assert!(d.osc72(b"t=r:x=1").is_empty());
		}
		let last = d.osc72(b"t=r:x=1");
		assert_eq!(reply(&last), b"\x1b]72;t=R:x=1:i=5:m=0;EMFILE:too many drop data requests\x1b\\");
		assert!(last.contains(&DndAction::FinishDrop(DropOps::None)));
	}

	#[test]
	fn uri_list_entries_are_read_through_the_embedder() {
		let mut d = Dnd::default();
		d.osc72(b"t=a:i=5;text/plain text/uri-list");
		let o = offer(&["text/plain", "text/uri-list"]);
		d.drag_enter((0, 0), (0, 0), &o);
		d.drop((0, 0), (0, 0), &o);
		d.osc72(b"t=m:o=1;text/uri-list");
		d.osc72(b"t=r:x=2");
		let list = b"# a comment\nfile:///tmp/a.txt\nfile:///tmp/b%20c/\n";
		assert_eq!(reply(&d.drop_data(Ok(list.to_vec()))), stream("t=r:x=2:i=5", list));
		assert_eq!(d.osc72(b"t=r:x=2:y=1"), vec![DndAction::ReadPath {
			path: PathBuf::from("/tmp/a.txt"),
		}]);
		assert_eq!(
			reply(&d.path_data(Ok(FsObject::File(b"hi".to_vec())))),
			stream("t=r:x=2:y=1:i=5", b"hi")
		);
		assert_eq!(d.osc72(b"t=r:x=2:y=2"), vec![DndAction::ReadPath {
			path: PathBuf::from("/tmp/b c/"),
		}]);
		// A directory comes back as a handle plus its entries.
		assert_eq!(
			reply(&d.path_data(Ok(FsObject::Dir(vec![b"f".to_vec(), b"g".to_vec()])))),
			stream("t=r:x=2:y=2:X=2:i=5", b"f\0g")
		);
		assert_eq!(d.osc72(b"t=r:Y=2:x=1"), vec![DndAction::ReadPath {
			path: PathBuf::from("/tmp/b c/f"),
		}]);
		assert!(reply(&d.path_data(Ok(FsObject::File(b"x".to_vec())))).len() > 4);
		// Closing the handle invalidates it.
		assert_eq!(d.osc72(b"t=r:Y=2:x=0"), Vec::new());
		assert_eq!(
			reply(&d.osc72(b"t=r:Y=2:x=1")),
			b"\x1b]72;t=R:x=1:Y=2:i=5:m=0;EINVAL:parent directory handle not found\x1b\\"
		);
	}

	#[test]
	fn symlinks_and_unreadable_entries() {
		let mut d = Dnd::default();
		d.osc72(b"t=a;text/uri-list");
		d.drag_enter((0, 0), (0, 0), &offer(&["text/uri-list"]));
		d.osc72(b"t=r:x=1");
		d.drop_data(Ok(b"file:///tmp/l\nfile:///tmp/x\n".to_vec()));
		d.osc72(b"t=r:x=1:y=1");
		assert_eq!(
			reply(&d.path_data(Ok(FsObject::Symlink(b"../a".to_vec())))),
			stream("t=r:x=1:y=1:X=1", b"../a")
		);
		d.osc72(b"t=r:x=1:y=2");
		assert_eq!(reply(&d.path_data(Err(Errno::Eperm))), b"\x1b]72;t=R:x=1:y=2:m=0;EPERM\x1b\\");
	}

	#[test]
	fn dropping_from_the_same_window_refuses_file_access() {
		let mut d = Dnd::default();
		d.osc72(b"t=a;text/uri-list");
		let o = DropOffer {
			mimes:     vec!["text/uri-list".to_owned()],
			ops:       DropOps::Copy,
			from_self: true,
		};
		d.drag_enter((0, 0), (0, 0), &o);
		d.osc72(b"t=r:x=1");
		d.drop_data(Ok(b"file:///etc/passwd\n".to_vec()));
		assert_eq!(
			reply(&d.osc72(b"t=r:x=1:y=1")),
			b"\x1b]72;t=R:x=1:y=1:m=0;EPERM:cannot drop into self window\x1b\\"
		);
	}

	#[test]
	fn the_machine_id_decides_whether_the_client_is_remote() {
		let local = b"0123456789abcdef0123456789abcdef";
		let fetch = |machine: &[u8]| {
			let mut d = Dnd::default();
			d.set_local_machine_id(local);
			d.osc72(b"t=a;text/uri-list");
			let mut id = b"t=a:x=1;".to_vec();
			id.extend_from_slice(machine);
			d.osc72(&id);
			d.drag_enter((0, 0), (0, 0), &offer(&["text/uri-list"]));
			d.osc72(b"t=r:x=1");
			reply(&d.drop_data(Ok(b"file:///x\n".to_vec())))
		};
		// The same machine: no marker.
		assert!(fetch(b"1:0123456789abcdef0123456789abcdef").starts_with(b"\x1b]72;t=r:x=1:m=1;"));
		// A different machine (and an unknown version) marks the list remote.
		assert!(
			fetch(b"1:ffffffffffffffffffffffffffffffff").starts_with(b"\x1b]72;t=r:X=1:x=1:m=1;")
		);
		assert!(fetch(b"2:0123456789abcdef0123456789abcdef").starts_with(b"\x1b]72;t=r:X=1"));
	}

	#[test]
	fn drag_source_offer_start_and_outcome() {
		let mut d = Dnd::default();
		assert!(d.osc72(b"t=o:x=1").is_empty());
		assert!(d.can_offer_drags());
		assert!(d.osc72(b"t=o:o=1;text/plain ").is_empty());
		assert_eq!(reply(&d.drag_gesture((1, 2), (10, 20))), b"\x1b]72;t=o:x=1:y=2:X=10:Y=20\x1b\\");
		// Pre-sent data, chunked.
		assert!(d.osc72(b"t=p:x=0:m=1;aGVs").is_empty());
		assert!(d.osc72(b"t=p:m=0;bG8").is_empty());
		assert_eq!(d.osc72(b"t=P:x=-1"), vec![DndAction::StartDrag(DragRequest {
			mimes:    vec!["text/plain".to_owned()],
			ops:      DropOps::Copy,
			pre_sent: vec![("text/plain".to_owned(), b"hello".to_vec())],
			images:   Vec::new(),
		})]);
		assert_eq!(reply(&d.drag_started(Ok(()))), b"\x1b]72;t=E:m=0;OK\x1b\\");
		assert_eq!(
			reply(&d.drag_notify(DragNotify::Accepted(Some("text/plain".to_owned())))),
			b"\x1b]72;t=e:x=1:y=0\x1b\\"
		);
		assert_eq!(
			reply(&d.drag_notify(DragNotify::OpsChanged(DropOps::Move))),
			b"\x1b]72;t=e:x=2:o=2\x1b\\"
		);
		assert_eq!(reply(&d.drag_notify(DragNotify::Dropped)), b"\x1b]72;t=e:x=3\x1b\\");
		assert_eq!(reply(&d.drag_finished(false)), b"\x1b]72;t=e:x=4:y=0\x1b\\");
		// The offer is gone once the drag finished.
		assert!(d.drag_finished(true).is_empty());
		assert!(d.can_offer_drags());
	}

	#[test]
	fn drag_source_chunked_mime_list_and_stopping() {
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		assert!(d.osc72(b"t=o:o=3:m=1;a/b c/").is_empty());
		assert!(d.osc72(b"t=o:m=0;d").is_empty());
		let req = d.osc72(b"t=P:x=-1");
		let [DndAction::StartDrag(r)] = req.as_slice() else {
			panic!("expected a drag start, got {req:?}");
		};
		assert_eq!(r.mimes, vec!["a/b", "c/d"]);
		assert_eq!(r.ops, DropOps::Both);
		d.drag_started(Ok(()));
		// Changing the image is relayed to the OS.
		assert_eq!(d.osc72(b"t=P:x=3"), vec![DndAction::ChangeDragImage(3)]);
		assert_eq!(d.osc72(b"t=o:x=2"), Vec::new());
		assert!(!d.can_offer_drags());
	}

	#[test]
	fn drag_source_streams_data_from_the_program() {
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;text/plain");
		d.osc72(b"t=P:x=-1");
		d.drag_started(Ok(()));
		// The OS asks for data the program did not pre-send.
		let (acts, data) = d.drag_data("text/plain");
		assert_eq!(reply(&acts), b"\x1b]72;t=e:x=5:y=0\x1b\\");
		assert_eq!(data, DragData::Pending);
		let (acts, data) = d.drag_data("text/plain");
		assert!(acts.is_empty());
		assert_eq!(data, DragData::Pending);
		// The program answers in chunks.
		assert_eq!(d.osc72(b"t=e:y=0:m=1;aGk"), vec![DndAction::DragDataReady(
			"text/plain".to_owned()
		)]);
		assert_eq!(d.osc72(b"t=e:y=0:m=0"), vec![DndAction::DragDataReady("text/plain".to_owned())]);
		assert_eq!(d.drag_data("text/plain"), (Vec::new(), DragData::Available(b"hi".to_vec())));
		assert_eq!(d.drag_data("text/plain"), (Vec::new(), DragData::Done));
		assert_eq!(d.drag_data("other/type"), (Vec::new(), DragData::Failed(Errno::Enoent)));
	}

	#[test]
	fn drag_source_item_errors_and_cancel() {
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;a/b");
		d.osc72(b"t=P:x=-1");
		d.drag_started(Ok(()));
		assert_eq!(d.osc72(b"t=E:y=0;ENOENT:gone"), vec![DndAction::DragDataReady("a/b".to_owned())]);
		assert_eq!(d.drag_data("a/b"), (Vec::new(), DragData::Failed(Errno::Enoent)));
		assert_eq!(d.osc72(b"t=E:y=-1"), vec![DndAction::CancelDrag]);
	}

	#[test]
	fn drag_source_errors_are_reported() {
		// Pre-sent data for an index that does not exist.
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;a/b");
		assert_eq!(
			reply(&d.osc72(b"t=p:x=4;AAAA")),
			b"\x1b]72;t=E:m=0;EINVAL:pre-sent data item idx too large\x1b\\"
		);
		// MIME types before the program offers drags.
		let mut d = Dnd::default();
		assert_eq!(
			reply(&d.osc72(b"t=o:o=1;a/b")),
			b"\x1b]72;t=E:m=0;EINVAL:cannot add drag source mimes as not offerring drag\x1b\\"
		);
		// Images of a mismatched size.
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;a/b");
		let msg = format!("t=p:x=-1:y=32:X=3:Y=3;{}", STANDARD_NO_PAD.encode([0u8; 4]));
		assert!(d.osc72(msg.as_bytes()).is_empty());
		assert_eq!(
			reply(&d.osc72(b"t=P:x=-1")),
			b"\x1b]72;t=E:m=0;EINVAL:invalid drag thumbnail\x1b\\"
		);
		// An OS that refuses to start the drag.
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;a/b");
		assert!(matches!(d.osc72(b"t=P:x=-1").as_slice(), [DndAction::StartDrag(_)]));
		assert_eq!(reply(&d.drag_started(Err(Errno::Eperm))), b"\x1b]72;t=E:m=0;EPERM\x1b\\");
	}

	#[test]
	fn drag_source_image_formats() {
		let bytes: Vec<u8> = (0..16).collect();
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;image/x");
		let msg = format!("t=p:x=-1:y=32:X=2:Y=2;{}", STANDARD_NO_PAD.encode(&bytes));
		assert!(d.osc72(msg.as_bytes()).is_empty());
		assert_eq!(d.osc72(b"t=P:x=-1"), vec![DndAction::StartDrag(DragRequest {
			mimes:    vec!["image/x".to_owned()],
			ops:      DropOps::Copy,
			pre_sent: Vec::new(),
			images:   vec![DragImage::Rgb {
				width:  2,
				height: 2,
				pixels: Rgba8::vec_from_bytes(bytes),
			}],
		})]);
		// Text is handed over for the embedder to render.
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;image/x");
		let msg = format!("t=p:x=-1:y=0:X=1:Y=2:o=512;{}", STANDARD_NO_PAD.encode(b"hi"));
		assert!(d.osc72(msg.as_bytes()).is_empty());
		assert_eq!(d.osc72(b"t=P:x=-1"), vec![DndAction::StartDrag(DragRequest {
			mimes:    vec!["image/x".to_owned()],
			ops:      DropOps::Copy,
			pre_sent: Vec::new(),
			images:   vec![DragImage::Text {
				text:    b"hi".to_vec(),
				width:   1,
				height:  2,
				opacity: 512,
			}],
		})]);
	}

	/// The error starting a drag with `images` (`y` format key, data) is
	/// answered with.
	fn thumbnail_error(images: &[(u32, &[u8])]) -> String {
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;text/plain");
		for (i, (fmt, data)) in images.iter().enumerate() {
			let msg = format!("t=p:x=-{}:y={fmt}:X=1:Y=1;{}", i + 1, STANDARD_NO_PAD.encode(data));
			assert!(d.osc72(msg.as_bytes()).is_empty());
		}
		String::from_utf8(reply(&d.osc72(b"t=P:x=-1"))).unwrap()
	}

	#[test]
	fn oversized_png_thumbnails_are_refused_from_their_header() {
		// An RGBA PNG that states a size and holds no pixels.
		let header_only = |width, height| {
			let mut file = Vec::new();
			let mut encoder = png::Encoder::new(&mut file, width, height);
			encoder.set_color(png::ColorType::Rgba);
			let mut writer = encoder.write_header().unwrap();
			writer.write_chunk(png::chunk::IDAT, &[]).unwrap();
			drop(writer);
			file
		};
		let too_large = "\x1b]72;t=E:m=0;EFBIG:too large a drag thumbnail\x1b\\";
		let invalid = "\x1b]72;t=E:m=0;EINVAL:invalid drag thumbnail\x1b\\";

		// 900 TB of pixels.
		assert_eq!(thumbnail_error(&[(100, &header_only(15_000_000, 15_000_000))]), too_large);
		// Exactly the cap passes the size check and fails on its missing pixels.
		let at_cap = header_only(8192, 4096);
		assert_eq!(thumbnail_error(&[(100, &at_cap)]), invalid);
		assert_eq!(thumbnail_error(&[(100, &header_only(8192, 4097))]), too_large);
		// Images before it count against the same cap.
		assert_eq!(thumbnail_error(&[(0, b"x"), (100, &at_cap)]), too_large);
	}

	#[test]
	fn uri_entry_out_of_bounds_is_enoent() {
		let mut d = Dnd::default();
		d.osc72(b"t=a;text/uri-list");
		d.drag_enter((0, 0), (0, 0), &offer(&["text/uri-list"]));
		d.osc72(b"t=r:x=1");
		d.drop_data(Ok(b"file:///a\n".to_vec()));
		assert_eq!(reply(&d.osc72(b"t=r:x=1:y=5")), b"\x1b]72;t=R:x=1:y=5:m=0;ENOENT\x1b\\");
		// A MIME type that is not the uri list cannot be asked for entries.
		assert_eq!(
			reply(&d.osc72(b"t=r:y=1")),
			b"\x1b]72;t=R:y=1:m=0;EINVAL:drop data mime index out of bounds\x1b\\"
		);
	}

	#[test]
	fn finishing_a_drop_forgets_the_offer() {
		let mut d = Dnd::default();
		d.osc72(b"t=a:i=5;text/plain");
		d.drag_enter((0, 0), (0, 0), &offer(&["text/plain"]));
		assert_eq!(d.osc72(b"t=r:o=1"), vec![DndAction::FinishDrop(DropOps::Copy)]);
		// Still registered, but the drag's data is gone.
		assert!(d.wants_drops());
		assert_eq!(
			reply(&d.osc72(b"t=r:x=1")),
			b"\x1b]72;t=R:x=1:i=5:m=0;ENOENT:drop data request index out of bounds\x1b\\"
		);
		// Opting out clears the registration entirely.
		assert_eq!(d.osc72(b"t=A"), Vec::new());
		assert!(!d.wants_drops());
	}

	#[test]
	fn drag_source_unknown_image_format() {
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;a/b");
		assert_eq!(
			reply(&d.osc72(b"t=p:x=-1:y=7:X=1:Y=1;AAAA")),
			b"\x1b]72;t=E:m=0;EINVAL:unknown drag thumbnail format\x1b\\"
		);
		// An item index that is not one of the offered MIME types.
		let mut d = Dnd::default();
		d.osc72(b"t=o:x=1");
		d.osc72(b"t=o:o=1;a/b");
		assert_eq!(d.osc72(b"t=P:x=-1"), vec![DndAction::StartDrag(DragRequest {
			mimes:    vec!["a/b".to_owned()],
			ops:      DropOps::Copy,
			pre_sent: Vec::new(),
			images:   Vec::new(),
		})]);
		assert_eq!(reply(&d.drag_started(Ok(()))), b"\x1b]72;t=E:m=0;OK\x1b\\");
		assert_eq!(
			reply(&d.osc72(b"t=e:y=9;AAAA")),
			b"\x1b]72;t=E:m=0;EINVAL:cannot process drag source item data as item index is out of bounds\x1b\\"
		);
	}

	#[test]
	fn urls_are_parsed_the_way_the_protocol_requires() {
		assert_eq!(nth_file_url(b"file:///a", 0).unwrap(), PathBuf::from("/a"));
		assert_eq!(nth_file_url(b"file://localhost/a", 0).unwrap(), PathBuf::from("/a"));
		assert_eq!(nth_file_url(b"file:///a%20b?x=1", 0).unwrap(), PathBuf::from("/a b"));
		assert_eq!(nth_file_url(b"# c\n\nfile:///b\n", 0).unwrap(), PathBuf::from("/b"));
		assert_eq!(nth_file_url(b"file:///a\nfile:///b\r\n", 1).unwrap(), PathBuf::from("/b"));
		assert_eq!(nth_file_url(b"file:///a", 1), Err(Errno::Enoent));
		assert_eq!(nth_file_url(b"http://x/", 0), Err(Errno::Unknown));
		assert_eq!(nth_file_url(b"file://other/a", 0), Err(Errno::Unknown));
		assert_eq!(nth_file_url(b"file:///", 0).unwrap(), PathBuf::from("/"));
	}
}
