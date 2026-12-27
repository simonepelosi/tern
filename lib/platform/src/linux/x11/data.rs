//! The clipboard (the `CLIPBOARD` selection), the primary selection
//! (`PRIMARY`, what a middle click pastes) and drag and drop (XDND 5) on
//! X11.
//!
//! A hidden input-only window owns this process's selections, receives the
//! drags' selections it converts and is the source window of its drags.
//! The clipboard and primary selection other clients own are converted on
//! a connection of their own ([`Requestor`]), on whichever thread reads
//! them (a paste reads on a worker), each step bounded by [`READ_TIMEOUT`]
//! (large ones arrive in `INCR` chunks); this process's own selections and
//! drag are answered from memory, since asking itself would wait on
//! itself. Large flavors go out in `INCR` chunks paced by the requestor's
//! property deletions, so a slow reader never stalls the loop.
//!
//! Drags out grab the master pointer (an `XInput` 2 grab, which takes over
//! the press's implicit one; Escape cancels), show their image in an
//! override-redirect window and speak XDND to the aware window
//! under the pointer — this process's own windows included, which take the
//! drop through the same path as other clients' drags.

use std::{
	cell::{Cell, OnceCell, RefCell},
	ops::Range,
	os::fd::{AsFd as _, AsRawFd as _},
	rc::Rc,
	sync::{Arc, LazyLock, OnceLock},
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use stencil_color::Rgba8;
use stencil_input::Held;
use x11rb::{
	CURRENT_TIME, NONE,
	connection::{Connection as _, RequestConnection as _},
	errors::ReplyError,
	protocol::{
		Event,
		shape::{self, ConnectionExt as _},
		xinput::{ConnectionExt as _, GrabOwner, XIEventMask},
		xproto::{
			Atom, AtomEnum, CLIENT_MESSAGE_EVENT, ChangeWindowAttributesAux, ClientMessageEvent,
			ClipOrdering, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux,
			EventMask, GrabMode, GrabStatus, ImageFormat, ImageOrder, PropMode, Property,
			SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Timestamp, Window,
			WindowClass,
		},
	},
	wrapper::ConnectionExt as _,
	xcb_ffi::XCBConnection,
};

use super::Conn;
use crate::{
	ClipboardData, DVec2, DragData, DragKinds, DragOps, DropOp, Event as AppEvent, Image, Keymap,
	linux::{
		fail,
		payload::{self, Fetch, Memo, Payload, Selection},
		shared::Shared,
		window::Win,
	},
};

/// Longest wait for another client's part of a transfer: a converted
/// selection, an `INCR` chunk, a drop target's answer.
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// The XDND version spoken.
const XDND_VERSION: u32 = 5;
/// Largest property written at once; larger flavors go out in `INCR`
/// chunks of this size.
const CHUNK: usize = 256 * 1024;
/// An `INCR` transfer whose requestor took nothing for this long is
/// forgotten.
const TRANSFER_IDLE: Duration = Duration::from_secs(30);
/// The X key code of Escape (evdev's `KEY_ESC` + 8), which cancels drags.
const ESCAPE: u32 = 9;
/// X buttons whose release drops a drag (left, middle, right, back,
/// forward).
const DROP_BUTTONS: [u32; 5] = [1, 2, 3, 8, 9];
/// Deepest window nesting searched for a drop target.
const MAX_DEPTH: usize = 16;
/// Targets of the selection protocol itself rather than of data (ICCCM),
/// left out of the clipboard's types.
const PROTOCOL_TARGETS: [&str; 4] = ["TARGETS", "TIMESTAMP", "MULTIPLE", "SAVE_TARGETS"];

x11rb::atom_manager! {
	/// The atoms of selections and XDND, interned on first use.
	Atoms: AtomsCookie {
		CLIPBOARD,
		PRIMARY,
		TARGETS,
		TIMESTAMP,
		MULTIPLE,
		INCR,
		ATOM_PAIR,
		UTF8_STRING,
		XdndAware,
		XdndProxy,
		XdndEnter,
		XdndPosition,
		XdndStatus,
		XdndLeave,
		XdndDrop,
		XdndFinished,
		XdndSelection,
		XdndTypeList,
		XdndActionList,
		XdndActionCopy,
		XdndActionMove,
		XdndActionLink,
		XdndActionAsk,
		STENCIL_SELECTION,
	}
}

/// What this process serves on a selection.
struct Owned {
	/// The flavors (shared with the reads of it, [`Selection::Served`]).
	payload: Arc<Payload>,
	/// When it took the selection.
	time:    Timestamp,
}

/// A large flavor going to a requestor's property in `INCR` chunks.
struct Transfer {
	/// The requesting client's window.
	requestor: Window,
	/// Its property the chunks go to.
	property:  Atom,
	/// The flavor's type.
	kind:      Atom,
	/// The whole flavor.
	bytes:     Arc<[u8]>,
	/// Bytes already written.
	offset:    usize,
	/// When the requestor last took a chunk.
	touched:   Instant,
}

/// A drag from any client over one of the windows.
struct Incoming {
	/// The source's window.
	source:   Window,
	/// The window it is over.
	window:   u64,
	/// That window's X window.
	xwindow:  Window,
	/// The XDND version both sides speak.
	version:  u32,
	/// Media types offered.
	types:    Vec<String>,
	/// What it carries, read at its first position (`None` before: no
	/// [`AppEvent::DragEnter`] went out yet).
	data:     Option<DragData>,
	/// Pointer position in the window.
	pos:      DVec2,
	/// The window's last answer.
	answer:   Option<DropOp>,
	/// Operations the source allows.
	allowed:  DragOps,
	/// The latest position got its `XdndStatus`.
	answered: bool,
}

/// A drag the app asked for, started after the event that asked.
struct Pending {
	/// The window it starts from.
	window:  u64,
	/// What it carries.
	payload: Payload,
	/// Its image and the point held.
	image:   Option<(Image, DVec2)>,
	/// What targets may do.
	allowed: DragOps,
}

/// The XDND-aware window under a drag this process runs.
struct Target {
	/// The aware window.
	window:   Window,
	/// Where its messages go (its proxy, else itself).
	dest:     Window,
	/// The XDND version both sides speak.
	version:  u32,
	/// A position awaits its `XdndStatus`.
	waiting:  bool,
	/// The latest position (root pixels) and time, sent once the target
	/// answered the one before.
	queued:   Option<([i16; 2], Timestamp)>,
	/// The target accepts a drop.
	accepted: bool,
	/// The operation a drop would do.
	action:   Option<DropOp>,
}

impl Target {
	/// Tells the target where the pointer is, or queues it until the target
	/// answered the last position.
	fn position(
		&mut self,
		x: &Conn,
		atoms: &Atoms,
		source: Window,
		root: [i16; 2],
		time: Timestamp,
		action: Atom,
	) {
		if self.waiting {
			self.queued = Some((root, time));
			return;
		}
		send(x, self.dest, self.window, atoms.XdndPosition, [source, 0, pack(root), time, action]);
		self.waiting = true;
	}
}

/// A drag this process runs.
struct Flight {
	/// The window it started from.
	window:    u64,
	/// Buttons held when it started (their release goes to the drag).
	buttons:   u8,
	/// What targets may do.
	allowed:   DragOps,
	/// The operation asked of targets (modifiers pick among the allowed).
	requested: Option<DropOp>,
	/// The media types offered.
	types:     Vec<Atom>,
	/// The image's window and its offset from the pointer (pixels).
	icon:      Option<(Window, [i32; 2])>,
	/// The aware window under the pointer.
	target:    Option<Target>,
	/// The target finished the drop.
	finished:  bool,
	/// The operation it finished with.
	outcome:   Option<DropOp>,
}

/// An XDND action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
	/// `XdndActionCopy`.
	Copy,
	/// `XdndActionMove`.
	Move,
	/// `XdndActionLink`.
	Link,
	/// `XdndActionAsk`: the target lets the user choose.
	Ask,
	/// Another one (`XdndActionPrivate`, none).
	Other,
}

