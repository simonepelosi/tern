//! The clipboard and drag and drop through the seat's data device, and the
//! primary selection (what a middle click pastes) through its
//! `zwp_primary_selection_device_v1`.
//!
//! Selections other clients offer are read through pipes on whichever
//! thread reads them (a paste reads on a worker), drags' on the main
//! thread, each bounded by [`READ_TIMEOUT`]; what this process offers is
//! written from a short-lived thread per request, so a slow reader never
//! stalls the windows, whole into a reader's descriptor blocking or not
//! (bounded by [`WRITE_TIMEOUT`]). Reading this process's own offer would
//! wait on itself, so its own selection and drag are answered from memory.

use std::{
	cell::{Cell, RefCell},
	fs::File,
	io::{self, ErrorKind, PipeReader, PipeWriter, Read, Write},
	os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
	sync::Arc,
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use stencil_filetype::clipboard::{WAYLAND_DROP, preferred};
use stencil_thread::{Builder, Qos};
use wayland_client::{
	Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
	protocol::{
		wl_buffer::WlBuffer,
		wl_data_device::{self, WlDataDevice},
		wl_data_device_manager::{DndAction, WlDataDeviceManager},
		wl_data_offer::{self, WlDataOffer},
		wl_data_source::{self, WlDataSource},
		wl_surface::WlSurface,
	},
};
use wayland_protocols::wp::primary_selection::zv1::client::{
	zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
	zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1},
	zwp_primary_selection_offer_v1::{self, ZwpPrimarySelectionOfferV1},
	zwp_primary_selection_source_v1::{self, ZwpPrimarySelectionSourceV1},
};

use super::{Conn, dispatch::State};
use crate::{
	ClipboardData, DVec2, DragData, DragKinds, DragOps, DropOp, Event, Image, Keymap,
	linux::{
		payload::{self, Fetch, Memo, Payload, Selection},
		shared::Shared,
		window::Win,
	},
};

/// Longest wait for another client to hand over offered data.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Longest another client may leave the pipe of this process's offer full
/// before the rest of the offer is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// What an offer from another client carries (user data of its
/// `wl_data_offer` or `zwp_primary_selection_offer_v1`).
#[derive(Debug, Default)]
pub struct Offered {
	/// Media types, in announcement order.
	mimes:   Mutex<Vec<String>>,
	/// Drag actions the source allows (`None` before it says).
	actions: Mutex<Option<DndAction>>,
}

impl Offered {
	/// The media types announced so far.
	fn mimes(&self) -> Vec<String> {
		self.mimes.lock().clone()
	}
}

/// A drag from any client over one of the windows.
struct Incoming {
	/// Its offer (`None`: a drag without data).
	offer:   Option<WlDataOffer>,
	/// Serial of its `enter`, for accepting.
	serial:  u32,
	/// The window it is over.
	window:  u64,
	/// Pointer position.
	pos:     DVec2,
	/// What it carries (read at `enter`).
	data:    DragData,
	/// The window's last answer.
	answer:  Option<DropOp>,
	/// Operations the source allows.
	allowed: DragOps,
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

/// A drag this process runs.
struct Flight {
	/// Its source.
	source:  WlDataSource,
	/// The window it started from.
	window:  u64,
	/// Buttons held when it started (their release goes to the drag).
	buttons: u8,
	/// The action the compositor chose.
	action:  Cell<Option<DropOp>>,
	/// The icon surface and its buffer.
	icon:    Option<(WlSurface, WlBuffer)>,
}

/// The data devices' state.
#[derive(Default)]
pub struct Data {
	/// The selection another client (or this one) offers.
	selection:   RefCell<Option<WlDataOffer>>,
	/// This process's selection source and what it serves.
	own:         RefCell<Option<(WlDataSource, Arc<Payload>)>>,
	/// Whether `own` is still the selection: set by a copy, cleared when the
	/// compositor announces a selection that is not ours. A compositor that
	/// refuses a copy (a stale serial) never cancels the source, so without
	/// this a refused copy would answer every read until the next copy.
	own_current: Cell<bool>,
	/// The primary selection another client (or this one) offers.
	primary:     RefCell<Option<ZwpPrimarySelectionOfferV1>>,
	/// This process's primary selection source and what it serves.
	own_primary: RefCell<Option<(ZwpPrimarySelectionSourceV1, Arc<Payload>)>>,
	/// The drag over a window.
	incoming:    RefCell<Option<Incoming>>,
	/// The drag the app asked for.
	pending:     RefCell<Option<Pending>>,
	/// The drag in flight.
	flight:      RefCell<Option<Flight>>,
	/// The drag in flight's payload (answers our own offers).
	carried:     RefCell<Option<Arc<Payload>>>,
}

impl Data {
	// --------------------------------------------------------- clipboard

