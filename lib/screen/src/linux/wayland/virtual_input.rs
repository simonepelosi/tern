//! Input through the compositor itself, where the desktop portal shares the
//! screen but has no `RemoteDesktop` (Hyprland, wlroots compositors, niri):
//! `zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1` on a Wayland
//! connection of the session's own.
//!
//! The pointer is bound to the output the portal shares, so positions on the
//! frame need no layout arithmetic. Keys go by evdev code through a virtual
//! keyboard with the host's own keymap, so the host's layout decides what they
//! type; compositors take a virtual keyboard's modifiers as it reports them, so
//! the keymap's state follows the keys here. Text goes through a second virtual
//! keyboard whose keymap is made of the characters to type.

use std::{
	ffi::{CStr, CString},
	fs::File,
	io::{self, ErrorKind, Read as _, Seek as _, Write as _},
	os::{
		fd::{AsFd as _, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd},
		unix::net::UnixStream,
	},
	path::{Path, PathBuf},
	ptr::{self, NonNull},
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use wayland_client::{
	Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
	protocol::{
		wl_callback::{self, WlCallback},
		wl_keyboard::{self, KeymapFormat, WlKeyboard},
		wl_output::{self, WlOutput},
		wl_pointer::{Axis, AxisSource, ButtonState},
		wl_registry::{self, WlRegistry},
		wl_seat::{self, Capability, WlSeat},
	},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
	zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
	zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
	zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
	zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};
use xkbcommon_dl::{
	XkbCommon, keysyms, xkb_context, xkb_context_flags, xkb_key_direction, xkb_keymap,
	xkb_keymap_compile_flags, xkb_keymap_format, xkb_rule_names, xkb_state, xkb_state_component,
	xkbcommon_option,
};

use super::{AXIS_VERTICAL, evdev_button, keysym, portal::Stream};
use crate::{Button, Failure, FailureKind, keys::Code, proto::SessionEnv};

/// The longest the compositor may take to answer or to take input.
#[cfg(not(test))]
const TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(test)]
const TIMEOUT: Duration = Duration::from_millis(100);

/// Offset of xkb key codes over evdev codes.
const EVDEV_OFFSET: u32 = 8;

/// What one wheel notch scrolls, as libinput reports it.
const NOTCH: f64 = 15.0;
/// Most notches one scroll sends per axis.
const MAX_NOTCHES: u32 = 64;

/// `Return`.
const RETURN: i32 = 0xff0d;
/// `Tab`.
const TAB: i32 = 0xff09;

/// The evdev codes text is typed on: the character keys of the main block.
/// Applications that look at the position too must not take one for Escape or
/// a function key.
const TEXT_CODES: [u32; 46] = [
	2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 30, 31,
	32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52,
];
/// The evdev code of Enter.
const ENTER_CODE: u32 = 28;
/// The evdev code of Tab.
const TAB_CODE: u32 = 15;

/// A virtual pointer and keyboards in the compositor of a graphical session.
pub struct Input {
	/// The connection, this session's own.
	conn:     Connection,
	/// Its events.
	queue:    EventQueue<State>,
	/// What the compositor said.
	state:    State,
	/// The pointer, on the shared output.
	pointer:  ZwlrVirtualPointerV1,
	/// The keyboard keys go through.
	keyboard: ZwpVirtualKeyboardV1,
	/// Its keymap, whose state follows its keys.
	keymap:   Keymap,
	/// The evdev codes held on it.
	held:     Vec<u32>,
	/// The keyboard text goes through.
	typist:   ZwpVirtualKeyboardV1,
	/// The keysyms its keymap types, in the order of [`TEXT_CODES`].
	typed:    Vec<i32>,
	/// Event times count from here.
	start:    Instant,
}

impl std::fmt::Debug for Input {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Input").finish_non_exhaustive()
	}
}

impl Input {
	/// Input into the output of `env`'s compositor that `stream` shares.
	///
	/// # Errors
	///
	/// [`FailureKind::InputPermission`] when it shares something else (a window,
	/// a region) or the compositor takes no virtual input.
	pub fn connect(env: &SessionEnv, stream: &Stream) -> Result<Self, Failure> {
		let compositors = compositors(env);
		let alone = compositors.len() == 1;
		let mut refused = super::view_only();
		for (path, socket) in compositors {
			match Self::open(&path, socket, stream, alone) {
				Ok(input) => return Ok(input),
				Err(Refused::NotAMonitor) => {
					refused = Failure::new(
						FailureKind::InputPermission,
						stencil_i18n::tr!("portal.monitor_only"),
					);
				},
				Err(Refused::Unsupported(error)) => {
					tracing::debug!(%error, path = %path.display(), "no virtual input in the compositor");
				},
			}
		}
		Err(refused)
	}