/// The clipboard's and drags' state.
#[derive(Default)]
pub struct Data {
	/// Interned atoms.
	atoms:     OnceCell<Atoms>,
	/// The hidden window owning selections (`NONE` before first use).
	helper:    Cell<Window>,
	/// This process's clipboard.
	own:       RefCell<Option<Owned>>,
	/// This process's primary selection.
	primary:   RefCell<Option<Owned>>,
	/// The drag in flight's payload (`XdndSelection`).
	carried:   RefCell<Option<Owned>>,
	/// Large flavors going out in chunks.
	transfers: RefCell<Vec<Transfer>>,
	/// The drag over a window.
	incoming:  RefCell<Option<Incoming>>,
	/// The drag the app asked for.
	pending:   RefCell<Option<Pending>>,
	/// The drag in flight.
	flight:    RefCell<Option<Flight>>,
}

impl Data {
	// ------------------------------------------------------------ setup

	/// The selection and XDND atoms, interned on first use.
	fn atoms(&self, x: &Conn) -> Atoms {
		*self.atoms.get_or_init(|| {
			Atoms::new(x.xcb)
				.map_err(ReplyError::from)
				.and_then(AtomsCookie::reply)
				.unwrap_or_else(|err| fail(&format!("cannot intern the selection atoms: {err}")))
		})
	}

	/// The hidden window that owns this process's selections, receives the
	/// ones it converts and is its drags' source (made on first use).
	fn helper(&self, x: &Conn) -> Window {
		let made = self.helper.get();
		if made != NONE {
			return made;
		}
		let window = x
			.xcb
			.generate_id()
			.unwrap_or_else(|err| fail(&format!("cannot allocate an X window id: {err}")));
		let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
		if let Err(err) =
			x.xcb
				.create_window(0, window, x.root, -1, -1, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux)
		{
			fail(&format!("cannot create the selection window: {err}"));
		}
		self.helper.set(window);
		window
	}

	/// Makes `window` a drop target (XDND aware).
	pub fn register(&self, x: &Conn, window: Window) {
		let atoms = self.atoms(x);
		let _ =
			x.xcb
				.change_property32(PropMode::REPLACE, window, atoms.XdndAware, AtomEnum::ATOM, &[
					XDND_VERSION,
				]);
	}

	/// Handles `event` when it is the clipboard's or a drag's; whether it
	/// was.
	pub fn handle(&self, x: &Conn, shared: &Rc<Shared>, event: &Event) -> bool {
		let helper = self.helper.get();
		let ours = |window: Window| helper != NONE && window == helper;
		match event {
			Event::SelectionRequest(e) if ours(e.owner) => self.serve(x, e),
			Event::SelectionClear(e) if ours(e.owner) => {
				let atoms = self.atoms(x);
				if e.selection == atoms.CLIPBOARD {
					tracing::debug!("another client took the clipboard");
					self.own.borrow_mut().take();
				} else if e.selection == atoms.PRIMARY {
					tracing::debug!("another client took the primary selection");
					self.primary.borrow_mut().take();
				}
			},
			Event::SelectionNotify(e) if ours(e.requestor) => {},
			Event::PropertyNotify(e) if ours(e.window) => {},
			Event::PropertyNotify(e) if self.is_requestor(e.window) => {
				if e.state == Property::DELETE {
					self.next_chunk(x, e.window, e.atom);
				}
			},
			Event::DestroyNotify(e) if self.is_requestor(e.window) => {
				self
					.transfers
					.borrow_mut()
					.retain(|t| t.requestor != e.window);
			},
			Event::ClientMessage(e) if e.format == 32 && self.is_xdnd(x, e.type_) => {
				self.client_message(x, shared, e);
			},
			_ if self.flight.borrow().is_some() => return self.flight_input(x, shared, event),
			_ => return false,
		}
		true
	}

	/// Whether `kind` is an XDND message.
	fn is_xdnd(&self, x: &Conn, kind: Atom) -> bool {
		let atoms = self.atoms(x);
		[
			atoms.XdndEnter,
			atoms.XdndPosition,
			atoms.XdndStatus,
			atoms.XdndLeave,
			atoms.XdndDrop,
			atoms.XdndFinished,
		]
		.contains(&kind)
	}

	/// Whether `window` is a requestor of an `INCR` transfer.
	fn is_requestor(&self, window: Window) -> bool {
		self
			.transfers
			.borrow()
			.iter()
			.any(|t| t.requestor == window)
	}

	// --------------------------------------------------------- clipboard

	/// The clipboard as a read finds it: this process's own, else another
	/// client's, converted through the [`Requestor`] when read.
	pub fn clipboard(&self, x: &Conn) -> Selection {
		selection(self.atoms(x).CLIPBOARD, &self.own)
	}

	/// Makes `data` the clipboard (empty data clears it).
	pub fn set_clipboard(&self, x: &Conn, _shared: &Shared, data: &ClipboardData) {
		let clipboard = self.atoms(x).CLIPBOARD;
		if data.is_empty() {
			let old = self.own.borrow_mut().take();
			if let Some(old) = old {
				let _ = x.xcb.set_selection_owner(NONE, clipboard, old.time);
			}
			return;
		}
		self.claim(x, clipboard, Payload::clipboard(data), &self.own);
	}

	/// The primary selection as a read finds it (see [`Self::clipboard`]).
	pub fn primary(&self, x: &Conn) -> Selection {
		selection(self.atoms(x).PRIMARY, &self.primary)
	}

	/// Makes `text` the primary selection.
	pub fn set_primary(&self, x: &Conn, text: String) {
		self.claim(x, self.atoms(x).PRIMARY, Payload::text(text), &self.primary);
	}

	/// Makes the helper window own `selection`, serving `payload`, and
	/// records it in `own` (empty when the server refuses).
	fn claim(&self, x: &Conn, selection: Atom, payload: Payload, own: &RefCell<Option<Owned>>) {
		let helper = self.helper(x);
		let payload = Arc::new(payload);
		let owned = acquire(x, helper, selection).map(|time| Owned { payload, time });
		if owned.is_none() {
			tracing::warn!(selection = ?x.atom_name(selection), "cannot own a selection");
		}
		*own.borrow_mut() = owned;
	}

	/// What this process serves on `selection` and since when.
	fn served(&self, atoms: &Atoms, selection: Atom) -> Option<(Arc<Payload>, Timestamp)> {
		let owned = if selection == atoms.CLIPBOARD {
			&self.own
		} else if selection == atoms.PRIMARY {
			&self.primary
		} else if selection == atoms.XdndSelection {
			&self.carried
		} else {
			return None;
		};
		owned
			.borrow()
			.as_ref()
			.map(|o| (Arc::clone(&o.payload), o.time))
	}

	/// Answers another client's request for one of this process's
	/// selections.
	fn serve(&self, x: &Conn, request: &SelectionRequestEvent) {
		let atoms = self.atoms(x);
		// Obsolete clients name no property: the target's name is used.
		let property = if request.property == NONE {
			request.target
		} else {
			request.property
		};
		let answered = self
			.served(&atoms, request.selection)
			.filter(|(_, since)| request.time == CURRENT_TIME || !earlier(request.time, *since))
			.is_some_and(|(payload, since)| {
				if request.target == atoms.MULTIPLE {
					self.convert_multiple(x, request.requestor, property, &payload, since)
				} else {
					self.convert_to(x, request.requestor, request.target, property, &payload, since)
				}
			});
		tracing::debug!(flavor = ?x.atom_name(request.target), answered, "selection requested");
		let notify = SelectionNotifyEvent {
			response_type: SELECTION_NOTIFY_EVENT,
			sequence:      0,
			time:          request.time,
			requestor:     request.requestor,
			selection:     request.selection,
			target:        request.target,
			property:      if answered { property } else { NONE },
		};
		let _ = x
			.xcb
			.send_event(false, request.requestor, EventMask::NO_EVENT, notify);
	}