	/// Makes `data` the selection (empty data clears it).
	pub fn set_clipboard(&self, wl: &Conn, data: &ClipboardData) {
		let device = wl.seat.device.borrow();
		let (Some(device), Some(manager)) = (device.as_ref(), &wl.globals.data) else {
			return;
		};
		if let Some((old, _)) = self.own.borrow_mut().take() {
			old.destroy();
		}
		if data.is_empty() {
			device.set_selection(None, wl.seat.serial.get());
			return;
		}
		let payload = Arc::new(Payload::clipboard(data));
		let source = offer_source(manager, &wl.qh, &payload);
		source.offer(owner_mime());
		device.set_selection(Some(&source), wl.seat.serial.get());
		*self.own.borrow_mut() = Some((source, payload));
		self.own_current.set(true);
	}

	/// What this process's selection serves, while it is the selection.
	fn served(&self) -> Option<Arc<Payload>> {
		let own = self.own.borrow();
		own.as_ref()
			.filter(|_| self.own_current.get())
			.map(|(_, payload)| Arc::clone(payload))
	}

	/// The selection as a read finds it: this process's own, else another
	/// client's offer, received through pipes when read.
	pub fn clipboard(&self, wl: &Conn) -> Selection {
		if let Some(payload) = self.served() {
			return Selection::Served(payload);
		}
		self
			.selection
			.borrow()
			.as_ref()
			.map_or(Selection::Empty, |offer| remote(&wl.connection, offer))
	}

	/// The compositor announced a new selection.
	fn set_selection(&self, offer: Option<WlDataOffer>) {
		let marker = owner_mime();
		let ours = offer
			.as_ref()
			.and_then(offered)
			.is_some_and(|o| o.mimes().contains(&marker));
		self.own_current.set(ours);
		if let Some(old) = self.selection.replace(offer) {
			old.destroy();
		}
	}

	// ------------------------------------------------- primary selection

	/// Makes `text` the primary selection, as of the latest key or button
	/// press (compositors ignore clients without focus).
	pub fn set_primary(&self, wl: &Conn, text: String) {
		let device = wl.seat.primary.borrow();
		let (Some(device), Some(manager)) = (device.as_ref(), &wl.globals.primary) else {
			return;
		};
		if let Some((old, _)) = self.own_primary.borrow_mut().take() {
			old.destroy();
		}
		let payload = Arc::new(Payload::text(text));
		let source = manager.create_source(&wl.qh, Arc::clone(&payload));
		for mime in payload.offered_types() {
			source.offer(mime);
		}
		device.set_selection(Some(&source), wl.seat.serial.get());
		*self.own_primary.borrow_mut() = Some((source, payload));
	}

	/// The primary selection as a read finds it (see [`Self::clipboard`]).
	pub fn primary(&self, wl: &Conn) -> Selection {
		if let Some((_, payload)) = self.own_primary.borrow().as_ref() {
			return Selection::Served(Arc::clone(payload));
		}
		self
			.primary
			.borrow()
			.as_ref()
			.map_or(Selection::Empty, |offer| remote(&wl.connection, offer))
	}

	/// The compositor announced a new primary selection.
	fn set_primary_offer(&self, offer: Option<ZwpPrimarySelectionOfferV1>) {
		if let Some(old) = self.primary.replace(offer) {
			old.destroy();
		}
	}

	// ------------------------------------------------------------ drops