	/// [`Input::connect`] to the compositor at `path`, which `socket` reaches;
	/// not `alone`, it is the portal's only if it has the output `stream`
	/// names.
	fn open(path: &Path, socket: UnixStream, stream: &Stream, alone: bool) -> Result<Self, Refused> {
		let conn = Connection::from_socket(socket).map_err(io::Error::other)?;
		let mut queue = conn.new_event_queue::<State>();
		let qh = queue.handle();
		let registry = conn.display().get_registry(&qh, ());
		let mut state = State::default();
		sync(&conn, &mut queue, &mut state)?;
		let pointers: ZwlrVirtualPointerManagerV1 = state.bind(&registry, &qh, 2, 2)?;
		let keyboards: ZwpVirtualKeyboardManagerV1 = state.bind(&registry, &qh, 1, 1)?;
		let seat: WlSeat = state.bind(&registry, &qh, 1, 7)?;
		// Nothing shows a compositor without virtual input a whole monitor would
		// change that, nor a portal that doesn't say what it shares.
		match stream.is_monitor() {
			Some(true) => {},
			Some(false) => return Err(Refused::NotAMonitor),
			None => return Err(io::Error::other("the portal does not say what it shares").into()),
		}
		for global in &state.globals {
			if global.interface == WlOutput::interface().name {
				let version = global.version.min(4);
				let output = registry.bind(global.name, version, &qh, state.places.len());
				state.outputs.push(output);
				state.places.push(Place::default());
			}
		}
		sync(&conn, &mut queue, &mut state)?;

		let output = shared_output(&state.places, stream, alone)
			.ok_or_else(|| io::Error::new(ErrorKind::NotFound, "the shared output is not here"))?;
		let pointer = pointers.create_virtual_pointer_with_output(
			Some(&seat),
			Some(&state.outputs[output]),
			&qh,
			(),
		);

		// Read once: later ones may be the virtual keyboards' own.
		if state.has_keyboard {
			let keyboard = seat.get_keyboard(&qh, ());
			sync(&conn, &mut queue, &mut state)?;
			if keyboard.version() >= 3 {
				keyboard.release();
			}
		}
		let keymap = host_keymap(path, state.keymap.take())
			.ok_or_else(|| io::Error::other("cannot compile the keymap"))?;
		let keyboard = keyboards.create_virtual_keyboard(&seat, &qh, ());
		send_keymap(&keyboard, &keymap.text()?)?;
		let typist = keyboards.create_virtual_keyboard(&seat, &qh, ());

		let mut input = Self {
			conn,
			queue,
			state,
			pointer,
			keyboard,
			keymap,
			held: Vec::new(),
			typist,
			typed: Vec::new(),
			start: Instant::now(),
		};
		// A compositor that refuses (its security context) says so here.
		sync(&input.conn, &mut input.queue, &mut input.state)?;
		Ok(input)
	}

	/// Moves the pointer to (`x`, `y`) of a `frame` that shows the whole
	/// output.
	pub fn motion(&mut self, x: f32, y: f32, frame: (u32, u32)) -> Result<(), Failure> {
		let on = |at: f32, size: u32| at.clamp(0.0, size.saturating_sub(1) as f32).round() as u32;
		let (width, height) = frame;
		self
			.pointer
			.motion_absolute(self.time(), on(x, width), on(y, height), width, height);
		self.pointer.frame();
		self.send()
	}

	/// Presses or releases `button`.
	pub fn button(&mut self, button: Button, down: bool) -> Result<(), Failure> {
		let state = if down {
			ButtonState::Pressed
		} else {
			ButtonState::Released
		};
		self
			.pointer
			.button(self.time(), evdev_button(button) as u32, state);
		self.pointer.frame();
		self.send()
	}