	/// Writes `target` of `payload` (served since `since`) to `property` of
	/// `requestor`; whether it is offered.
	fn convert_to(
		&self,
		x: &Conn,
		requestor: Window,
		target: Atom,
		property: Atom,
		payload: &Payload,
		since: Timestamp,
	) -> bool {
		let atoms = self.atoms(x);
		if target == atoms.TARGETS {
			let mut targets = vec![atoms.TARGETS, atoms.TIMESTAMP, atoms.MULTIPLE];
			targets.extend(payload.flavors.iter().map(|(mime, _)| x.atom(mime)));
			return x
				.xcb
				.change_property32(PropMode::REPLACE, requestor, property, AtomEnum::ATOM, &targets)
				.is_ok();
		}
		if target == atoms.TIMESTAMP {
			return x
				.xcb
				.change_property32(PropMode::REPLACE, requestor, property, AtomEnum::INTEGER, &[since])
				.is_ok();
		}
		let Some((mime, bytes)) = payload
			.flavors
			.iter()
			.find(|(mime, _)| x.atom(mime) == target)
		else {
			return false;
		};
		let (kind, bytes) = match &**mime {
			"STRING" => (u32::from(AtomEnum::STRING), Arc::from(to_latin1(&payload::text_of(bytes)))),
			"UTF8_STRING" | "TEXT" => (atoms.UTF8_STRING, Arc::clone(bytes)),
			_ => (target, Arc::clone(bytes)),
		};
		self.put(x, requestor, property, kind, bytes)
	}

	/// Answers a `MULTIPLE` request: converts each target its `ATOM_PAIR`
	/// property lists, marking the refused ones.
	fn convert_multiple(
		&self,
		x: &Conn,
		requestor: Window,
		property: Atom,
		payload: &Payload,
		since: Timestamp,
	) -> bool {
		let atoms = self.atoms(x);
		let Some(mut pairs) = x
			.xcb
			.get_property(false, requestor, property, atoms.ATOM_PAIR, 0, 1024)
			.ok()
			.and_then(|cookie| cookie.reply().ok())
			.and_then(|reply| reply.value32().map(Iterator::collect::<Vec<Atom>>))
		else {
			return false;
		};
		for [target, property] in pairs.as_chunks_mut::<2>().0 {
			if *property == NONE || !self.convert_to(x, requestor, *target, *property, payload, since)
			{
				*property = NONE;
			}
		}
		x.xcb
			.change_property32(PropMode::REPLACE, requestor, property, atoms.ATOM_PAIR, &pairs)
			.is_ok()
	}