	/// The app answered the drag event it handled on `win`: tells the
	/// compositor what a drop there would do.
	pub fn answered(&self, win: &Win, op: Option<DropOp>) {
		let mut incoming = self.incoming.borrow_mut();
		let Some(drag) = incoming.as_mut().filter(|d| d.window == win.id) else {
			return;
		};
		let op = op.filter(|op| drag.allowed.contains(*op));
		drag.answer = op;
		let Some(offer) = &drag.offer else {
			return;
		};
		let mime = offered(offer).and_then(|o| {
			preferred(o.mimes().iter().map(String::as_str), &WAYLAND_DROP).map(str::to_owned)
		});
		if let Some(op) = op {
			offer.accept(drag.serial, mime);
			if offer.version() >= 3 {
				offer.set_actions(dnd_action(op), dnd_action(op));
			}
		} else {
			offer.accept(drag.serial, None);
			if offer.version() >= 3 {
				offer.set_actions(DndAction::empty(), DndAction::empty());
			}
		}
	}

	/// A drag entered `win`.
	fn enter(&self, wl: &Conn, win: &Win, serial: u32, pos: DVec2, offer: Option<WlDataOffer>) {
		self.leave(&win.shared);
		let data = offer
			.as_ref()
			.map_or_default(|offer| self.read_drag(wl, offer));
		let allowed = match offer.as_ref().map(|o| (o.version(), offered(o))) {
			Some((3.., Some(offered))) => offered.actions.lock().map_or(DragOps::COPY, drag_ops),
			Some(_) => DragOps::COPY,
			None => DragOps::ALL,
		};
		let kinds = DragKinds {
			files: data.files.len(),
			text:  data.text.is_some(),
			urls:  !data.urls.is_empty(),
		};
		*self.incoming.borrow_mut() =
			Some(Incoming { offer, serial, window: win.id, pos, data, answer: None, allowed });
		let mods = win.shared.seat.held.get().modifiers(Keymap::Pc);
		win.dispatch(Event::DragEnter { pos: pos.as_vec2(), kinds, allowed, mods });
	}

	/// The drag moved over its window.
	fn motion(&self, shared: &Shared, pos: DVec2) {
		let (window, allowed) = {
			let mut incoming = self.incoming.borrow_mut();
			let Some(drag) = incoming.as_mut() else {
				return;
			};
			drag.pos = pos;
			(drag.window, drag.allowed)
		};
		if let Some(win) = shared.window(window) {
			let mods = shared.seat.held.get().modifiers(Keymap::Pc);
			win.dispatch(Event::DragOver { pos: pos.as_vec2(), allowed, mods });
		}
	}

	/// The drag left its window (or was canceled over it).
	fn leave(&self, shared: &Shared) {
		let Some(drag) = self.incoming.borrow_mut().take() else {
			return;
		};
		if let Some(offer) = drag.offer {
			offer.destroy();
		}
		if let Some(win) = shared.window(drag.window) {
			win.dispatch(Event::DragLeave);
		}
	}

	/// The drag was dropped on its window.
	fn dropped(&self, shared: &Shared) {
		let Some(drag) = self.incoming.borrow_mut().take() else {
			return;
		};
		let win = shared.window(drag.window);
		if let (Some(win), Some(op)) = (&win, drag.answer) {
			win.dispatch(Event::Drop { pos: drag.pos.as_vec2(), data: drag.data, op });
		} else if let Some(win) = &win {
			win.dispatch(Event::DragLeave);
		}
		if let Some(offer) = drag.offer {
			if drag.answer.is_some() && offer.version() >= 3 {
				offer.finish();
			}
			offer.destroy();
		}
	}

	/// What a drag's offer carries (this process's own drag from memory).
	fn read_drag(&self, wl: &Conn, offer: &WlDataOffer) -> DragData {
		if let Some(payload) = self.carried.borrow().as_ref() {
			return payload.drag.clone();
		}
		let Some(offered) = offered(offer) else {
			return DragData::default();
		};
		let mimes = offered.mimes();
		payload::drag_of(mimes.iter().map(String::as_str), |mime| {
			receive(&wl.connection, offer, mime)
		})
	}

	// ------------------------------------------------------------ drags

