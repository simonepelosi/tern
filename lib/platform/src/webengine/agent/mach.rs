//! The Mach channel an `ABHost` presents its blocks' frames over (ABKit's
//! `docs/presentation.md`, "The Mach channel"). The app checks one service in
//! ([`check_in`]) and names it in `present`; the host looks it up and sends
//! its `hello` (with a send right for the app's messages), then each
//! presented block's buffers (`IOSurface`s, as port rights) and frames
//! ([`receive`], on a thread of its own). The app answers with the buffers
//! it no longer shows ([`released`]) and its display's refreshes
//! ([`tick`]), and closes the service once its host is gone ([`close`]).
//! It also sends its own service a [`fence`], to learn that everything the
//! host sent before was received.
//!
//! Messages are plain `mach_msg` messages: `msgh_id` is the kind, and the
//! payload is native-endian 32-bit words right after the header, or after
//! the body and its one port descriptor. Every message here is whole words,
//! so one is built and read as `[u32]` ([`decode`]).

use std::{
	ffi::{CString, c_char, c_void},
	sync::atomic::{AtomicU32, Ordering},
};

use objc2_core_foundation::CFRetained;
use objc2_io_surface::IOSurfaceRef;

/// A port's name in this task (`mach_port_t`).
pub type Port = u32;
/// `kern_return_t`.
type Kern = i32;

/// `hello`: the host's first message to a service.
const HELLO: u32 = 1;
/// `buffer`: a buffer of a block.
const BUFFER: u32 = 2;
/// `frame`: a block's frame is in a buffer.
const FRAME: u32 = 3;
/// `gone`: the host destroyed a buffer.
const GONE: u32 = 4;
/// `bye`: a block is no longer presented.
const BYE: u32 = 5;
/// `released`: the app no longer shows a buffer.
const RELEASED: u32 = 16;
/// `tick`: the app's display refreshed.
const TICK: u32 = 17;
/// The app's message to its own service ([`fence`]): no kind of the host's.
const FENCE: u32 = 64;

/// The channel's version, which `hello` carries.
pub const VERSION: u32 = 1;

/// Words of a `mach_msg_header_t`: bits, size (bytes), remote port, local
/// port, voucher port, id.
const HEADER: usize = 6;
/// Words of a complex message's body (its descriptor count) and one
/// `mach_msg_port_descriptor_t` (name, padding, and a word whose high half
/// is the disposition and the descriptor's type).
const DESCRIPTOR: usize = 4;
/// `MACH_MSGH_BITS_COMPLEX`.
const COMPLEX: u32 = 0x8000_0000;
/// `MACH_MSG_TYPE_COPY_SEND`: the header's remote port is a send right the
/// sender keeps.
const COPY_SEND: u32 = 19;
/// `MACH_MSG_TYPE_MAKE_SEND`: the header's remote port is a receive right of
/// the sender's, which the kernel makes the message's send right from.
const MAKE_SEND: u32 = 20;
/// `MACH_MSG_TYPE_PORT_SEND`: a received descriptor carries a send right
/// (its type, `MACH_MSG_PORT_DESCRIPTOR`, is 0).
const PORT_SEND: u32 = 17;
/// `MACH_SEND_MSG`.
const SEND: i32 = 0x1;
/// `MACH_RCV_MSG`.
const RECEIVE: i32 = 0x2;
/// `MACH_SEND_TIMEOUT`.
const SEND_TIMEOUT: i32 = 0x10;
/// `MACH_SEND_TIMED_OUT`: the receiver's queue stayed full.
const SEND_TIMED_OUT: Kern = 0x1000_0004;
/// `MACH_RCV_TOO_LARGE`: a message longer than the buffer, which the kernel
/// destroyed.
const RECEIVE_TOO_LARGE: Kern = 0x1000_4004;
/// `MACH_RCV_INVALID_NAME`, `MACH_RCV_PORT_DIED` and
/// `MACH_RCV_PORT_CHANGED`: the port was closed ([`close`]) before the
/// receive, or while it waited.
const RECEIVE_CLOSED: [Kern; 3] = [0x1000_4002, 0x1000_4005, 0x1000_4006];
/// `MACH_PORT_RIGHT_RECEIVE`.
const RIGHT_RECEIVE: u32 = 1;
/// How long (ms) [`released`] waits for room in the host's queue: the host
/// reads it on a thread that does nothing else.
const PATIENCE: u32 = 1000;
/// `MACH_PORT_LIMITS_INFO`: a port's queue limit, as
/// `mach_port_set_attributes` takes it (one word).
const LIMITS_INFO: i32 = 1;
/// `MACH_PORT_QLIMIT_LARGE`: the longest queue a port may have.
const QLIMIT_LARGE: u32 = 1024;

