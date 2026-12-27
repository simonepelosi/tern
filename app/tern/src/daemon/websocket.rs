//! A browser tab's line to the session daemon: the [`wire`] protocol over the
//! WebSocket `tern web serve` offers at `/wire`.
//!
//! Each binary message is one frame (the bytes the daemon's socket carries,
//! length prefix included).
//!
//! [`connect`] opens it and shakes hands as a window does on the daemon's
//! socket: the welcome and every pane's screen arrive before it resolves.
//! From then on each message is applied to the client's state as it arrives
//! and wakes the window, which takes it on its next turn; the socket closing
//! is [`Update::Lost`], after which [`redial`] reaches the daemon again at the
//! same address. The page has one thread: handlers run between the app's
//! turns, never inside one.

use std::{
	cell::{Cell, RefCell},
	rc::Rc,
	sync::{Arc, Weak},
	time::Duration,
};

use bytes::Bytes;
use flume::Receiver;
use js_sys::{ArrayBuffer, Function, Promise, Uint8Array};
use stencil_thread::Wake;
use wasm_bindgen::{JsCast as _, JsValue, closure::Closure};
use wasm_bindgen_futures::JsFuture;
use web_sys::{BinaryType, MessageEvent, WebSocket};

use super::{
	client::{Client, Shared, Transport, Update, Welcome},
	wire::{self, ClientKind, DecodeError, Reply, Request},
};

/// The tab's client nonce: `tern.nonce` (hex) in the page's session
/// storage, created from the browser's randomness when absent; a random
/// value for this page when storage is unavailable.
pub(super) fn nonce() -> u128 {
	thread_local! {
		static NONCE: u128 = {
			const KEY: &str = "tern.nonce";
			let storage = web_sys::window().and_then(|w| w.session_storage().ok().flatten());
			let stored = storage
				.as_ref()
				.and_then(|s| s.get_item(KEY).ok().flatten())
				.and_then(|hex| u128::from_str_radix(&hex, 16).ok());
			stored.unwrap_or_else(|| {
				let mut bytes = [0u8; 16];
				if let Some(crypto) = web_sys::window().and_then(|w| w.crypto().ok())
					&& let Err(error) = crypto.get_random_values_with_u8_array(&mut bytes)
				{
					tracing::warn!(?error, "no randomness for the client nonce");
				}
				let nonce = u128::from_le_bytes(bytes);
				if let Some(storage) = &storage {
					let _ = storage.set_item(KEY, &format!("{nonce:032x}"));
				}
				nonce
			})
		};
	}
	NONCE.with(|nonce| *nonce)
}

/// How long the handshake (the welcome, then every pane's screen, over the
/// network) may go without a message before the tab gives up on the daemon
/// ([`watch`]).
const HANDSHAKE: Duration = Duration::from_secs(10);
/// The most a handshake may take in all while the daemon keeps sending: a
/// link that only trickles gets a fresh attempt rather than holding this one
/// forever.
const WELCOME_MOST: Duration = Duration::from_mins(2);
/// The first wait before redialling a daemon that went away.
const REDIAL_FIRST: Duration = Duration::from_millis(500);
/// The longest wait between two redials.
const REDIAL_MOST: Duration = Duration::from_secs(5);

thread_local! {
	/// What [`connect`] last dialled, which [`redial`] dials again.
	static DIALED: RefCell<Option<Dial>> = const { RefCell::new(None) };
}

/// Where and how [`connect`] reaches the daemon.
#[derive(Clone, Debug)]
pub struct Dial {
	/// The daemon's WebSocket (`ws[s]://…/wire?token=…`).
	pub url:   String,
	/// The tab shows every window's sessions at once ([`Request::Hello`]'s
	/// `every`): the phone client, in a phone's or tablet's browser.
	pub every: bool,
}

/// The socket requests go out on.
struct Socket(WebSocket);