	/// Records a drag out of `win` to start once the press or pressed move
	/// being handled returns; ends it at once (as canceled) when nothing
	/// is pressed, no operation is allowed or there is no data device.
	pub fn request_drag(
		&self,
		wl: &Conn,
		win: &Win,
		data: &DragData,
		image: Option<(&Image, DVec2)>,
		allowed: DragOps,
	) {
		let pressed = win.pressing.get() || win.shared.seat.buttons.get() != 0;
		if !pressed
			|| allowed.is_empty()
			|| wl.seat.device.borrow().is_none()
			|| self.flight.borrow().is_some()
		{
			win.dispatch(Event::DragEnded(None));
			return;
		}
		*self.pending.borrow_mut() = Some(Pending {
			window: win.id,
			payload: Payload::drag(data),
			image: image.map(|(image, grab)| (image.clone(), grab)),
			allowed,
		});
	}

	/// Starts the drag `win` asked for during the event it just handled.
	pub fn start_pending_drag(&self, wl: &Conn, win: &Win) {
		let pending = {
			let mut pending = self.pending.borrow_mut();
			if pending.as_ref().is_none_or(|p| p.window != win.id) {
				return;
			}
			pending.take()
		};
		let Some(pending) = pending else {
			return;
		};
		let Some(toplevel) = win.wayland() else {
			return;
		};
		let device = wl.seat.device.borrow();
		let (Some(device), Some(manager)) = (device.as_ref(), &wl.globals.data) else {
			return;
		};
		let payload = Arc::new(pending.payload);
		let source = offer_source(manager, &wl.qh, &payload);
		if source.version() >= 3 {
			source.set_actions(dnd_actions(pending.allowed));
		}
		let icon = pending
			.image
			.as_ref()
			.and_then(|(image, grab)| icon(wl, image, *grab));
		device.start_drag(
			Some(&source),
			&toplevel.surface,
			icon.as_ref().map(|(surface, _)| surface),
			wl.seat.press_serial.get(),
		);
		*self.carried.borrow_mut() = Some(payload);
		*self.flight.borrow_mut() = Some(Flight {
			source,
			window: win.id,
			buttons: win.shared.seat.buttons.get(),
			action: Cell::new(None),
			icon,
		});
	}

	/// The drag in flight ended with `op`: its window gets the button
	/// release the drag took, then [`Event::DragEnded`].
	fn end_drag(&self, shared: &Shared, op: Option<DropOp>) {
		let Some(flight) = self.flight.borrow_mut().take() else {
			return;
		};
		self.carried.borrow_mut().take();
		flight.source.destroy();
		if let Some((surface, buffer)) = flight.icon {
			surface.destroy();
			buffer.destroy();
		}
		match shared.window(flight.window) {
			Some(win) => win.drag_ended(flight.buttons, op),
			None => shared.seat.buttons.set(0),
		}
	}