unsafe extern "C" {
	/// The task's bootstrap port.
	static bootstrap_port: Port;
	/// The task's own port.
	static mach_task_self_: Port;
	fn bootstrap_check_in(bootstrap: Port, name: *const c_char, port: *mut Port) -> Kern;
	fn mach_msg(
		message: *mut c_void,
		option: i32,
		send_size: u32,
		receive_size: u32,
		receive: Port,
		timeout: u32,
		notify: Port,
	) -> Kern;
	fn mach_msg_destroy(message: *mut c_void);
	fn mach_port_deallocate(task: Port, name: Port) -> Kern;
	fn mach_port_mod_refs(task: Port, name: Port, right: u32, delta: i32) -> Kern;
	fn mach_port_set_attributes(
		task: Port,
		name: Port,
		flavor: i32,
		info: *mut u32,
		count: u32,
	) -> Kern;
}

/// The send right of the host's `hello`, which the app's messages go to; 0
/// before it, and again once the host is gone.
static HOST: AtomicU32 = AtomicU32::new(0);

/// What the host sent. A `port` is a send right the receiver now owns:
/// [`connect`], [`surface`] or [`discard`] takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
	/// The host's first message.
	Hello {
		/// The channel's version ([`VERSION`]).
		version: u32,
		/// The host's process id.
		pid:     u32,
		/// The host's port, for the app's messages.
		port:    Port,
	},
	/// A buffer of a block, before the first frame in it.
	Buffer {
		/// The block.
		block:  u32,
		/// The buffer's id in the block.
		buffer: u32,
		/// Width in device px.
		width:  u32,
		/// Height in device px.
		height: u32,
		/// The `IOSurface`'s port (`IOSurfaceCreateMachPort`).
		port:   Port,
	},
	/// A frame of a block is in a buffer.
	Frame {
		/// The block.
		block:  u32,
		/// The buffer.
		buffer: u32,
	},
	/// The host destroyed a buffer.
	Gone {
		/// The block.
		block:  u32,
		/// The buffer.
		buffer: u32,
	},
	/// A block is no longer presented.
	Bye {
		/// The block.
		block: u32,
	},
	/// The app's own [`fence`]: whatever the host sent before it was sent
	/// was received.
	Fence {
		/// The block.
		block: u32,
		/// Which of the block's stops it was sent for.
		stop:  u32,
	},
}

/// The event a received message stands for: `words` starts with its header.
/// `None` for a message of another kind or shape (whose rights, if any, are
/// still in it).
pub fn decode(words: &[u32]) -> Option<Event> {
	let header = words.get(..HEADER)?;
	let (bits, size, id) = (header[0], header[1] as usize, header[5]);
	let message = words.get(..size / 4)?;
	let (port, payload) = if bits & COMPLEX == 0 {
		(None, message.get(HEADER..)?)
	} else {
		let descriptor = message.get(HEADER..HEADER + DESCRIPTOR)?;
		if descriptor[0] != 1 || descriptor[3] >> 16 != PORT_SEND {
			return None;
		}
		(Some(descriptor[1]), &message[HEADER + DESCRIPTOR..])
	};
	Some(match (id, port, payload) {
		(HELLO, Some(port), &[version, pid, ..]) => Event::Hello { version, pid, port },
		(BUFFER, Some(port), &[block, buffer, width, height, ..]) => {
			Event::Buffer { block, buffer, width, height, port }
		},
		(FRAME, None, &[block, buffer, ..]) => Event::Frame { block, buffer },
		(GONE, None, &[block, buffer, ..]) => Event::Gone { block, buffer },
		(BYE, None, &[block, ..]) => Event::Bye { block },
		(FENCE, None, &[block, stop, ..]) => Event::Fence { block, stop },
		_ => return None,
	})
}