// SAFETY: wasm32-unknown-unknown (no `atomics`) runs the page on one thread,
// so the socket never reaches another.
unsafe impl Send for Socket {}
// SAFETY: as above: there is no second thread to share it with.
unsafe impl Sync for Socket {}

impl Transport for Socket {
	fn send(&self, request: &Request) {
		if let Ok(frame) = request.frame() {
			// A closed socket throws; its close event reports the loss.
			let _ = self.0.send_with_u8_array(&frame);
		}
	}

	fn close(&self) {
		let _ = self.0.close();
	}

	fn rtt(&self) -> Option<Duration> {
		None
	}
}

/// Where a connection is.
enum Phase {
	/// Waiting for the daemon's welcome.
	Hello,
	/// Welcomed; `left` pane screens are still to come.
	Screens {
		/// Screens still to come.
		left:    u32,
		/// The client's state, filling with them.
		shared:  Arc<Shared>,
		/// What the welcome said.
		welcome: Welcome,
	},
	/// Shaken hands: messages go to the client's state while it lives.
	Live(Weak<Shared>),
	/// Closed, or the handshake failed.
	Over,
}

/// A connection, as its socket's handlers share it.
struct Conn {
	/// The socket.
	socket:  WebSocket,
	/// Where it is.
	phase:   RefCell<Phase>,
	/// Resolves the promise [`connect`] awaits.
	settle:  RefCell<Option<Function>>,
	/// What the handshake yielded, for [`connect`] to take.
	outcome: RefCell<Option<Result<(Client, Welcome), String>>>,
	/// When the last message came (page milliseconds, `Date.now()`), else
	/// when the connection started ([`watch`]).
	heard:   Cell<f64>,
	/// It asks to show every window ([`Dial::every`]).
	every:   bool,
}

impl Conn {
	/// Ends the handshake with `outcome` and wakes [`connect`].
	fn settle(&self, outcome: Result<(Client, Welcome), String>) {
		*self.outcome.borrow_mut() = Some(outcome);
		let resolve = self.settle.borrow_mut().take();
		if let Some(resolve) = resolve {
			let _ = resolve.call0(&JsValue::UNDEFINED);
		}
	}

	/// Whether the handshake is still under way.
	fn shaking(&self) -> bool {
		matches!(*self.phase.borrow(), Phase::Hello | Phase::Screens { .. })
	}

	/// Fails the handshake, if it is still under way, and closes the socket.
	fn fail(&self, error: String) {
		if !self.shaking() {
			return;
		}
		*self.phase.borrow_mut() = Phase::Over;
		let _ = self.socket.close();
		self.settle(Err(error));
	}

	/// The socket opened: say hello as a window.
	fn opened(&self) {
		let hello = Request::Hello {
			version:  wire::VERSION,
			identity: None,
			kind:     ClientKind::Window,
			window:   String::new(),
			fresh:    false,
			every:    self.every,
			native:   false,
		};
		Socket(self.socket.clone()).send(&hello);
	}

	/// One frame arrived.
	fn received(&self, frame: &[u8]) {
		let _span = tracing::trace_span!("websocket_message", bytes = frame.len()).entered();
		self.heard.set(js_sys::Date::now());
		let reply = match wire::read_frame(&mut &frame[..]).map(|p| Reply::decode(Bytes::from(p))) {
			Ok(Ok(reply)) => Some(reply),
			Ok(Err(DecodeError::Unknown)) => {
				tracing::debug!("reply of a newer protocol ignored");
				return;
			},
			Ok(Err(error @ DecodeError::Malformed)) => {
				tracing::warn!(error = %error, bytes = frame.len(), "malformed websocket reply");
				None
			},
			Err(_) => None,
		};
		let phase = std::mem::replace(&mut *self.phase.borrow_mut(), Phase::Over);
		match (phase, reply) {
			(
				Phase::Hello,
				Some(Reply::Welcome {
					ids,
					layout,
					panes,
					identity,
					conn,
					build,
					version,
					plugins,
					window,
					room,
				}),
			) => {
				let mut shared = Shared::new(Socket(self.socket.clone()));
				shared.every = self.every;
				let shared = Arc::new(shared);
				shared.welcomed(conn, version, room);
				let welcome = Welcome { ids, layout, identity, conn, build, version, plugins, window };
				self.screens(panes, shared, welcome);
			},
			(Phase::Hello, _) => self.refuse(String::from("the daemon did not say hello")),
			(Phase::Screens { left, shared, welcome }, Some(reply)) => {
				shared.apply(reply);
				self.screens(left - 1, shared, welcome);
			},
			(Phase::Screens { .. }, None) => {
				self.refuse(String::from("malformed daemon message"));
			},
			(Phase::Live(client), reply) => {
				if let (Some(shared), Some(reply)) = (client.upgrade(), reply) {
					shared.apply(reply);
					shared.wake();
				}
				*self.phase.borrow_mut() = Phase::Live(client);
			},
			(Phase::Over, _) => {},
		}
	}