	/// Serves `mime` of `payload` into `fd` from a thread.
	fn send(payload: &Payload, mime: &str, fd: OwnedFd) {
		let Some(bytes) = payload.bytes(mime) else {
			return;
		};
		tracing::debug!(mime, bytes = bytes.len(), "serving an offer");
		let spawned = Builder::new("stencil-clipboard", Qos::User).spawn(move || {
			match write_offer(&mut File::from(fd), &bytes, WRITE_TIMEOUT) {
				// The reader took what it wanted and closed its end.
				Ok(()) => {},
				Err(err) if err.kind() == ErrorKind::BrokenPipe => {},
				Err(err) if err.kind() == ErrorKind::TimedOut => {
					tracing::warn!(bytes = bytes.len(), "another client left an offer unread");
				},
				Err(err) => {
					tracing::debug!(error = %err, bytes = bytes.len(), "cannot write an offer");
				},
			}
		});
		if let Err(err) = spawned {
			tracing::warn!(error = %err, "cannot start the clipboard thread");
		}
	}
}

/// Writes all of `bytes` into `pipe`, the descriptor a reader handed over,
/// whose flags stay as the reader set them (they belong to the file
/// description both share): when it is non-blocking and full, waits for
/// room, giving up with [`ErrorKind::TimedOut`] once the reader left it full
/// for `stall`. A reader that closed its end fails it with
/// [`ErrorKind::BrokenPipe`].
fn write_offer(pipe: &mut (impl Write + AsFd), bytes: &[u8], stall: Duration) -> io::Result<()> {
	let mut rest = bytes;
	let mut deadline = Instant::now() + stall;
	while !rest.is_empty() {
		match pipe.write(rest) {
			Ok(0) => return Err(ErrorKind::WriteZero.into()),
			Ok(n) => {
				rest = &rest[n..];
				deadline = Instant::now() + stall;
			},
			Err(err) if err.kind() == ErrorKind::Interrupted => {},
			Err(err) if err.kind() == ErrorKind::WouldBlock => {
				let left = deadline.saturating_duration_since(Instant::now());
				if left.is_zero() {
					return Err(ErrorKind::TimedOut.into());
				}
				wait_for(pipe.as_fd(), libc::POLLOUT, left);
			},
			Err(err) => return Err(err),
		}
	}
	Ok(())
}

/// Waits at most `left` for `fd` to become ready for `events` (`POLLIN`,
/// `POLLOUT`), fail or hang up; the caller's next call says which.
fn wait_for(fd: BorrowedFd<'_>, events: libc::c_short, left: Duration) {
	let mut pollfd = libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 };
	// Rounded up: a wait shorter than a millisecond would not wait at all.
	let millis = i32::try_from(left.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
	// SAFETY: one initialized entry, whose descriptor is borrowed, so open
	// for the call.
	unsafe { libc::poll(&raw mut pollfd, 1, millis) };
}

/// The media type this process's clipboard sources offer beside their
/// flavors, so the compositor's announcement tells our selection from
/// another client's ([`Data::set_selection`]).
fn owner_mime() -> String {
	format!("application/x-stencil-owner-{}", std::process::id())
}

/// A data source offering every flavor of `payload`.
fn offer_source(
	manager: &WlDataDeviceManager,
	qh: &QueueHandle<State>,
	payload: &Arc<Payload>,
) -> WlDataSource {
	let source = manager.create_data_source(qh, Arc::clone(payload));
	for (mime, _) in &payload.flavors {
		source.offer(mime.clone().into_owned());
	}
	source
}

/// An offer of another client's data (a selection's or a drag's), read
/// through a pipe.
trait Offer: Proxy {
	/// Asks its owner to write `mime` into `fd`.
	fn ask(&self, mime: String, fd: BorrowedFd<'_>);
}

impl Offer for WlDataOffer {
	fn ask(&self, mime: String, fd: BorrowedFd<'_>) {
		self.receive(mime, fd);
	}
}

impl Offer for ZwpPrimarySelectionOfferV1 {
	fn ask(&self, mime: String, fd: BorrowedFd<'_>) {
		self.receive(mime, fd);
	}
}

/// The offer's announced types and actions.
fn offered(offer: &impl Proxy) -> Option<&Offered> {
	offer.data::<Offered>()
}

/// Another client's selection `offer`, received when read
/// ([`Selection::Remote`]).
fn remote<O: Offer + Clone + Send + Sync + 'static>(conn: &Connection, offer: &O) -> Selection {
	let Some(offered) = offered(offer) else {
		return Selection::Empty;
	};
	Selection::Remote(Arc::new(Memo::new(Received {
		conn:  conn.clone(),
		offer: offer.clone(),
		mimes: offered.mimes(),
	})))
}

/// A selection offer read through pipes on whichever thread reads it: the
/// request goes out on the shared connection and the owner's bytes come
/// back through the pipe, not the event queue, so a worker can wait on
/// them while the main thread dispatches.
struct Received<O> {
	/// The connection.
	conn:  Connection,
	/// The offer.
	offer: O,
	/// Its media types when the read began.
	mimes: Vec<String>,
}

impl<O: Offer + Send + Sync> Fetch for Received<O> {
	fn offered(&self) -> Vec<String> {
		self.mimes.clone()
	}