/// The header of a simple message of kind `id` and `words` words in all,
/// for the send right `port`.
const fn header(port: Port, id: u32, words: usize) -> [u32; HEADER] {
	[COPY_SEND, (words * 4) as u32, port, 0, 0, id]
}

/// A `released` message for `port`: buffer `buffer` of block `block` is no
/// longer shown.
const fn released_message(port: Port, block: u32, buffer: u32) -> [u32; HEADER + 2] {
	let [bits, size, remote, local, voucher, id] = header(port, RELEASED, HEADER + 2);
	[bits, size, remote, local, voucher, id, block, buffer]
}

/// A [`fence`] for `port`, a receive right.
const fn fence_message(port: Port, block: u32, stop: u32) -> [u32; HEADER + 2] {
	let [_, size, remote, local, voucher, id] = header(port, FENCE, HEADER + 2);
	[MAKE_SEND, size, remote, local, voucher, id, block, stop]
}

/// A `tick` message for `port`.
const fn tick_message(port: Port) -> [u32; HEADER] {
	header(port, TICK, HEADER)
}

/// Checks service `name` in with the bootstrap server: the receive right
/// the host's messages arrive at, its queue as long as a port's may be
/// (the host gives up on a service whose queue stays full for a second).
///
/// # Errors
/// The name is not a service name (it has a NUL, or is 128 bytes or more),
/// or the bootstrap server refuses it (the kernel's code).
pub fn check_in(name: &str) -> Result<Port, String> {
	let service = CString::new(name)
		.ok()
		.filter(|service| service.as_bytes().len() < 128)
		.ok_or_else(|| format!("{name:?} is no Mach service name"))?;
	let mut port = 0;
	// SAFETY: the task's bootstrap port, a NUL-terminated name shorter than
	// a `name_t`, and a place for the receive right.
	let checked = unsafe { bootstrap_check_in(bootstrap_port, service.as_ptr(), &raw mut port) };
	if checked != 0 || port == 0 {
		return Err(format!("the Mach service {name} cannot be checked in (error {checked:#x})"));
	}
	let mut limit = QLIMIT_LARGE;
	// SAFETY: the receive right just checked in, and its one-word limits.
	let limited =
		unsafe { mach_port_set_attributes(mach_task_self_, port, LIMITS_INFO, &raw mut limit, 1) };
	if limited != 0 {
		tracing::warn!(code = limited, "the web host's frame channel keeps a short queue");
	}
	Ok(port)
}

/// Receives the host's messages at `port` (a service's receive right),
/// handing each to `on`, until the port is closed ([`close`]) or fails; for
/// a thread of its own.
pub fn receive(port: Port, mut on: impl FnMut(Event)) {
	// The longest message the host sends is 14 words; its trailer follows.
	let mut words = [0_u32; 64];
	loop {
		// SAFETY: a buffer of whole words the kernel fills with at most its
		// size; no timeout, no notification.
		let got = unsafe {
			mach_msg(words.as_mut_ptr().cast(), RECEIVE, 0, size_of_val(&words) as u32, port, 0, 0)
		};
		match got {
			0 => {},
			RECEIVE_TOO_LARGE => continue,
			code if RECEIVE_CLOSED.contains(&code) => {
				tracing::debug!("the web host's frame channel closed");
				return;
			},
			code => {
				tracing::error!(code, "the web host's frame channel failed");
				return;
			},
		}
		match decode(&words) {
			Some(event) => on(event),
			// SAFETY: the message just received, whose rights and memory (if
			// it carries any) nobody takes.
			None => unsafe { mach_msg_destroy(words.as_mut_ptr().cast()) },
		}
	}
}