	/// Scrolls `steps` wheel notches along each portal axis, one event each as
	/// a wheel sends them: applications may count events, not notches.
	pub fn notches(&mut self, steps: impl IntoIterator<Item = (u32, i32)>) -> Result<(), Failure> {
		for (axis, steps) in steps {
			let axis = if axis == AXIS_VERTICAL {
				Axis::VerticalScroll
			} else {
				Axis::HorizontalScroll
			};
			let notch = steps.signum();
			for _ in 0..steps.unsigned_abs().min(MAX_NOTCHES) {
				self
					.pointer
					.axis_discrete(self.time(), axis, f64::from(notch) * NOTCH, notch);
				// Compositors give the source to the axis last named.
				self.pointer.axis_source(AxisSource::Wheel);
				self.pointer.frame();
			}
		}
		self.send()
	}

	/// Scrolls by (`dx`, `dy`) logical px.
	pub fn scroll(&mut self, dx: f64, dy: f64) -> Result<(), Failure> {
		for (axis, delta) in [(Axis::VerticalScroll, dy), (Axis::HorizontalScroll, dx)] {
			if delta != 0.0 {
				self.pointer.axis(self.time(), axis, delta);
				// Continuous scrolls need no stop: nothing coasts after them.
				self.pointer.axis_source(AxisSource::Continuous);
			}
		}
		self.pointer.frame();
		self.send()
	}

	/// Presses or releases the key at `code`; a press of a key already held is
	/// a repeat, which applications make themselves.
	pub fn key(&mut self, code: Code, down: bool) -> Result<(), Failure> {
		let Some(code) = code.evdev().map(u32::from) else {
			return Ok(());
		};
		let held = self.held.iter().position(|&held| held == code);
		match (held, down) {
			(None, true) => self.held.push(code),
			(Some(at), false) => {
				self.held.swap_remove(at);
			},
			_ => return Ok(()),
		}
		self.keyboard.key(self.time(), code, u32::from(down));
		if let Some([depressed, latched, locked, group]) = self.keymap.follow(code, down) {
			self.keyboard.modifiers(depressed, latched, locked, group);
		}
		self.send()
	}

	/// Types `text` as is, whatever the host's layout.
	pub fn text(&mut self, text: &str) -> Result<(), Failure> {
		let mut rest = text.chars().filter_map(keysym).peekable();
		while rest.peek().is_some() {
			// As much as one keymap can type.
			let (mut run, mut distinct) = (Vec::new(), self.typed.clone());
			while let Some(&sym) = rest.peek() {
				if !matches!(sym, RETURN | TAB) && !distinct.contains(&sym) {
					if distinct.len() == TEXT_CODES.len() {
						if !run.is_empty() {
							break;
						}
						distinct.clear();
					}
					distinct.push(sym);
				}
				run.push(sym);
				rest.next();
			}
			if self.typed != distinct || self.typed.is_empty() {
				send_keymap(&self.typist, &text_keymap(&distinct)).map_err(|e| failed(&e))?;
				self.typed = distinct;
			}
			for sym in run {
				let code = match sym {
					RETURN => ENTER_CODE,
					TAB => TAB_CODE,
					sym => match self.typed.iter().position(|&typed| typed == sym) {
						Some(at) => TEXT_CODES[at],
						None => continue,
					},
				};
				self.typist.key(self.time(), code, 1);
				self.typist.key(self.time(), code, 0);
			}
			self.send()?;
		}
		Ok(())
	}

	/// The time of an event sent now, in ms.
	fn time(&self) -> u32 {
		self.start.elapsed().as_millis() as u32
	}

	/// Sends what was asked, after reading what the compositor sent meanwhile
	/// (nothing else reads this connection).
	fn send(&mut self) -> Result<(), Failure> {
		let sent = (|| {
			if let Some(guard) = self.queue.prepare_read() {
				ready(guard.read().map(drop))?;
			}
			self
				.queue
				.dispatch_pending(&mut self.state)
				.map_err(io::Error::other)?;
			flush(&self.conn, Instant::now() + TIMEOUT)
		})();
		sent.map_err(|e| failed(&e))
	}
}

impl Drop for Input {
	fn drop(&mut self) {
		self.pointer.destroy();
		self.keyboard.destroy();
		self.typist.destroy();
		let _ = self.conn.flush();
	}
}