	fn fetch(&self, mime: &str) -> Option<Vec<u8>> {
		let bytes = receive(&self.conn, &self.offer, mime);
		// A newer selection destroyed the offer on the main thread: asking
		// it did nothing and its pipe closed empty.
		if !self.offer.is_alive() {
			tracing::debug!(mime, "the selection changed while it was read");
			return None;
		}
		bytes
	}
}

/// The pipe another client writes an offer into: its read end
/// non-blocking, for [`receive`]'s deadline, and its write end blocking, as
/// a writer may expect of the descriptor it is handed.
fn offer_pipe() -> io::Result<(PipeReader, PipeWriter)> {
	let (read, write) = io::pipe()?;
	set_nonblocking(read.as_fd())?;
	Ok((read, write))
}

/// Makes reads and writes on `fd` return [`ErrorKind::WouldBlock`] instead
/// of waiting (`O_NONBLOCK`).
fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
	let fd = fd.as_raw_fd();
	// SAFETY: `fd` is borrowed, so open for the call; F_GETFL takes no
	// argument.
	let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
	// SAFETY: as above; F_SETFL takes the new status flags.
	if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

/// Reads `mime` of `offer` from its owner through a pipe, for at most
/// [`READ_TIMEOUT`].
fn receive(conn: &Connection, offer: &impl Offer, mime: &str) -> Option<Vec<u8>> {
	let (mut file, write) = match offer_pipe() {
		Ok(pipe) => pipe,
		Err(err) => {
			tracing::warn!(error = %err, "cannot create an offer pipe");
			return None;
		},
	};
	offer.ask(mime.to_owned(), write.as_fd());
	drop(write);
	if let Err(err) = conn.flush() {
		tracing::warn!(error = %err, "cannot flush the offer request");
		return None;
	}
	let deadline = Instant::now() + READ_TIMEOUT;
	let mut bytes = Vec::new();
	let mut chunk = [0u8; 8192];
	loop {
		match file.read(&mut chunk) {
			Ok(0) => {
				tracing::debug!(mime, bytes = bytes.len(), "received an offer");
				return Some(bytes);
			},
			Ok(n) => bytes.extend_from_slice(&chunk[..n]),
			Err(err) if err.kind() == ErrorKind::WouldBlock => {
				let left = deadline.saturating_duration_since(Instant::now());
				if left.is_zero() {
					tracing::warn!(mime, bytes = bytes.len(), "timed out receiving an offer");
					return None;
				}
				wait_for(file.as_fd(), libc::POLLIN, left);
			},
			Err(err) if err.kind() == ErrorKind::Interrupted => {},
			Err(err) => {
				tracing::warn!(mime, error = %err, "cannot read an offer");
				return None;
			},
		}
	}
}

/// The Wayland actions of `op`.
const fn dnd_action(op: DropOp) -> DndAction {
	match op {
		DropOp::Copy | DropOp::Link => DndAction::Copy,
		DropOp::Move => DndAction::Move,
	}
}

/// The Wayland actions of `ops` (links travel as copies: Wayland has no
/// link action).
fn dnd_actions(ops: DragOps) -> DndAction {
	let mut actions = DndAction::empty();
	if ops.contains(DropOp::Copy) || ops.contains(DropOp::Link) {
		actions |= DndAction::Copy;
	}
	if ops.contains(DropOp::Move) {
		actions |= DndAction::Move;
	}
	actions
}

/// The operations of Wayland `actions` (ask lets the target choose).
fn drag_ops(actions: DndAction) -> DragOps {
	let mut ops = DragOps::NONE;
	if actions.intersects(DndAction::Copy | DndAction::Ask) {
		ops = ops.with(DropOp::Copy);
	}
	if actions.intersects(DndAction::Move | DndAction::Ask) {
		ops = ops.with(DropOp::Move);
	}
	ops
}

/// The operation of a Wayland action.
fn drop_op(action: DndAction) -> Option<DropOp> {
	if action.contains(DndAction::Move) {
		Some(DropOp::Move)
	} else if action.intersects(DndAction::Copy | DndAction::Ask) {
		Some(DropOp::Copy)
	} else {
		None
	}
}

/// A drag icon: `image` in a shared-memory buffer on its own surface,
/// offset so the pointer holds it at `grab`.
fn icon(wl: &Conn, image: &Image, grab: DVec2) -> Option<(WlSurface, WlBuffer)> {
	let (width, height) = (image.width as i32, image.height as i32);
	let buffer = wl.shm_buffer(image.width, image.height, &image.pixels)?;
	let surface = wl.globals.compositor.create_surface(&wl.qh, 0);
	let scale = image.scale.round().max(1.0) as i32;
	surface.set_buffer_scale(scale);
	let (x, y) = (-(grab.x.round() as i32), -(grab.y.round() as i32));
	if surface.version() >= 5 {
		surface.offset(x, y);
		surface.attach(Some(&buffer), 0, 0);
	} else {
		surface.attach(Some(&buffer), x, y);
	}
	surface.damage_buffer(0, 0, width, height);
	surface.commit();
	Some((surface, buffer))
}

delegate_noop!(State: WlDataDeviceManager);
delegate_noop!(State: ZwpPrimarySelectionDeviceManagerV1);

impl Dispatch<WlDataDevice, ()> for State {
	event_created_child!(State, WlDataDevice, [
		wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, Offered::default()),
	]);