	/// `left` screens are still to come: wait for them, or finish the
	/// handshake.
	fn screens(&self, left: u32, shared: Arc<Shared>, welcome: Welcome) {
		if left > 0 {
			*self.phase.borrow_mut() = Phase::Screens { left, shared, welcome };
			return;
		}
		tracing::info!("websocket daemon connected");
		*self.phase.borrow_mut() = Phase::Live(Arc::downgrade(&shared));
		self.settle(Ok((Client::from_shared(shared), welcome)));
	}

	/// The handshake broke (the phase is already over).
	fn refuse(&self, reason: String) {
		let _ = self.socket.close();
		self.settle(Err(reason));
	}

	/// The socket closed.
	fn closed(&self) {
		tracing::info!("websocket daemon disconnected");
		let phase = std::mem::replace(&mut *self.phase.borrow_mut(), Phase::Over);
		match phase {
			Phase::Hello | Phase::Screens { .. } => {
				self.settle(Err(String::from("the session daemon closed the connection")));
			},
			Phase::Live(client) => {
				if let Some(shared) = client.upgrade() {
					shared.end_pending("the session daemon stopped");
					shared.end_feed();
					shared.push(Update::Lost);
					shared.wake();
				}
			},
			Phase::Over => {},
		}
	}
}

/// Opens the daemon's WebSocket `dial` names and shakes hands as a window
/// (one showing every window when it asks).
///
/// The welcome and every pane's screen arrive before this resolves;
/// scrollback and output follow as they come.
///
/// # Errors
/// When the address is malformed, nothing answers, the daemon refuses this
/// window, or the handshake breaks or stalls.
#[expect(clippy::future_not_send, reason = "the socket is a JS object of the page's thread")]
#[tracing::instrument(level = "debug", skip_all, name = "websocket_connect")]
pub async fn connect(dial: Dial) -> Result<(Client, Welcome), String> {
	let socket = WebSocket::new(&dial.url).map_err(|e| describe(&e))?;
	socket.set_binary_type(BinaryType::Arraybuffer);
	let started = js_sys::Date::now();
	let conn = Rc::new(Conn {
		socket,
		phase: RefCell::new(Phase::Hello),
		settle: RefCell::new(None),
		outcome: RefCell::new(None),
		heard: Cell::new(started),
		every: dial.every,
	});
	DIALED.with_borrow_mut(|dialed| *dialed = Some(dial));
	let settled = Promise::new(&mut |resolve, _reject| {
		*conn.settle.borrow_mut() = Some(resolve);
	});
	listen(&conn);
	watch(&conn, started, HANDSHAKE);
	let _ = JsFuture::from(settled).await;
	conn
		.outcome
		.take()
		.unwrap_or_else(|| Err(String::from("the handshake never finished")))
}