/// Input could not be sent.
fn failed(error: &io::Error) -> Failure {
	Failure::new(
		FailureKind::Other,
		stencil_i18n::tr!("portal.send_input", error = stencil_i18n::Arg::display(error)),
	)
}

/// Why a compositor takes no input for a stream.
#[derive(Debug)]
enum Refused {
	/// It could, but the stream shows no whole monitor.
	NotAMonitor,
	/// It cannot, or is not the one sharing.
	Unsupported(io::Error),
}

impl From<io::Error> for Refused {
	fn from(error: io::Error) -> Self {
		Self::Unsupported(error)
	}
}

/// The compositors the graphical session `env` names may be in: its
/// `WAYLAND_DISPLAY`, else every one listening in its runtime directory.
fn compositors(env: &SessionEnv) -> Vec<(PathBuf, UnixStream)> {
	let dir = crate::linux::runtime_dir(env);
	match env.get("WAYLAND_DISPLAY") {
		// An absolute path stands on its own.
		Some(name) => {
			let path = dir.join(name);
			let socket = UnixStream::connect(&path).ok();
			socket.map(|socket| (path, socket)).into_iter().collect()
		},
		None => super::compositors_in(&dir).collect(),
	}
}

/// The host's layout, from the keymap `sent` by the compositor at `path`.
///
/// The compositor sends the keymap of the keyboard used last, which may be one
/// that only types text (another session's, `wtype`'s) and has no Shift. The
/// last layout read there stands in for it, else the system's default one.
fn host_keymap(path: &Path, sent: Option<CString>) -> Option<Keymap> {
	/// The last layout read, and where.
	static LAST: Mutex<Option<(PathBuf, CString)>> = Mutex::new(None);

	let mut last = LAST.lock();
	if let Some(text) = sent
		&& let Some(keymap) = Keymap::new(Some(&text))
		&& keymap.has_shift()
	{
		*last = Some((path.to_owned(), text));
		return Some(keymap);
	}
	let known = last.as_ref().filter(|(at, _)| at == path);
	if known.is_none() {
		tracing::warn!("the compositor sent no layout: typing with the system's default one");
	}
	Keymap::new(known.map(|(_, text)| text.as_c_str()))
}

/// Which output of the compositor one is.
#[derive(Default)]
struct Place {
	/// Its connector's name (`DP-1`), from compositors that say.
	name:     Option<String>,
	/// Its place in the compositor's logical coordinates.
	position: (i32, i32),
}

/// Which of the outputs at `places` `stream` shares: the one it names, else the
/// one where it is; the only one there is needs neither. Unless the compositor
/// is `alone`, only the name tells: others have outputs in the same places.
fn shared_output(places: &[Place], stream: &Stream, alone: bool) -> Option<usize> {
	let named = stream.output.as_deref().and_then(|name| {
		places
			.iter()
			.position(|place| place.name.as_deref() == Some(name))
	});
	if named.is_some() || !alone {
		return named;
	}
	match (stream.position, places) {
		(Some(at), _) => places.iter().position(|place| place.position == at),
		(None, [_]) => Some(0),
		(None, _) => None,
	}
}

/// What the compositor offers.
struct Global {
	/// Its number.
	name:      u32,
	/// Its interface.
	interface: String,
	/// The interface's version.
	version:   u32,
}

/// What the compositor tells the connection.
#[derive(Default)]
struct State {
	/// What it offers.
	globals:      Vec<Global>,
	/// Its outputs.
	outputs:      Vec<WlOutput>,
	/// Which each of them is.
	places:       Vec<Place>,
	/// The seat has a keyboard.
	has_keyboard: bool,
	/// That keyboard's keymap.
	keymap:       Option<CString>,
	/// The [`sync`] waited for is done.
	synced:       bool,
}

impl State {
	/// Binds the compositor's `I`, at least version `oldest` and at most
	/// `newest`.
	fn bind<I>(
		&self,
		registry: &WlRegistry,
		qh: &QueueHandle<Self>,
		oldest: u32,
		newest: u32,
	) -> io::Result<I>
	where
		I: Proxy + 'static,
		Self: Dispatch<I, ()>,
	{
		let name = I::interface().name;
		let global = self
			.globals
			.iter()
			.find(|global| global.interface == name && global.version >= oldest)
			.ok_or_else(|| io::Error::new(ErrorKind::Unsupported, name))?;
		Ok(registry.bind(global.name, global.version.min(newest), qh, ()))
	}
}