	/// Writes `bytes` of type `kind` to `property` of `requestor`, in `INCR`
	/// chunks when they exceed a request.
	fn put(
		&self,
		x: &Conn,
		requestor: Window,
		property: Atom,
		kind: Atom,
		bytes: Arc<[u8]>,
	) -> bool {
		let limit = chunk_limit(x.xcb.maximum_request_bytes());
		if bytes.len() <= limit {
			return x
				.xcb
				.change_property8(PropMode::REPLACE, requestor, property, kind, &bytes)
				.is_ok();
		}
		let Ok(len) = u32::try_from(bytes.len()) else {
			return false;
		};
		let atoms = self.atoms(x);
		// Its deletions of the property ask for the next chunks.
		let watch = ChangeWindowAttributesAux::new()
			.event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY);
		if x.xcb.change_window_attributes(requestor, &watch).is_err()
			|| x
				.xcb
				.change_property32(PropMode::REPLACE, requestor, property, atoms.INCR, &[len])
				.is_err()
		{
			return false;
		}
		tracing::debug!(bytes = bytes.len(), "serving a selection in INCR chunks");
		let now = Instant::now();
		let mut transfers = self.transfers.borrow_mut();
		transfers.retain(|t| {
			now.duration_since(t.touched) < TRANSFER_IDLE
				&& !(t.requestor == requestor && t.property == property)
		});
		transfers.push(Transfer { requestor, property, kind, bytes, offset: 0, touched: now });
		true
	}

	/// The requestor took the latest chunk of its transfer to `property`:
	/// writes the next one (an empty one ends it).
	fn next_chunk(&self, x: &Conn, requestor: Window, property: Atom) {
		let limit = chunk_limit(x.xcb.maximum_request_bytes());
		let mut transfers = self.transfers.borrow_mut();
		let Some(at) = transfers
			.iter()
			.position(|t| t.requestor == requestor && t.property == property)
		else {
			return;
		};
		let transfer = &mut transfers[at];
		let range = slice_at(transfer.bytes.len(), transfer.offset, limit);
		let _ = x.xcb.change_property8(
			PropMode::REPLACE,
			requestor,
			property,
			transfer.kind,
			&transfer.bytes[range.clone()],
		);
		transfer.offset = range.end;
		transfer.touched = Instant::now();
		if range.is_empty() {
			tracing::debug!(bytes = transfer.bytes.len(), "INCR transfer done");
			transfers.remove(at);
			if !transfers.iter().any(|t| t.requestor == requestor) {
				let quiet = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
				let _ = x.xcb.change_window_attributes(requestor, &quiet);
			}
		}
	}

	/// A drag's `selection` as `mime` (Latin-1 `STRING`s as UTF-8), converted
	/// into a property of the helper window on the main connection.
	fn fetch(&self, x: &Conn, selection: Atom, mime: &str, time: Timestamp) -> Option<Vec<u8>> {
		let (helper, atoms) = (self.helper(x), self.atoms(x));
		let (kind, bytes) =
			convert(x.xcb, &atoms, helper, selection, x.atom(mime), time, |timeout, wanted| {
				x.wait_for(timeout, wanted)
			})?;
		Some(utf8(kind, bytes))
	}

	// ------------------------------------------------------------ drops

	/// Handles an XDND message to the helper window or a top-level one.
	fn client_message(&self, x: &Conn, shared: &Rc<Shared>, message: &ClientMessageEvent) {
		let atoms = self.atoms(x);
		let data = message.data.as_data32();
		let kind = message.type_;
		if kind == atoms.XdndStatus {
			self.status(x, data);
			return;
		}
		if kind == atoms.XdndFinished {
			self.finished(x, data);
			return;
		}
		let Some(win) = Conn::window_of(shared, message.window) else {
			return;
		};
		if kind == atoms.XdndEnter {
			self.enter(x, &win, data);
		} else if kind == atoms.XdndPosition {
			self.position(x, &win, data);
		} else if kind == atoms.XdndLeave {
			self.leave(shared, Some(data[0]));
		} else if kind == atoms.XdndDrop {
			self.dropped(x, shared, data);
		}
	}

	/// The app answered the drag event it handled on `win`: tells the
	/// source what a drop there would do.
	pub fn answered(&self, x: &Conn, win: &Win, op: Option<DropOp>) {
		let mut incoming = self.incoming.borrow_mut();
		let Some(drag) = incoming
			.as_mut()
			.filter(|d| d.window == win.id && d.data.is_some())
		else {
			return;
		};
		let allowed = drag.allowed;
		drag.answer = op.filter(|op| allowed.contains(*op));
		drag.answered = true;
		self.send_status(x, drag);
	}

	/// Tells the drag's source whether and how the window takes a drop
	/// (asking for every position: answers change across the window).
	fn send_status(&self, x: &Conn, drag: &Incoming) {
		let atoms = self.atoms(x);
		let accept = u32::from(drag.answer.is_some());
		let action = drag.answer.map_or(NONE, |op| action_atom(&atoms, op));
		send(x, drag.source, drag.source, atoms.XdndStatus, [drag.xwindow, accept | 2, 0, 0, action]);
	}

	/// A drag entered `win` (`XdndEnter`): its types; the app hears of it at
	/// its first position.
	fn enter(&self, x: &Conn, win: &Win, data: [u32; 5]) {
		self.leave(&win.shared, None);
		let Some(toplevel) = win.x11() else {
			return;
		};
		let atoms = self.atoms(x);
		let source = data[0];
		let types: Vec<Atom> = if data[1] & 1 == 0 {
			data[2..].to_vec()
		} else {
			x.xcb
				.get_property(false, source, atoms.XdndTypeList, AtomEnum::ATOM, 0, 4096)
				.ok()
				.and_then(|cookie| cookie.reply().ok())
				.and_then(|reply| reply.value32().map(Iterator::collect))
				.unwrap_or_default()
		};
		let types = names(x.xcb, &types);
		tracing::debug!(source, ?types, "drag entered");
		*self.incoming.borrow_mut() = Some(Incoming {
			source,
			window: win.id,
			xwindow: toplevel.window,
			version: (data[1] >> 24).min(XDND_VERSION),
			types,
			data: None,
			pos: DVec2::default(),
			answer: None,
			allowed: DragOps::ALL,
			answered: false,
		});
	}

	/// The drag moved over `win` (`XdndPosition`): the first position
	/// reads its data and enters, later ones move; each gets an answer.
	fn position(&self, x: &Conn, win: &Win, data: [u32; 5]) {
		let helper = self.helper.get();
		let time = data[3];
		let (source, types, first, allowed, pos) = {
			let mut incoming = self.incoming.borrow_mut();
			let Some(drag) = incoming
				.as_mut()
				.filter(|d| d.window == win.id && d.source == data[0])
			else {
				return;
			};
			let [rx, ry] = unpack(data[2]);
			let scale = x.scale.get();
			if let Some(at) = x
				.xcb
				.translate_coordinates(x.root, drag.xwindow, rx, ry)
				.ok()
				.and_then(|cookie| cookie.reply().ok())
			{
				drag.pos = DVec2 { x: f64::from(at.dst_x) / scale, y: f64::from(at.dst_y) / scale };
			}
			drag.allowed = if helper != NONE && drag.source == helper {
				self
					.flight
					.borrow()
					.as_ref()
					.map_or(DragOps::ALL, |f| f.allowed)
			} else if drag.version >= 2 {
				allowed_by(self.action(x, data[4]))
			} else {
				DragOps::COPY
			};
			drag.answered = false;
			let first = drag.data.is_none();
			let types = if first {
				drag.types.clone()
			} else {
				Vec::new()
			};
			(drag.source, types, first, drag.allowed, drag.pos)
		};
		let mods = win.shared.seat.held.get().modifiers(Keymap::Pc);
		if first {
			let data = self.read_drag(x, source, &types, time);
			let kinds = DragKinds {
				files: data.files.len(),
				text:  data.text.is_some(),
				urls:  !data.urls.is_empty(),
			};
			if let Some(drag) = self.incoming.borrow_mut().as_mut() {
				drag.data = Some(data);
			}
			win.dispatch(AppEvent::DragEnter { pos: pos.as_vec2(), kinds, allowed, mods });
		} else {
			win.dispatch(AppEvent::DragOver { pos: pos.as_vec2(), allowed, mods });
		}
		// An app busy in a callback answers later: the source still hears
		// at once (with the last answer).
		let incoming = self.incoming.borrow();
		if let Some(drag) = incoming
			.as_ref()
			.filter(|d| d.window == win.id && !d.answered)
		{
			self.send_status(x, drag);
		}
	}

	/// The drag left its window or another one entered (`source`: only the
	/// drag from that source).
	fn leave(&self, shared: &Shared, source: Option<Window>) {
		let drag = {
			let mut incoming = self.incoming.borrow_mut();
			if source.is_some_and(|s| incoming.as_ref().is_some_and(|d| d.source != s)) {
				return;
			}
			incoming.take()
		};
		if let Some(drag) = drag
			&& drag.data.is_some()
			&& let Some(win) = shared.window(drag.window)
		{
			win.dispatch(AppEvent::DragLeave);
		}
	}

	/// The drag was dropped on its window (`XdndDrop`): the app gets it
	/// when it accepted, and the source hears it finished.
	fn dropped(&self, x: &Conn, shared: &Shared, data: [u32; 5]) {
		let drag = {
			let mut incoming = self.incoming.borrow_mut();
			if incoming.as_ref().is_none_or(|d| d.source != data[0]) {
				return;
			}
			incoming.take()
		};
		let Some(drag) = drag else {
			return;
		};
		let op = drag.answer;
		match (shared.window(drag.window), drag.data, op) {
			(Some(win), Some(data), Some(op)) => {
				tracing::debug!(?op, files = data.files.len(), "dropped");
				win.dispatch(AppEvent::Drop { pos: drag.pos.as_vec2(), data, op });
			},
			(Some(win), Some(_), None) => {
				win.dispatch(AppEvent::DragLeave);
			},
			_ => {},
		}
		let atoms = self.atoms(x);
		let (accepted, action) = match op {
			Some(op) if drag.version >= 5 => (1, action_atom(&atoms, op)),
			_ => (0, NONE),
		};
		send(x, drag.source, drag.source, atoms.XdndFinished, [drag.xwindow, accepted, action, 0, 0]);
	}

	/// What a drag from `source` carries (this process's own from memory).
	fn read_drag(&self, x: &Conn, source: Window, types: &[String], time: Timestamp) -> DragData {
		if source == self.helper.get()
			&& let Some(carried) = self.carried.borrow().as_ref()
		{
			return carried.payload.drag.clone();
		}
		let selection = self.atoms(x).XdndSelection;
		let time = if time == 0 { CURRENT_TIME } else { time };
		payload::drag_of(types.iter().map(String::as_str), |mime| {
			self.fetch(x, selection, mime, time)
		})
	}

	/// The XDND action `atom` names.
	fn action(&self, x: &Conn, atom: Atom) -> Action {
		let atoms = self.atoms(x);
		if atom == atoms.XdndActionCopy {
			Action::Copy
		} else if atom == atoms.XdndActionMove {
			Action::Move
		} else if atom == atoms.XdndActionLink {
			Action::Link
		} else if atom == atoms.XdndActionAsk {
			Action::Ask
		} else {
			Action::Other
		}
	}

	// ------------------------------------------------------------ drags

	/// Records a drag out of `win` to start once the press or pressed move
	/// being handled returns; ends it at once (as canceled) when nothing is
	/// pressed, no operation is allowed or a drag is in flight.
	pub fn request_drag(
		&self,
		_x: &Conn,
		win: &Win,
		data: &DragData,
		image: Option<(&Image, DVec2)>,
		allowed: DragOps,
	) {
		let pressed = win.pressing.get() || win.shared.seat.buttons.get() != 0;
		if !pressed || allowed.is_empty() || win.x11().is_none() || self.flight.borrow().is_some() {
			win.dispatch(AppEvent::DragEnded(None));
			return;
		}
		*self.pending.borrow_mut() = Some(Pending {
			window: win.id,
			payload: Payload::drag(data),
			image: image.map(|(image, grab)| (image.clone(), grab)),
			allowed,
		});
	}

	/// Starts the drag `win` asked for during the event it just handled:
	/// owns `XdndSelection`, grabs the pointer and shows the image.
	pub fn start_pending_drag(&self, x: &Conn, win: &Win) {
		let pending = {
			let mut pending = self.pending.borrow_mut();
			if pending.as_ref().is_none_or(|p| p.window != win.id) {
				return;
			}
			pending.take()
		};
		let (Some(pending), Some(toplevel)) = (pending, win.x11()) else {
			return;
		};
		let atoms = self.atoms(x);
		let helper = self.helper(x);
		let Some(time) = acquire(x, helper, atoms.XdndSelection) else {
			tracing::warn!("cannot own the drag selection");
			win.dispatch(AppEvent::DragEnded(None));
			return;
		};
		let types: Vec<Atom> = pending
			.payload
			.flavors
			.iter()
			.map(|(mime, _)| x.atom(mime))
			.collect();
		let actions: Vec<Atom> = [DropOp::Copy, DropOp::Move, DropOp::Link]
			.into_iter()
			.filter(|op| pending.allowed.contains(*op))
			.map(|op| action_atom(&atoms, op))
			.collect();
		let _ = x.xcb.change_property32(
			PropMode::REPLACE,
			helper,
			atoms.XdndTypeList,
			AtomEnum::ATOM,
			&types,
		);
		let _ = x.xcb.change_property32(
			PropMode::REPLACE,
			helper,
			atoms.XdndActionList,
			AtomEnum::ATOM,
			&actions,
		);
		// The press's implicit grab is an XInput 2 one, which only a grab of
		// the same kind may take over (a core grab finds it taken).
		let mask = XIEventMask::MOTION | XIEventMask::BUTTON_PRESS | XIEventMask::BUTTON_RELEASE;
		let grab = x
			.xcb
			.xinput_xi_grab_device(
				toplevel.window,
				CURRENT_TIME,
				NONE,
				x.input.pointer(),
				GrabMode::ASYNC,
				GrabMode::ASYNC,
				GrabOwner::NO_OWNER,
				&[u32::from(mask)],
			)
			.ok()
			.and_then(|cookie| cookie.reply().ok());
		if grab
			.as_ref()
			.is_none_or(|grab| grab.status != GrabStatus::SUCCESS)
		{
			tracing::warn!(status = ?grab.map(|g| g.status), "cannot grab the pointer for a drag");
			let _ = x.xcb.set_selection_owner(NONE, atoms.XdndSelection, time);
			win.dispatch(AppEvent::DragEnded(None));
			return;
		}
		let icon = pending
			.image
			.as_ref()
			.and_then(|(image, grab)| icon(x, image, *grab));
		tracing::debug!(types = types.len(), image = icon.is_some(), "drag started");
		*self.carried.borrow_mut() = Some(Owned { payload: Arc::new(pending.payload), time });
		*self.flight.borrow_mut() = Some(Flight {
			window: win.id,
			buttons: win.shared.seat.buttons.get(),
			allowed: pending.allowed,
			requested: requested(pending.allowed, win.shared.seat.held.get()),
			types,
			icon,
			target: None,
			finished: false,
			outcome: None,
		});
		if let Some(pointer) = x
			.xcb
			.query_pointer(x.root)
			.ok()
			.and_then(|cookie| cookie.reply().ok())
		{
			self.drag_motion(x, &win.shared, [pointer.root_x, pointer.root_y], time);
		}
	}

	/// The pointer's input during a drag out, and Escape (other keys go on
	/// to the window); whether `event` was taken.
	fn flight_input(&self, x: &Conn, shared: &Rc<Shared>, event: &Event) -> bool {
		let scale = x.scale.get();
		match event {
			Event::XinputMotion(e) => {
				self.drag_motion(x, shared, [whole(e.root_x), whole(e.root_y)], e.time);
			},
			Event::XinputButtonRelease(e) if DROP_BUTTONS.contains(&e.detail) => {
				let pos = DVec2 { x: fixed(e.event_x) / scale, y: fixed(e.event_y) / scale };
				self.release(x, shared, pos, e.time);
			},
			Event::XinputKeyPress(e) if e.detail == ESCAPE => self.cancel(x, shared),
			Event::XinputButtonPress(_) | Event::XinputButtonRelease(_) => {},
			_ => return false,
		}
		true
	}

	/// The drag moved to `root` (pixels): moves its image, follows the
	/// aware window under the pointer and tells it where the pointer is.
	fn drag_motion(&self, x: &Conn, shared: &Shared, root: [i16; 2], time: Timestamp) {
		let atoms = self.atoms(x);
		let helper = self.helper.get();
		let mut flight = self.flight.borrow_mut();
		let Some(flight) = flight.as_mut() else {
			return;
		};
		if let Some((icon, [gx, gy])) = flight.icon {
			let place = ConfigureWindowAux::new()
				.x(i32::from(root[0]) - gx)
				.y(i32::from(root[1]) - gy);
			let _ = x.xcb.configure_window(icon, &place);
		}
		flight.requested = requested(flight.allowed, shared.seat.held.get());
		let found = target_at(x, &atoms, root);
		if flight.target.as_ref().map(|t| t.window) != found.map(|(window, ..)| window) {
			if let Some(old) = flight.target.take() {
				send(x, old.dest, old.window, atoms.XdndLeave, [helper, 0, 0, 0, 0]);
			}
			if let Some((window, dest, version)) = found {
				let ([a, b, c], more) = inline_types(&flight.types);
				send(x, dest, window, atoms.XdndEnter, [
					helper,
					(version << 24) | u32::from(more),
					a,
					b,
					c,
				]);
				flight.target = Some(Target {
					window,
					dest,
					version,
					waiting: false,
					queued: None,
					accepted: false,
					action: None,
				});
			}
		}
		let action = flight.requested.map_or(NONE, |op| action_atom(&atoms, op));
		if let Some(target) = flight.target.as_mut() {
			target.position(x, &atoms, helper, root, time, action);
		}
		x.flush();
	}

	/// The target answered a position (`XdndStatus`).
	fn status(&self, x: &Conn, data: [u32; 5]) {
		let atoms = self.atoms(x);
		let action = self.action(x, data[4]);
		let mut flight = self.flight.borrow_mut();
		let Some(flight) = flight.as_mut() else {
			return;
		};
		let (allowed, requested) = (flight.allowed, flight.requested);
		let Some(target) = flight.target.as_mut().filter(|t| t.window == data[0]) else {
			return;
		};
		target.waiting = false;
		target.accepted = data[1] & 1 != 0;
		target.action = if target.accepted {
			op_of(action)
				.filter(|op| allowed.contains(*op))
				.or(requested)
		} else {
			None
		};
		if let Some((root, time)) = target.queued.take() {
			let action = requested.map_or(NONE, |op| action_atom(&atoms, op));
			target.position(x, &atoms, self.helper.get(), root, time, action);
		}
	}

	/// The target took the drop (`XdndFinished`).
	fn finished(&self, x: &Conn, data: [u32; 5]) {
		let action = self.action(x, data[2]);
		let mut flight = self.flight.borrow_mut();
		let Some(flight) = flight.as_mut() else {
			return;
		};
		let allowed = flight.allowed;
		let Some(target) = flight.target.as_ref().filter(|t| t.window == data[0]) else {
			return;
		};
		flight.outcome = if target.version >= 5 {
			if data[1] & 1 == 0 {
				None
			} else {
				op_of(action)
					.filter(|op| allowed.contains(*op))
					.or(target.action)
			}
		} else {
			target.action
		};
		flight.finished = true;
	}

	/// The button holding the drag was released at `pos` (in its window):
	/// drops on an accepting target and waits for it to finish, else leaves.
	fn release(&self, x: &Conn, shared: &Rc<Shared>, pos: DVec2, time: Timestamp) {
		shared.seat.pointer_pos.set(pos);
		self.land(x);
		let settled = self.pump(x, shared, |data| {
			data
				.flight
				.borrow()
				.as_ref()
				.and_then(|f| f.target.as_ref())
				.is_none_or(|t| !t.waiting && t.queued.is_none())
		});
		let atoms = self.atoms(x);
		let helper = self.helper.get();
		let target = self
			.flight
			.borrow()
			.as_ref()
			.and_then(|f| f.target.as_ref().map(|t| (t.window, t.dest, t.accepted)));
		match target {
			Some((window, dest, true)) if settled => {
				send(x, dest, window, atoms.XdndDrop, [helper, 0, time, 0, 0]);
				let finished = self
					.pump(x, shared, |data| data.flight.borrow().as_ref().is_none_or(|f| f.finished));
				if !finished {
					tracing::warn!(window, "the drop target never finished");
				}
				let op = self.flight.borrow().as_ref().and_then(|f| f.outcome);
				self.end_drag(x, shared, op);
			},
			Some((window, dest, _)) => {
				send(x, dest, window, atoms.XdndLeave, [helper, 0, 0, 0, 0]);
				self.end_drag(x, shared, None);
			},
			None => self.end_drag(x, shared, None),
		}
	}

	/// Escape canceled the drag.
	fn cancel(&self, x: &Conn, shared: &Shared) {
		self.land(x);
		let atoms = self.atoms(x);
		let target = self
			.flight
			.borrow_mut()
			.as_mut()
			.and_then(|f| f.target.take());
		if let Some(target) = target {
			send(x, target.dest, target.window, atoms.XdndLeave, [self.helper.get(), 0, 0, 0, 0]);
		}
		self.end_drag(x, shared, None);
	}

	/// Lets the pointer go and hides the drag's image.
	fn land(&self, x: &Conn) {
		let _ = x
			.xcb
			.xinput_xi_ungrab_device(CURRENT_TIME, x.input.pointer());
		let icon = self
			.flight
			.borrow_mut()
			.as_mut()
			.and_then(|f| f.icon.take());
		if let Some((icon, _)) = icon {
			let _ = x.xcb.destroy_window(icon);
		}
		x.flush();
	}

	/// Handles the transfer's events (selection requests and their chunks,
	/// XDND messages) until `done`, or until none came for
	/// [`READ_TIMEOUT`]; whether `done`. Other events wait for the loop.
	fn pump(&self, x: &Conn, shared: &Rc<Shared>, done: impl Fn(&Self) -> bool) -> bool {
		while !done(self) {
			let Some(event) = x.wait_for(READ_TIMEOUT, |event| self.transfers_event(x, event)) else {
				return false;
			};
			self.handle(x, shared, &event);
		}
		true
	}

	/// Whether `event` moves a transfer on: a request for or chunk of a
	/// selection, an XDND message.
	fn transfers_event(&self, x: &Conn, event: &Event) -> bool {
		let helper = self.helper.get();
		match event {
			Event::SelectionRequest(e) => e.owner == helper,
			Event::SelectionClear(e) => e.owner == helper,
			Event::PropertyNotify(e) => self.is_requestor(e.window),
			Event::DestroyNotify(e) => self.is_requestor(e.window),
			Event::ClientMessage(e) => e.format == 32 && self.is_xdnd(x, e.type_),
			_ => false,
		}
	}

	/// The drag in flight ended with `op`: its window gets the button
	/// release the drag took, then [`AppEvent::DragEnded`].
	fn end_drag(&self, x: &Conn, shared: &Shared, op: Option<DropOp>) {
		let Some(flight) = self.flight.borrow_mut().take() else {
			return;
		};
		let carried = self.carried.borrow_mut().take();
		if let Some(carried) = carried {
			let _ = x
				.xcb
				.set_selection_owner(NONE, self.atoms(x).XdndSelection, carried.time);
		}
		tracing::debug!(?op, "drag ended");
		match shared.window(flight.window) {
			Some(win) => win.drag_ended(flight.buttons, op),
			None => shared.seat.buttons.set(0),
		}
	}
}