/// Checks the handshake that started at `started` (page milliseconds) after
/// `delay`: it fails once nothing came for [`HANDSHAKE`], goes on while the
/// daemon keeps sending (a large session's screens over a slow link), and
/// fails past [`WELCOME_MOST`] in all.
fn watch(conn: &Rc<Conn>, started: f64, delay: Duration) {
	let conn = Rc::clone(conn);
	let check = Closure::once_into_js(move || {
		if !conn.shaking() {
			return;
		}
		let now = js_sys::Date::now();
		let quiet = Duration::from_secs_f64(((now - conn.heard.get()) / 1000.0).max(0.0));
		if quiet >= HANDSHAKE {
			conn.fail(String::from("the session daemon did not answer"));
		} else if now - started >= WELCOME_MOST.as_secs_f64() * 1000.0 {
			conn.fail(stencil_i18n::tr!(
				"daemon.websocket.session_still_sending_session_after_s",
				as_secs = stencil_i18n::Arg::display(&WELCOME_MOST.as_secs()),
			));
		} else {
			watch(
				&conn,
				started,
				HANDSHAKE
					.saturating_sub(quiet)
					.max(Duration::from_millis(1)),
			);
		}
	});
	if let Some(window) = web_sys::window() {
		let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
			check.unchecked_ref(),
			millis(delay),
		);
	}
}

/// Installs the socket's handlers for the life of the page (the socket
/// outlives any one owner; a finished connection's handlers do nothing).
fn listen(conn: &Rc<Conn>) {
	let open = Rc::clone(conn);
	let open = Closure::<dyn FnMut()>::new(move || open.opened());
	conn.socket.set_onopen(Some(open.as_ref().unchecked_ref()));
	open.forget();
	let message = Rc::clone(conn);
	let message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
		if let Ok(buffer) = event.data().dyn_into::<ArrayBuffer>() {
			message.received(&Uint8Array::new(&buffer).to_vec());
		}
	});
	conn
		.socket
		.set_onmessage(Some(message.as_ref().unchecked_ref()));
	message.forget();
	// An error is always followed by the close event.
	let close = Rc::clone(conn);
	let close = Closure::<dyn FnMut()>::new(move || close.closed());
	conn
		.socket
		.set_onclose(Some(close.as_ref().unchecked_ref()));
	close.forget();
}

/// Redials the address [`connect`] last reached, from [`REDIAL_FIRST`] apart
/// doubling to [`REDIAL_MOST`], until the daemon answers (a browser cannot
/// start one: the server fronting it does). The client and welcome arrive on
/// the receiver, with `wake`.
pub(crate) fn redial(wake: Wake) -> Receiver<(Client, Welcome)> {
	let (tx, rx) = flume::unbounded();
	let Some(dial) = DIALED.with_borrow(Clone::clone) else {
		return rx;
	};
	wasm_bindgen_futures::spawn_local(tracing::Instrument::instrument(
		async move {
			let mut delay = REDIAL_FIRST;
			loop {
				sleep(delay).await;
				if let Ok(attached) = connect(dial.clone()).await {
					match tx.send(attached) {
						Ok(()) => {
							wake.wake();
						},
						Err(flume::SendError((client, _))) => client.detach(),
					}
					return;
				}
				delay = (delay * 2).min(REDIAL_MOST);
			}
		},
		tracing::debug_span!("websocket_redial"),
	));
	rx
}

/// Resolves after `delay` (a page timer).
#[expect(clippy::future_not_send, reason = "the timer is a JS object of the page's thread")]
async fn sleep(delay: Duration) {
	let timer = Promise::new(&mut |resolve, _reject| {
		if let Some(window) = web_sys::window() {
			let _ =
				window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, millis(delay));
		}
	});
	let _ = JsFuture::from(timer).await;
}

/// `delay` in whole milliseconds, as page timers take it.
fn millis(delay: Duration) -> i32 {
	i32::try_from(delay.as_millis()).unwrap_or(i32::MAX)
}

/// What a JS exception says.
fn describe(error: &JsValue) -> String {
	error
		.dyn_ref::<js_sys::Error>()
		.map(|e| String::from(e.message()))
		.or_else(|| error.as_string())
		.unwrap_or_else(|| format!("{error:?}"))
}