impl Dispatch<WlRegistry, ()> for State {
	fn event(
		state: &mut Self,
		_: &WlRegistry,
		event: wl_registry::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_registry::Event::Global { name, interface, version } = event {
			state.globals.push(Global { name, interface, version });
		}
	}
}

impl Dispatch<WlCallback, ()> for State {
	fn event(
		state: &mut Self,
		_: &WlCallback,
		_: wl_callback::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		state.synced = true;
	}
}

impl Dispatch<WlOutput, usize> for State {
	fn event(
		state: &mut Self,
		_: &WlOutput,
		event: wl_output::Event,
		&index: &usize,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let Some(place) = state.places.get_mut(index) else {
			return;
		};
		match event {
			wl_output::Event::Geometry { x, y, .. } => place.position = (x, y),
			wl_output::Event::Name { name } => place.name = Some(name),
			_ => {},
		}
	}
}

impl Dispatch<WlSeat, ()> for State {
	fn event(
		state: &mut Self,
		_: &WlSeat,
		event: wl_seat::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(capabilities) } = event {
			state.has_keyboard = capabilities.contains(Capability::Keyboard);
		}
	}
}

impl Dispatch<WlKeyboard, ()> for State {
	fn event(
		state: &mut Self,
		_: &WlKeyboard,
		event: wl_keyboard::Event,
		(): &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_keyboard::Event::Keymap { format: WEnum::Value(KeymapFormat::XkbV1), fd, size } =
			event
		{
			state.keymap = read_keymap(fd, size)
				.inspect_err(|error| tracing::debug!(%error, "cannot read the host's keymap"))
				.ok();
		}
	}
}

delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);

/// Waits until the compositor has handled every request so far, at most
/// [`TIMEOUT`]: a compositor that hangs must not keep the session from ending.
fn sync(conn: &Connection, queue: &mut EventQueue<State>, state: &mut State) -> io::Result<()> {
	let deadline = Instant::now() + TIMEOUT;
	state.synced = false;
	conn.display().sync(&queue.handle(), ());
	loop {
		queue.dispatch_pending(state).map_err(io::Error::other)?;
		if state.synced {
			return Ok(());
		}
		flush(conn, deadline)?;
		if let Some(guard) = queue.prepare_read() {
			wait(guard.connection_fd(), libc::POLLIN, deadline)?;
			ready(guard.read().map(drop))?;
		}
	}
}

/// Sends the requests made so far, waiting until `deadline` for room.
fn flush(conn: &Connection, deadline: Instant) -> io::Result<()> {
	loop {
		match conn.flush() {
			Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
				wait(conn.as_fd(), libc::POLLOUT, deadline)?;
			},
			flushed => return flushed.map_err(io::Error::other),
		}
	}
}

/// `read`'s outcome, nothing to read being none.
fn ready(read: Result<(), wayland_client::backend::WaylandError>) -> io::Result<()> {
	match read {
		Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
			Ok(())
		},
		read => read.map_err(io::Error::other),
	}
}

/// Waits until `fd` is ready for `events`, at most until `deadline`.
fn wait(fd: BorrowedFd<'_>, events: libc::c_short, deadline: Instant) -> io::Result<()> {
	loop {
		let left = deadline.saturating_duration_since(Instant::now());
		let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 };
		// SAFETY: `poll` is one live, writable `pollfd`.
		match unsafe { libc::poll(&raw mut poll, 1, left.as_millis() as libc::c_int) } {
			0 => return Err(ErrorKind::TimedOut.into()),
			1.. => return Ok(()),
			_ => {
				let error = io::Error::last_os_error();
				if error.kind() != ErrorKind::Interrupted {
					return Err(error);
				}
			},
		}
	}
}

/// The keymap text in `fd` (`size` bytes, NUL included).
fn read_keymap(fd: OwnedFd, size: u32) -> io::Result<CString> {
	let mut file = File::from(fd);
	// The descriptor's offset is shared with whoever else got it.
	file.rewind()?;
	let mut text = Vec::with_capacity(size as usize);
	file.take(u64::from(size)).read_to_end(&mut text)?;
	text.truncate(text.iter().position(|&b| b == 0).unwrap_or(text.len()));
	CString::new(text).map_err(io::Error::other)
}