/// Closes service `port` ([`check_in`]'s receive right): [`receive`] on it
/// returns, and the messages still queued go with their rights.
pub fn close(port: Port) {
	// SAFETY: a receive right this task owns, destroyed once.
	let closed = unsafe { mach_port_mod_refs(mach_task_self_, port, RIGHT_RECEIVE, -1) };
	if closed != 0 {
		tracing::warn!(code = closed, "the web host's frame channel did not close");
	}
}

/// Gives up send right `port`.
pub fn discard(port: Port) {
	if port != 0 {
		// SAFETY: a right this task owns, given up once.
		unsafe { mach_port_deallocate(mach_task_self_, port) };
	}
}

/// Keeps `port`, the send right of the host's `hello`, as where the app's
/// messages go; an earlier host's is given up.
pub fn connect(port: Port) {
	discard(HOST.swap(port, Ordering::AcqRel));
}

/// The host is gone: nothing more is sent.
pub fn disconnect() {
	connect(0);
}

/// The surface send right `port` names (a buffer's); the right is given up
/// either way.
pub fn surface(port: Port) -> Option<CFRetained<IOSurfaceRef>> {
	let surface = IOSurfaceRef::lookup_from_mach_port(port);
	discard(port);
	surface
}

/// Sends `words`, a simple message, waiting at most `patience` ms for room
/// in the receiver's queue. Whether it went.
fn send(words: &mut [u32], patience: u32) -> bool {
	// SAFETY: a whole simple message of `words`, which only names the send
	// right it goes to (copied, so the app keeps it).
	let sent = unsafe {
		mach_msg(
			words.as_mut_ptr().cast(),
			SEND | SEND_TIMEOUT,
			size_of_val(words) as u32,
			0,
			0,
			patience,
			0,
		)
	};
	if sent == SEND_TIMED_OUT {
		// SAFETY: a send that timed out leaves the message as if received:
		// the copy of the right it made is this task's to give up.
		unsafe { mach_msg_destroy(words.as_mut_ptr().cast()) };
	}
	sent == 0
}

/// Tells the host the app no longer shows buffer `buffer` of block
/// `block`, so the host may draw into it again. Whether the host was told
/// (not when it is gone).
pub fn released(block: u32, buffer: u32) -> bool {
	let port = HOST.load(Ordering::Acquire);
	port != 0 && send(&mut released_message(port, block, buffer), PATIENCE)
}

/// Queues [`Event::Fence`] for stop `stop` of block `block` at service
/// `port` ([`check_in`]'s receive right, not closed yet). A port's messages
/// are received in the order they were queued, so [`receive`] hands it on
/// after everything the host sent before. Whether it was queued.
pub fn fence(port: Port, block: u32, stop: u32) -> bool {
	send(&mut fence_message(port, block, stop), PATIENCE)
}

/// Tells the host the app's display refreshed; from any thread. A host too
/// busy to take it misses that refresh.
pub fn tick() {
	let port = HOST.load(Ordering::Acquire);
	if port != 0 {
		send(&mut tick_message(port), 0);
	}
}