/// Makes `owner` own `selection` as of the latest input, else as of the
/// server's current time; when it does since.
fn acquire(x: &Conn, owner: Window, selection: Atom) -> Option<Timestamp> {
	let owns = |time: Timestamp| {
		x.xcb.set_selection_owner(owner, selection, time).is_ok()
			&& x
				.xcb
				.get_selection_owner(selection)
				.ok()
				.and_then(|cookie| cookie.reply().ok())
				.is_some_and(|reply| reply.owner == owner)
	};
	let input = x.time.get();
	if input != CURRENT_TIME && owns(input) {
		return Some(input);
	}
	let now = x.server_time(owner);
	(now != CURRENT_TIME && owns(now)).then_some(now)
}

/// Sends the XDND message `kind` about `window` to `dest`.
fn send(x: &Conn, dest: Window, window: Window, kind: Atom, data: [u32; 5]) {
	let event = ClientMessageEvent {
		response_type: CLIENT_MESSAGE_EVENT,
		format: 32,
		sequence: 0,
		window,
		type_: kind,
		data: data.into(),
	};
	let _ = x.xcb.send_event(false, dest, EventMask::NO_EVENT, event);
}

/// The whole of `property` of `window`, deleted once read: its type and
/// bytes.
fn read_property(xcb: &XCBConnection, window: Window, property: Atom) -> Option<(Atom, Vec<u8>)> {
	let mut bytes = Vec::new();
	let mut offset = 0u32;
	loop {
		let reply = xcb
			.get_property(true, window, property, AtomEnum::ANY, offset, 1 << 20)
			.ok()?
			.reply()
			.ok()?;
		bytes.extend_from_slice(&reply.value);
		if reply.bytes_after == 0 {
			return Some((reply.type_, bytes));
		}
		offset += u32::try_from(reply.value.len() / 4).ok()?;
	}
}