	fn event(
		state: &mut Self,
		_: &WlDataDevice,
		event: wl_data_device::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let (shared, wl) = (&state.shared, &state.wl);
		let data = &wl.data;
		match event {
			wl_data_device::Event::Enter { serial, surface, x, y, id } => {
				let win = surface.data::<u64>().and_then(|&id| shared.window(id));
				match win {
					Some(win) => data.enter(wl, &win, serial, DVec2 { x, y }, id),
					None => {
						if let Some(offer) = id {
							offer.destroy();
						}
					},
				}
			},
			wl_data_device::Event::Motion { x, y, .. } => data.motion(shared, DVec2 { x, y }),
			wl_data_device::Event::Leave => data.leave(shared),
			wl_data_device::Event::Drop => data.dropped(shared),
			wl_data_device::Event::Selection { id } => data.set_selection(id),
			_ => {},
		}
	}
}

impl Dispatch<WlDataOffer, Offered> for State {
	fn event(
		_: &mut Self,
		_: &WlDataOffer,
		event: wl_data_offer::Event,
		offered: &Offered,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			wl_data_offer::Event::Offer { mime_type } => offered.mimes.lock().push(mime_type),
			wl_data_offer::Event::SourceActions { source_actions: WEnum::Value(actions) } => {
				*offered.actions.lock() = Some(actions);
			},
			_ => {},
		}
	}
}

impl Dispatch<WlDataSource, Arc<Payload>> for State {
	fn event(
		state: &mut Self,
		source: &WlDataSource,
		event: wl_data_source::Event,
		payload: &Arc<Payload>,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let shared = &state.shared;
		let data = &state.wl.data;
		let in_flight = data
			.flight
			.borrow()
			.as_ref()
			.is_some_and(|f| &f.source == source);
		match event {
			wl_data_source::Event::Send { mime_type, fd } => Data::send(payload, &mime_type, fd),
			wl_data_source::Event::Action { dnd_action: WEnum::Value(action) } if in_flight => {
				if let Some(flight) = data.flight.borrow().as_ref() {
					flight.action.set(drop_op(action));
				}
			},
			wl_data_source::Event::DndFinished if in_flight => {
				let op = data.flight.borrow().as_ref().and_then(|f| f.action.get());
				data.end_drag(shared, op);
			},
			wl_data_source::Event::Cancelled => {
				if in_flight {
					data.end_drag(shared, None);
					return;
				}
				data.own.borrow_mut().take_if(|(s, _)| s == source);
				source.destroy();
			},
			_ => {},
		}
	}
}

impl Dispatch<ZwpPrimarySelectionDeviceV1, ()> for State {
	event_created_child!(State, ZwpPrimarySelectionDeviceV1, [
		zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE =>
			(ZwpPrimarySelectionOfferV1, Offered::default()),
	]);

	fn event(
		state: &mut Self,
		_: &ZwpPrimarySelectionDeviceV1,
		event: zwp_primary_selection_device_v1::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let zwp_primary_selection_device_v1::Event::Selection { id } = event {
			state.wl.data.set_primary_offer(id);
		}
	}
}