/// [`tick`] as a display clock calls it
/// ([`Tick`](super::super::engine::Tick)).
///
/// # Safety
/// Nothing is asked of the caller: the argument (a tick's observer, which
/// a host process has none of) is not read.
pub unsafe extern "C" fn refreshed(_: *mut c_void) {
	tick();
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A message as the kernel delivers it: `payload` after a header of
	/// kind `id`, behind a descriptor carrying send right `port` when given,
	/// then a trailer.
	fn delivered(id: u32, port: Option<Port>, payload: &[u32]) -> Vec<u32> {
		let words = HEADER + port.map_or(0, |_| DESCRIPTOR) + payload.len();
		let bits = if port.is_some() {
			COMPLEX | 0x1100
		} else {
			0x1100
		};
		let mut message = vec![bits, (words * 4) as u32, 0, 0x1403, 0, id];
		if let Some(port) = port {
			message.extend_from_slice(&[1, port, 0, PORT_SEND << 16]);
		}
		message.extend_from_slice(payload);
		// `mach_msg_trailer_t`: its type and size.
		message.extend_from_slice(&[0, 8]);
		message
	}

	#[test]
	fn the_hosts_messages_decode() {
		assert_eq!(
			decode(&delivered(HELLO, Some(0x2a03), &[VERSION, 4242])),
			Some(Event::Hello { version: 1, pid: 4242, port: 0x2a03 })
		);
		assert_eq!(
			decode(&delivered(BUFFER, Some(0x5b07), &[3, 1, 1800, 1120])),
			Some(Event::Buffer { block: 3, buffer: 1, width: 1800, height: 1120, port: 0x5b07 })
		);
		assert_eq!(
			decode(&delivered(FRAME, None, &[3, 1])),
			Some(Event::Frame { block: 3, buffer: 1 })
		);
		assert_eq!(
			decode(&delivered(GONE, None, &[3, 2])),
			Some(Event::Gone { block: 3, buffer: 2 })
		);
		assert_eq!(decode(&delivered(BYE, None, &[3])), Some(Event::Bye { block: 3 }));
	}

	#[test]
	fn other_messages_are_no_events() {
		assert_eq!(decode(&delivered(FRAME, None, &[3])), None, "a frame names its buffer");
		assert_eq!(decode(&delivered(BUFFER, None, &[3, 1, 8, 8])), None, "a buffer has a surface");
		assert_eq!(decode(&delivered(FRAME, Some(7), &[3, 1])), None, "a frame carries no right");
		assert_eq!(decode(&delivered(99, None, &[1, 2])), None);
		// A receive right where the surface's send right belongs.
		let mut odd = delivered(BUFFER, Some(7), &[3, 1, 8, 8]);
		odd[HEADER + 3] = 16 << 16;
		assert_eq!(decode(&odd), None);
		// A size past what was received.
		let mut long = delivered(BYE, None, &[3]);
		long[1] = 4096;
		assert_eq!(decode(&long), None);
		assert_eq!(decode(&[0; 3]), None);
	}

	#[test]
	fn closing_a_service_ends_its_receiver() {
		let port = check_in(&format!("so.stencil.test.webhost.{}", std::process::id()))
			.expect("the service checks in");
		let (done, ended) = flume::bounded(1);
		stencil_thread::Builder::new("test-web-frames", stencil_thread::Qos::Utility)
			.spawn(move || {
				receive(port, |_| {});
				let _ = done.send(());
			})
			.expect("the thread starts");
		// Mostly while it waits; returning when closed first is right too.
		std::thread::sleep(std::time::Duration::from_millis(50));
		close(port);
		ended
			.recv_timeout(std::time::Duration::from_secs(5))
			.expect("the receiver returned");
	}

	#[test]
	fn a_fence_is_received_after_what_the_service_already_held() {
		let port = check_in(&format!("so.stencil.test.webfence.{}", std::process::id()))
			.expect("the service checks in");
		let mut bye = [MAKE_SEND, 28, port, 0, 0, BYE, 3];
		assert!(send(&mut bye, 0));
		assert!(fence(port, 3, 7));
		let (heard, events) = flume::unbounded();
		stencil_thread::Builder::new("test-web-fence", stencil_thread::Qos::Utility)
			.spawn(move || {
				receive(port, |event| {
					let _ = heard.send(event);
				});
			})
			.expect("the thread starts");
		let next = || events.recv_timeout(std::time::Duration::from_secs(5));
		assert_eq!(next(), Ok(Event::Bye { block: 3 }));
		assert_eq!(next(), Ok(Event::Fence { block: 3, stop: 7 }));
		close(port);
	}

	#[test]
	fn the_apps_messages_are_simple_and_keep_their_right() {
		assert_eq!(released_message(0x1f03, 3, 2), [COPY_SEND, 32, 0x1f03, 0, 0, RELEASED, 3, 2]);
		assert_eq!(tick_message(0x1f03), [COPY_SEND, 24, 0x1f03, 0, 0, TICK]);
	}
}