/// Converts `selection` to `target` into `property` of `window` on `xcb`
/// and reads it (`INCR` transfers whole), each step bounded by
/// [`READ_TIMEOUT`]: its type and bytes. `wait_for` waits for the
/// connection's next event its predicate picks, keeping or dropping the
/// rest as the connection needs.
fn convert(
	xcb: &XCBConnection,
	atoms: &Atoms,
	window: Window,
	selection: Atom,
	target: Atom,
	time: Timestamp,
	wait_for: impl Fn(Duration, &dyn Fn(&Event) -> bool) -> Option<Event>,
) -> Option<(Atom, Vec<u8>)> {
	let property = atoms.STENCIL_SELECTION;
	let _ = xcb.delete_property(window, property);
	xcb.convert_selection(window, selection, target, property, time)
		.ok()?;
	let notified = wait_for(READ_TIMEOUT, &|event: &Event| {
		matches!(event, Event::SelectionNotify(e)
			if e.requestor == window && e.selection == selection && e.target == target)
	});
	let Some(Event::SelectionNotify(notified)) = notified else {
		tracing::warn!(flavor = ?names(xcb, &[target]).pop(), "timed out converting a selection");
		return None;
	};
	if notified.property == NONE {
		return None;
	}
	let (kind, bytes) = read_property(xcb, window, notified.property)?;
	if kind != atoms.INCR {
		tracing::debug!(bytes = bytes.len(), "received a selection");
		return Some((kind, bytes));
	}
	// Reading the INCR property deleted it, which starts the chunks.
	let mut whole = Vec::new();
	let mut kind = NONE;
	loop {
		let ready = wait_for(READ_TIMEOUT, &|event: &Event| {
			matches!(event, Event::PropertyNotify(e)
				if e.window == window && e.atom == notified.property && e.state == Property::NEW_VALUE)
		});
		if ready.is_none() {
			tracing::warn!(bytes = whole.len(), "timed out receiving a selection in chunks");
			return None;
		}
		let (chunk_kind, chunk) = read_property(xcb, window, notified.property)?;
		if chunk.is_empty() {
			tracing::debug!(bytes = whole.len(), "received a selection in INCR chunks");
			return Some((kind, whole));
		}
		kind = chunk_kind;
		whole.extend_from_slice(&chunk);
	}
}

/// A converted flavor's bytes of type `kind`, Latin-1 `STRING`s as UTF-8.
fn utf8(kind: Atom, bytes: Vec<u8>) -> Vec<u8> {
	if kind == u32::from(AtomEnum::STRING) {
		latin1(&bytes).into_bytes()
	} else {
		bytes
	}
}

/// A connection of its own that converts the clipboard and the primary
/// selection other clients own into a property of its own hidden window.
/// Its events are only those conversions' answers, so a read waits on it
/// alone, on whichever thread reads: a paste reads on a worker
/// ([`Clipboard::detach`](crate::Clipboard::detach)) while the main loop
/// goes on, serving this process's own selections included.
struct Requestor {
	/// The connection.
	xcb:    XCBConnection,
	/// The window conversions go to.
	window: Window,
	/// Interned atoms (the server's, so the main connection's too).
	atoms:  Atoms,
}

/// The [`Requestor`], connected on first use (`None` when it cannot be),
/// one read at a time.
static REQUESTOR: LazyLock<Option<Mutex<Requestor>>> = LazyLock::new(|| {
	Requestor::connect()
		.inspect_err(|error| tracing::warn!(%error, "cannot connect the selection reader"))
		.ok()
		.map(Mutex::new)
});

impl Requestor {
	/// Connects to `$DISPLAY` (the host's connection loaded libxcb) and
	/// makes the window conversions go to.
	fn connect() -> Result<Self, String> {
		let (xcb, screen) = XCBConnection::connect(None).map_err(|err| err.to_string())?;
		let root = xcb
			.setup()
			.roots
			.get(screen)
			.ok_or_else(|| format!("the X server has no screen {screen}"))?
			.root;
		let atoms = Atoms::new(&xcb)
			.map_err(ReplyError::from)
			.and_then(AtomsCookie::reply)
			.map_err(|err| err.to_string())?;
		let window = xcb.generate_id().map_err(|err| err.to_string())?;
		let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
		xcb.create_window(0, window, root, -1, -1, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux)
			.map_err(|err| err.to_string())?;
		xcb.flush().map_err(|err| err.to_string())?;
		Ok(Self { xcb, window, atoms })
	}