impl Dispatch<ZwpPrimarySelectionOfferV1, Offered> for State {
	fn event(
		_: &mut Self,
		_: &ZwpPrimarySelectionOfferV1,
		event: zwp_primary_selection_offer_v1::Event,
		offered: &Offered,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event {
			offered.mimes.lock().push(mime_type);
		}
	}
}

impl Dispatch<ZwpPrimarySelectionSourceV1, Arc<Payload>> for State {
	fn event(
		state: &mut Self,
		source: &ZwpPrimarySelectionSourceV1,
		event: zwp_primary_selection_source_v1::Event,
		payload: &Arc<Payload>,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			zwp_primary_selection_source_v1::Event::Send { mime_type, fd } => {
				Data::send(payload, &mime_type, fd);
			},
			zwp_primary_selection_source_v1::Event::Cancelled => {
				state
					.wl
					.data
					.own_primary
					.borrow_mut()
					.take_if(|(s, _)| s == source);
				source.destroy();
			},
			_ => {},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn asking_sources_allow_both_copy_and_move() {
		let ops = drag_ops(DndAction::Ask);
		assert!(ops.contains(DropOp::Copy) && ops.contains(DropOp::Move));
		assert_eq!(drag_ops(DndAction::empty()), DragOps::NONE);
		assert_eq!(dnd_actions(DragOps::LINK), DndAction::Copy, "links travel as copies");
	}

	/// Whether `fd`'s status flags make it non-blocking.
	fn nonblocking(fd: BorrowedFd<'_>) -> bool {
		// SAFETY: `fd` is borrowed, so open for the call; F_GETFL takes no
		// argument.
		let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
		assert!(flags >= 0, "F_GETFL: {}", io::Error::last_os_error());
		flags & libc::O_NONBLOCK != 0
	}

	/// The owner of an offer gets a blocking write end, so a writer that
	/// expects one does not stop at a full pipe; only the reading side
	/// waits with a deadline.
	#[test]
	fn offers_are_asked_into_a_blocking_write_end() {
		let (read, write) = offer_pipe().expect("pipe");
		assert!(!nonblocking(write.as_fd()), "the owner's end blocks");
		assert!(nonblocking(read.as_fd()), "the reading end does not");
	}

	/// An offer several times a pipe's capacity reaches a reader that drains
	/// slowly, whole, through a descriptor the reader made non-blocking.
	#[test]
	fn an_offer_reaches_a_slow_reader_whole() {
		let (mut read, mut write) = io::pipe().expect("pipe");
		set_nonblocking(write.as_fd()).expect("non-blocking");
		let offer: Vec<u8> = (0..1u32 << 20).map(|i| (i % 251) as u8).collect();
		let reader = Builder::new("test-offer-reader", Qos::User)
			.spawn(move || {
				let mut got = Vec::new();
				let mut chunk = [0u8; 16 * 1024];
				loop {
					match read.read(&mut chunk) {
						Ok(0) => break got,
						Ok(n) => got.extend_from_slice(&chunk[..n]),
						Err(err) if err.kind() == ErrorKind::Interrupted => {},
						Err(err) => panic!("reading the offer: {err}"),
					}
					std::thread::sleep(Duration::from_millis(1));
				}
			})
			.expect("spawn");
		write_offer(&mut write, &offer, Duration::from_secs(5)).expect("written whole");
		drop(write);
		let got = reader.join().expect("reader");
		assert_eq!(got.len(), offer.len());
		assert!(got == offer, "the bytes arrive as offered");
	}

	/// A reader that never reads holds the writer only until its deadline.
	#[test]
	fn an_offer_nobody_reads_is_given_up() {
		let (_read, mut write) = io::pipe().expect("pipe");
		set_nonblocking(write.as_fd()).expect("non-blocking");
		let stall = Duration::from_millis(100);
		let start = Instant::now();
		let error = write_offer(&mut write, &vec![7; 1 << 20], stall).expect_err("never read");
		assert_eq!(error.kind(), ErrorKind::TimedOut);
		let waited = start.elapsed();
		assert!(waited >= stall && waited < Duration::from_secs(5), "waited {waited:?}");
	}
}