/// Gives `keyboard` the keymap `text`.
fn send_keymap(keyboard: &ZwpVirtualKeyboardV1, text: &CStr) -> io::Result<()> {
	// SAFETY: the name is NUL-terminated; the call has no other preconditions.
	let fd = unsafe { libc::memfd_create(c"stencil-keymap".as_ptr(), libc::MFD_CLOEXEC) };
	if fd < 0 {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: `fd` was just created and is owned by nothing else.
	let mut file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
	let text = text.to_bytes_with_nul();
	file.write_all(text)?;
	keyboard.keymap(KeymapFormat::XkbV1.into(), file.as_fd(), text.len() as u32);
	Ok(())
}

/// A keymap typing `keysyms`, each on the key [`TEXT_CODES`] has for it, with
/// Enter and Tab in their places.
fn text_keymap(keysyms: &[i32]) -> CString {
	use std::fmt::Write as _;

	let (mut codes, mut symbols) = (String::new(), String::new());
	let keys = TEXT_CODES.into_iter().zip(keysyms.iter().copied());
	for (code, sym) in keys.chain([(ENTER_CODE, RETURN), (TAB_CODE, TAB)]) {
		let _ = write!(codes, "<K{code}> = {};", code + EVDEV_OFFSET);
		let _ = write!(symbols, "key <K{code}> {{ [ {sym:#x} ] }};");
	}
	let text = format!(
		"xkb_keymap {{\nxkb_keycodes \"text\" {{ minimum = 8; maximum = 255; {codes} }};\nxkb_types \
		 \"text\" {{ include \"complete\" }};\nxkb_compatibility \"text\" {{ include \"complete\" \
		 }};\nxkb_symbols \"text\" {{ {symbols} }};\n}};\n"
	);
	CString::new(text).expect("no NUL in it")
}

/// A keymap compiled by libxkbcommon, and its modifier and layout state.
struct Keymap {
	/// The library.
	lib:     &'static XkbCommon,
	/// The context it was compiled in.
	context: NonNull<xkb_context>,
	/// The keymap.
	map:     NonNull<xkb_keymap>,
	/// Its state.
	state:   NonNull<xkb_state>,
	/// The modifiers (held, latched, locked) and layout last reported.
	last:    [u32; 4],
}

// SAFETY: the objects are this value's alone, and libxkbcommon ties none to a
// thread.
unsafe impl Send for Keymap {}

impl Keymap {
	/// Compiles `text`, else (a seat without a keyboard) the system's default
	/// layout; `None` without libxkbcommon or for a keymap it rejects.
	fn new(text: Option<&CStr>) -> Option<Self> {
		let lib = xkbcommon_option()?;
		// SAFETY: plain constructor.
		let context =
			NonNull::new(unsafe { (lib.xkb_context_new)(xkb_context_flags::XKB_CONTEXT_NO_FLAGS) })?;
		let flags = xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS;
		let keymap = NonNull::new(if let Some(text) = text {
			let format = xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1;
			// SAFETY: `context` is live and `text` NUL-terminated.
			unsafe { (lib.xkb_keymap_new_from_string)(context.as_ptr(), text.as_ptr(), format, flags) }
		} else {
			let names = xkb_rule_names {
				rules:   ptr::null(),
				model:   ptr::null(),
				layout:  ptr::null(),
				variant: ptr::null(),
				options: ptr::null(),
			};
			// SAFETY: `context` is live; null names stand for the defaults.
			unsafe { (lib.xkb_keymap_new_from_names)(context.as_ptr(), &raw const names, flags) }
		});
		// SAFETY: `keymap` is live.
		let state =
			keymap.and_then(|keymap| NonNull::new(unsafe { (lib.xkb_state_new)(keymap.as_ptr()) }));
		if let (Some(keymap), Some(state)) = (keymap, state) {
			return Some(Self { lib, context, map: keymap, state, last: [0; 4] });
		}
		// SAFETY: created above, released once.
		unsafe {
			if let Some(keymap) = keymap {
				(lib.xkb_keymap_unref)(keymap.as_ptr());
			}
			(lib.xkb_context_unref)(context.as_ptr());
		}
		None
	}

	/// Whether some key is Shift, as in every layout for people.
	fn has_shift(&self) -> bool {
		// SAFETY: `map` and `state` are live; any code is accepted.
		unsafe {
			let (first, last) = (
				(self.lib.xkb_keymap_min_keycode)(self.map.as_ptr()),
				(self.lib.xkb_keymap_max_keycode)(self.map.as_ptr()),
			);
			(first..=last).any(|code| {
				let sym = (self.lib.xkb_state_key_get_one_sym)(self.state.as_ptr(), code);
				matches!(sym, keysyms::Shift_L | keysyms::Shift_R)
			})
		}
	}

	/// The keymap as text.
	fn text(&self) -> io::Result<CString> {
		let format = xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1;
		// SAFETY: `map` is live.
		let text = unsafe { (self.lib.xkb_keymap_get_as_string)(self.map.as_ptr(), format) };
		if text.is_null() {
			return Err(io::Error::other("cannot write the keymap"));
		}
		// SAFETY: a NUL-terminated string of the caller's, freed once below.
		let copy = unsafe { CStr::from_ptr(text) }.to_owned();
		// SAFETY: allocated by libxkbcommon with `malloc`.
		unsafe { libc::free(text.cast_mut().cast()) };
		Ok(copy)
	}

	/// Follows evdev key `code` going down or up: the modifiers (held,
	/// latched, locked) and layout, when that changed them.
	fn follow(&mut self, code: u32, down: bool) -> Option<[u32; 4]> {
		let direction = if down {
			xkb_key_direction::XKB_KEY_DOWN
		} else {
			xkb_key_direction::XKB_KEY_UP
		};
		let state = self.state.as_ptr();
		// SAFETY: `state` is live; any code is accepted.
		let now = unsafe {
			(self.lib.xkb_state_update_key)(state, code + EVDEV_OFFSET, direction);
			let mods = &self.lib.xkb_state_serialize_mods;
			[
				mods(state, xkb_state_component::XKB_STATE_MODS_DEPRESSED),
				mods(state, xkb_state_component::XKB_STATE_MODS_LATCHED),
				mods(state, xkb_state_component::XKB_STATE_MODS_LOCKED),
				(self.lib.xkb_state_serialize_layout)(
					state,
					xkb_state_component::XKB_STATE_LAYOUT_EFFECTIVE,
				),
			]
		};
		(std::mem::replace(&mut self.last, now) != now).then_some(now)
	}
}

impl Drop for Keymap {
	fn drop(&mut self) {
		// SAFETY: all three are live and released once.
		unsafe {
			(self.lib.xkb_state_unref)(self.state.as_ptr());
			(self.lib.xkb_keymap_unref)(self.map.as_ptr());
			(self.lib.xkb_context_unref)(self.context.as_ptr());
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// What evdev key `code` types in `keymap` now.
	fn types(keymap: &Keymap, code: u32) -> Option<char> {
		// SAFETY: the state is live; any code is accepted.
		let ch = unsafe {
			(keymap.lib.xkb_state_key_get_utf32)(keymap.state.as_ptr(), code + EVDEV_OFFSET)
		};
		char::from_u32(ch).filter(|&ch| ch != '\0')
	}

	#[test]
	fn text_types_its_own_characters_whatever_is_locked() {
		let text = "aẮ€😀";
		let syms: Vec<_> = text.chars().filter_map(keysym).collect();
		let mut keymap = Keymap::new(Some(&text_keymap(&syms))).expect("a keymap libxkbcommon takes");
		let typed = |keymap: &Keymap| {
			TEXT_CODES
				.iter()
				.map_while(|&code| types(keymap, code))
				.collect::<String>()
		};
		assert_eq!(typed(&keymap), text);
		assert_eq!(types(&keymap, ENTER_CODE), Some('\r'));
		assert_eq!(types(&keymap, TAB_CODE), Some('\t'));
		// Caps Lock is no key of it: nothing changes case.
		assert_eq!(keymap.follow(58, true), None);
		assert_eq!(typed(&keymap), text);
	}

	#[test]
	fn modifiers_follow_the_keys_and_are_told_when_they_change() {
		let source = c"xkb_keymap {
			xkb_keycodes { include \"evdev\" };
			xkb_types { include \"complete\" };
			xkb_compatibility { include \"complete\" };
			xkb_symbols { include \"pc+us+inet(evdev)\" };
		};";
		let mut keymap = Keymap::new(Some(source)).expect("the US layout");
		let (shift, caps_lock, a) = (42, 58, 30);
		assert_eq!(keymap.follow(a, true), None, "a letter changes no modifier");
		assert_eq!(keymap.follow(a, false), None);
		assert_eq!(keymap.follow(shift, true), Some([1, 0, 0, 0]), "Shift is held");
		assert_eq!(types(&keymap, a), Some('A'));
		assert_eq!(keymap.follow(shift, false), Some([0; 4]));
		keymap.follow(caps_lock, true);
		assert_eq!(keymap.follow(caps_lock, false), Some([0, 0, 2, 0]), "Caps Lock stays locked");
		// The keymap the compositor gets is the one followed here.
		let copy = Keymap::new(Some(&keymap.text().expect("its text"))).expect("compiles again");
		assert_eq!(types(&copy, a), Some('a'));
	}

	#[test]
	fn the_pointer_goes_to_the_output_shared() {
		let place = |name: Option<&str>, position| Place { name: name.map(str::to_owned), position };
		let stream = |output: Option<&str>, position| Stream {
			output: output.map(str::to_owned),
			position,
			..Stream::default()
		};
		let shared = |places: &[Place], stream: &Stream| shared_output(places, stream, true);
		let two = [place(Some("eDP-1"), (0, 0)), place(Some("DP-2"), (1920, 0))];
		assert_eq!(shared(&two, &stream(Some("DP-2"), Some((1920, 0)))), Some(1));
		// A portal that names it otherwise, or not at all.
		assert_eq!(shared(&two, &stream(Some("7"), Some((1920, 0)))), Some(1));
		assert_eq!(shared(&two, &stream(None, Some((0, 0)))), Some(0));
		// Never a guess between two.
		assert_eq!(shared(&two, &stream(None, None)), None);
		assert_eq!(shared(&two, &stream(None, Some((5, 5)))), None);
		assert_eq!(shared(&two[..1], &stream(None, None)), Some(0));
		// Another compositor's only output may well be in the same place.
		let nested = [place(Some("WL-1"), (0, 0))];
		let monitor = stream(Some("eDP-1"), Some((0, 0)));
		assert_eq!(shared_output(&nested, &monitor, false), None);
		assert_eq!(shared_output(&two, &monitor, false), Some(0));
	}

	#[test]
	fn a_text_keyboard_is_not_taken_for_the_hosts_layout() {
		let german = c"xkb_keymap {
			xkb_keycodes { include \"evdev\" };
			xkb_types { include \"complete\" };
			xkb_compatibility { include \"complete\" };
			xkb_symbols { include \"pc+de+inet(evdev)\" };
		};";
		let text = || Some(text_keymap(&[0x61, 0x62]));
		// Where Z is on the US layout.
		let types_there = |path: &str, sent| {
			let keymap = host_keymap(Path::new(path), sent).expect("a keymap");
			types(&keymap, 44)
		};
		assert_eq!(types_there("/run/wayland-1", Some(german.to_owned())), Some('y'));
		assert_eq!(types_there("/run/wayland-1", text()), Some('y'), "the layout known there");
		assert_eq!(types_there("/run/wayland-1", None), Some('y'));
		assert_ne!(types_there("/run/wayland-2", text()), None, "a layout, not two letters");
	}

	#[test]
	fn a_compositor_that_never_answers_is_given_up() {
		let dir = std::env::temp_dir().join(format!("stencil-screen-hung-{}", std::process::id()));
		std::fs::create_dir_all(&dir).expect("runtime directory");
		// Takes connections and says nothing.
		let _hung = std::os::unix::net::UnixListener::bind(dir.join("wayland-0")).expect("socket");
		let env: SessionEnv =
			std::iter::once(("XDG_RUNTIME_DIR", dir.to_str().expect("UTF-8"))).collect();
		let (done, given_up) = flume::bounded(1);
		stencil_thread::Builder::new("connects", stencil_thread::Qos::User)
			.spawn(move || {
				let refused = Input::connect(&env, &Stream::default()).err();
				let _ = done.send(refused.map(|failure| failure.kind));
			})
			.expect("thread");
		let refused = given_up.recv_timeout(Duration::from_secs(20));
		assert_eq!(refused, Ok(Some(FailureKind::InputPermission)));
		let _ = std::fs::remove_dir_all(&dir);
	}
}