	/// Waits up to `timeout` for an event `wanted` picks. The others are
	/// late answers to reads that timed out: dropped.
	fn wait_for(&self, timeout: Duration, wanted: &dyn Fn(&Event) -> bool) -> Option<Event> {
		if let Err(error) = self.xcb.flush() {
			tracing::warn!(%error, "the selection reader's connection broke");
			return None;
		}
		let deadline = Instant::now() + timeout;
		loop {
			match self.xcb.poll_for_event() {
				Ok(Some(event)) if wanted(&event) => return Some(event),
				Ok(Some(_)) => {},
				Ok(None) => {
					let left = deadline.saturating_duration_since(Instant::now());
					if left.is_zero() {
						return None;
					}
					let mut pollfd = libc::pollfd {
						fd:      self.xcb.as_fd().as_raw_fd(),
						events:  libc::POLLIN,
						revents: 0,
					};
					// Rounded up: a wait shorter than a millisecond would not
					// wait at all.
					let millis = i32::try_from(left.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
					// SAFETY: one initialized entry, whose descriptor the
					// connection keeps open.
					unsafe { libc::poll(&raw mut pollfd, 1, millis) };
				},
				Err(error) => {
					tracing::warn!(%error, "the selection reader's connection broke");
					return None;
				},
			}
		}
	}

	/// `selection` converted to `target`: its type and bytes.
	fn convert(&self, selection: Atom, target: Atom) -> Option<(Atom, Vec<u8>)> {
		convert(
			&self.xcb,
			&self.atoms,
			self.window,
			selection,
			target,
			CURRENT_TIME,
			|timeout, wanted| self.wait_for(timeout, wanted),
		)
	}

	/// The media types `selection`'s owner offers, without the selection
	/// protocol's own targets such as `TARGETS`.
	fn targets(&self, selection: Atom) -> Vec<String> {
		let Some((_, bytes)) = self.convert(selection, self.atoms.TARGETS) else {
			return Vec::new();
		};
		let mut targets = names(&self.xcb, &atoms_of(&bytes));
		targets.retain(|mime| !PROTOCOL_TARGETS.contains(&mime.as_str()));
		targets
	}

	/// `selection` as `mime` (Latin-1 `STRING`s as UTF-8).
	fn fetch(&self, selection: Atom, mime: &str) -> Option<Vec<u8>> {
		let target = self
			.xcb
			.intern_atom(false, mime.as_bytes())
			.ok()?
			.reply()
			.ok()?
			.atom;
		let (kind, bytes) = self.convert(selection, target)?;
		Some(utf8(kind, bytes))
	}
}

/// Runs `read` with the [`Requestor`], after any read in progress; `None`
/// without one.
fn with_requestor<T>(read: impl FnOnce(&Requestor) -> T) -> Option<T> {
	REQUESTOR.as_ref().map(|requestor| read(&requestor.lock()))
}

/// `selection`: what this process serves on it while it owns it (as `own`),
/// else another client's.
fn selection(selection: Atom, own: &RefCell<Option<Owned>>) -> Selection {
	if let Some(own) = own.borrow().as_ref() {
		return Selection::Served(Arc::clone(&own.payload));
	}
	Selection::Remote(Arc::new(Memo::new(Converted { selection, offered: OnceLock::new() })))
}

/// Another client's `selection`, converted through the [`Requestor`] when
/// read.
struct Converted {
	/// `CLIPBOARD` or `PRIMARY`.
	selection: Atom,
	/// The media types its owner offers, asked once per read.
	offered:   OnceLock<Vec<String>>,
}

impl Fetch for Converted {
	fn offered(&self) -> Vec<String> {
		self
			.offered
			.get_or_init(|| {
				with_requestor(|requestor| requestor.targets(self.selection)).unwrap_or_default()
			})
			.clone()
	}

	fn fetch(&self, mime: &str) -> Option<Vec<u8>> {
		with_requestor(|requestor| requestor.fetch(self.selection, mime)).flatten()
	}
}

/// The atoms in a 32-bit property's bytes.
fn atoms_of(bytes: &[u8]) -> Vec<Atom> {
	bytes
		.as_chunks::<4>()
		.0
		.iter()
		.copied()
		.map(u32::from_ne_bytes)
		.collect()
}

/// The names of `atoms` (asked for all at once).
fn names(xcb: &XCBConnection, atoms: &[Atom]) -> Vec<String> {
	let cookies: Vec<_> = atoms
		.iter()
		.filter(|&&atom| atom != NONE)
		.filter_map(|&atom| xcb.get_atom_name(atom).ok())
		.collect();
	cookies
		.into_iter()
		.filter_map(|cookie| cookie.reply().ok())
		.filter_map(|reply| String::from_utf8(reply.name).ok())
		.collect()
}

/// The aware window under `root` (pixels): it, where its messages go and
/// the XDND version both sides speak.
fn target_at(x: &Conn, atoms: &Atoms, root: [i16; 2]) -> Option<(Window, Window, u32)> {
	let mut parent = x.root;
	for _ in 0..MAX_DEPTH {
		let child = x
			.xcb
			.translate_coordinates(x.root, parent, root[0], root[1])
			.ok()?
			.reply()
			.ok()?
			.child;
		if child == NONE {
			return None;
		}
		if let Some(found) = aware(x, atoms, child) {
			return Some(found);
		}
		parent = child;
	}
	None
}

/// `window` when it takes XDND drops (version 3 and up): it, where its
/// messages go (its `XdndProxy`) and the version both sides speak.
fn aware(x: &Conn, atoms: &Atoms, window: Window) -> Option<(Window, Window, u32)> {
	let proxy = cardinal(x, window, atoms.XdndProxy, AtomEnum::WINDOW).filter(|&proxy| {
		proxy != NONE && cardinal(x, proxy, atoms.XdndProxy, AtomEnum::WINDOW) == Some(proxy)
	});
	let dest = proxy.unwrap_or(window);
	let version = cardinal(x, dest, atoms.XdndAware, AtomEnum::ATOM)?;
	(version >= 3).then_some((window, dest, version.min(XDND_VERSION)))
}

/// The first 32-bit value of `property` (of type `kind`) of `window`.
fn cardinal(x: &Conn, window: Window, property: Atom, kind: AtomEnum) -> Option<u32> {
	x.xcb
		.get_property(false, window, property, kind, 0, 1)
		.ok()?
		.reply()
		.ok()?
		.value32()?
		.next()
}

/// A window showing `image` at the pointer, which holds it at `grab`
/// (points): the window and its offset from the pointer in pixels. `None`
/// without a 32-bit visual.
fn icon(x: &Conn, image: &Image, grab: DVec2) -> Option<(Window, [i32; 2])> {
	let visual = x.argb?;
	let (width, height) = (u16::try_from(image.width).ok()?, u16::try_from(image.height).ok()?);
	let count = usize::from(width) * usize::from(height);
	if count == 0 || image.pixels.len() < count {
		return None;
	}
	let stride = usize::from(width) * 4;
	let rows = (x.xcb.maximum_request_bytes().saturating_sub(64) / stride).min(usize::from(height));
	if rows == 0 {
		return None;
	}
	let msb = x.xcb.setup().image_byte_order == ImageOrder::MSB_FIRST;
	let bytes = premultiplied(&image.pixels[..count], msb);
	// The image is the window's background: the server repaints it.
	let pixmap = x.xcb.generate_id().ok()?;
	x.xcb
		.create_pixmap(32, pixmap, x.root, width, height)
		.ok()?;
	let gc = x.xcb.generate_id().ok()?;
	x.xcb.create_gc(gc, pixmap, &CreateGCAux::new()).ok()?;
	for (index, band) in bytes.chunks(rows * stride).enumerate() {
		let top = i16::try_from(index * rows).ok()?;
		let lines = u16::try_from(band.len() / stride).ok()?;
		x.xcb
			.put_image(ImageFormat::Z_PIXMAP, pixmap, gc, width, lines, 0, top, 0, 32, band)
			.ok()?;
	}
	let _ = x.xcb.free_gc(gc);
	let window = x.xcb.generate_id().ok()?;
	let aux = CreateWindowAux::new()
		.background_pixmap(pixmap)
		.border_pixel(0)
		.colormap(visual.colormap)
		.override_redirect(1);
	x.xcb
		.create_window(
			32,
			window,
			x.root,
			0,
			0,
			width,
			height,
			0,
			WindowClass::INPUT_OUTPUT,
			visual.id,
			&aux,
		)
		.ok()?;
	let _ = x.xcb.free_pixmap(pixmap);
	// No input region: the window under it is the drop target.
	let _ = x.xcb.shape_rectangles(
		shape::SO::SET,
		shape::SK::INPUT,
		ClipOrdering::UNSORTED,
		window,
		0,
		0,
		&[],
	);
	let kind = x.atom("_NET_WM_WINDOW_TYPE_DND");
	let _ = x.xcb.change_property32(
		PropMode::REPLACE,
		window,
		x.atoms._NET_WM_WINDOW_TYPE,
		AtomEnum::ATOM,
		&[kind],
	);
	let _ = x.xcb.map_window(window);
	let held = |v: f64| {
		(v * image.scale)
			.round()
			.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i32
	};
	Some((window, [held(grab.x), held(grab.y)]))
}

/// Straight-alpha `pixels` as premultiplied 32-bit ARGB in the server's
/// byte order (`msb`: big-endian).
fn premultiplied(pixels: &[Rgba8], msb: bool) -> Vec<u8> {
	let mut bytes = Vec::with_capacity(pixels.len() * 4);
	for pixel in pixels {
		let [r, g, b, a] = pixel.0;
		let premul = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
		let argb = [a, premul(r), premul(g), premul(b)];
		if msb {
			bytes.extend_from_slice(&argb);
		} else {
			bytes.extend_from_slice(&[argb[3], argb[2], argb[1], argb[0]]);
		}
	}
	bytes
}

/// The XDND action atom of `op`.
const fn action_atom(atoms: &Atoms, op: DropOp) -> Atom {
	match op {
		DropOp::Copy => atoms.XdndActionCopy,
		DropOp::Move => atoms.XdndActionMove,
		DropOp::Link => atoms.XdndActionLink,
	}
}

/// The operations a source asking for `action` allows (ask lets the
/// target choose; an unknown action leaves every one).
const fn allowed_by(action: Action) -> DragOps {
	match action {
		Action::Copy => DragOps::COPY,
		Action::Move => DragOps::MOVE,
		Action::Link => DragOps::LINK,
		Action::Ask => DragOps::COPY.with(DropOp::Move),
		Action::Other => DragOps::ALL,
	}
}

/// The operation of a target's `action` (`None`: one it leaves open).
const fn op_of(action: Action) -> Option<DropOp> {
	match action {
		Action::Copy => Some(DropOp::Copy),
		Action::Move => Some(DropOp::Move),
		Action::Link => Some(DropOp::Link),
		Action::Ask | Action::Other => None,
	}
}

/// The operation a drag asks of targets among `allowed`: copy, else move,
/// else link; Shift prefers moving.
fn requested(allowed: DragOps, held: Held) -> Option<DropOp> {
	let order = if held.shift {
		[DropOp::Move, DropOp::Copy, DropOp::Link]
	} else {
		[DropOp::Copy, DropOp::Move, DropOp::Link]
	};
	order.into_iter().find(|op| allowed.contains(*op))
}

/// The types `XdndEnter` carries itself (the first three) and whether
/// there are more (then the target reads `XdndTypeList`).
fn inline_types(types: &[Atom]) -> ([Atom; 3], bool) {
	let mut inline = [NONE; 3];
	for (slot, &kind) in inline.iter_mut().zip(types) {
		*slot = kind;
	}
	(inline, types.len() > 3)
}

/// The bytes of a transfer's next chunk: from `offset` on, at most
/// `limit` (empty past the end: the chunk that ends an `INCR` transfer).
fn slice_at(len: usize, offset: usize, limit: usize) -> Range<usize> {
	let start = offset.min(len);
	start..(start + limit).min(len)
}

/// The largest property written at once under requests of at most
/// `max_request` bytes.
fn chunk_limit(max_request: usize) -> usize {
	CHUNK.min(max_request.saturating_sub(32)).max(1)
}

/// Whether server time `a` is before `b` (timestamps wrap around).
const fn earlier(a: Timestamp, b: Timestamp) -> bool {
	a != b && b.wrapping_sub(a) < 1 << 31
}

/// A root position packed as XDND sends it (x high, y low).
fn pack([x, y]: [i16; 2]) -> u32 {
	(u32::from(x.cast_unsigned()) << 16) | u32::from(y.cast_unsigned())
}

/// A root position XDND packed.
fn unpack(packed: u32) -> [i16; 2] {
	let half = |bits: u32| {
		u16::try_from(bits & 0xffff)
			.unwrap_or_default()
			.cast_signed()
	};
	[half(packed >> 16), half(packed)]
}

/// A 16.16 fixed-point value.
fn fixed(value: i32) -> f64 {
	f64::from(value) / 65536.0
}

/// The whole pixel of a 16.16 fixed-point coordinate.
fn whole(value: i32) -> i16 {
	i16::try_from(value >> 16).unwrap_or(if value < 0 { i16::MIN } else { i16::MAX })
}

/// Latin-1 (`STRING`) bytes as text.
fn latin1(bytes: &[u8]) -> String {
	bytes.iter().copied().map(char::from).collect()
}

/// Text as Latin-1 (`STRING`) bytes, `?` for what Latin-1 lacks.
fn to_latin1(text: &str) -> Vec<u8> {
	text
		.chars()
		.map(|c| u8::try_from(c).unwrap_or(b'?'))
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn asking_sources_allow_copy_and_move_and_unknown_ones_everything() {
		let ask = allowed_by(Action::Ask);
		assert!(ask.contains(DropOp::Copy) && ask.contains(DropOp::Move));
		assert!(!ask.contains(DropOp::Link));
		assert_eq!(allowed_by(Action::Other), DragOps::ALL);
		assert_eq!(allowed_by(Action::Link), DragOps::LINK);
		assert_eq!(op_of(Action::Ask), None, "an asking target leaves the choice open");
	}

	#[test]
	fn drags_ask_for_copies_unless_shift_prefers_moving() {
		let both = DragOps::COPY.with(DropOp::Move);
		assert_eq!(requested(both, Held::default()), Some(DropOp::Copy));
		assert_eq!(requested(both, Held { shift: true, ..Held::default() }), Some(DropOp::Move));
		assert_eq!(requested(DragOps::LINK, Held::default()), Some(DropOp::Link));
		assert_eq!(requested(DragOps::NONE, Held::default()), None);
	}

	#[test]
	fn enter_carries_three_types_and_flags_longer_lists() {
		assert_eq!(inline_types(&[7, 8]), ([7, 8, NONE], false));
		assert_eq!(inline_types(&[1, 2, 3]), ([1, 2, 3], false));
		assert_eq!(inline_types(&[1, 2, 3, 4]), ([1, 2, 3], true));
	}

	#[test]
	fn incr_chunks_cover_the_data_then_end_empty() {
		let limit = chunk_limit(usize::MAX);
		assert_eq!(limit, CHUNK, "big requests still go out in bounded chunks");
		assert!(chunk_limit(262_140) < 262_140, "a chunk fits in a request with its header");
		let len = 300_000;
		let first = slice_at(len, 0, limit);
		let second = slice_at(len, first.end, limit);
		assert_eq!(first, 0..CHUNK);
		assert_eq!(second, CHUNK..len);
		assert!(slice_at(len, second.end, limit).is_empty(), "an empty chunk ends the transfer");
	}

	#[test]
	fn strings_are_latin1() {
		assert_eq!(latin1(b"caf\xe9"), "café");
		assert_eq!(to_latin1("café €"), b"caf\xe9 ?");
	}

	#[test]
	fn timestamps_compare_across_wraparound() {
		assert!(earlier(5, 10));
		assert!(!earlier(10, 5));
		assert!(!earlier(7, 7));
		assert!(earlier(u32::MAX - 1, 3), "the clock wrapped between them");
	}

	#[test]
	fn root_positions_round_trip_through_packing() {
		for point in [[0, 0], [1919, 1079], [-20, 300], [i16::MAX, i16::MIN]] {
			assert_eq!(unpack(pack(point)), point);
		}
		assert_eq!(whole(-(3 << 16) - 1), -4);
		assert_eq!(whole((5 << 16) | 0x8000), 5);
	}
}
