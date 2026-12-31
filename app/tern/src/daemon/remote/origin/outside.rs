//! The host's `localhost` for the user's default browser: a page of it the
//! user picked (a link's **Forward port and open in default browser**),
//! forwarded to a port of this machine's loopback.
//!
//! Each host port gets listeners of its own on `127.0.0.1` and, where this
//! machine has it, `[::1]`, so `localhost` names them however a browser
//! resolves it. They take the host's port number while nothing here uses
//! it, so a page's own absolute links to `localhost` keep working, else a
//! free one. They live as long as the link, through reconnects, and picking
//! the port again reuses them; Settings › Hosts lists them
//! ([`Origin::forwarded`]) and stops one with its connections
//! ([`Origin::stop_forward`]).
//!
//! Any program here could connect to such a port, so it asks for a secret
//! as the ports web views load do (see [`super`]), one of its own: the
//! address the browser opens carries a [`Ticket`], good once, answered with
//! the secret's cookie and a redirect to the page. The secret itself never
//! shows in an address, which the browser's command line and history keep.

use std::{
	collections::VecDeque,
	fmt::Write as _,
	io,
	net::{Ipv4Addr, Ipv6Addr, SocketAddr},
	sync::Arc,
};

use parking_lot::Mutex;
use tokio::{io::AsyncWriteExt as _, net::TcpStream, sync::watch};

use super::{
	GATE, HEAD_WAIT, Origin, Status, accept, admission, carries, loopback_target, relay,
	request_target, socket, token, token_matches,
};
use crate::daemon::remote::pages;

/// The most tickets of a port waiting for a browser: past it the oldest,
/// which no browser came for, goes.
const MAX_TICKETS: usize = 16;
/// How many free ports to try for one free on both loopback addresses.
const TRIES: usize = 8;

/// Whether `url` is a page a link can forward for the default browser
/// ([`crate::daemon::client::Client::forward_page`]): an `http:` address on
/// `localhost`, `127.0.0.1` or `[::1]`.
pub fn forwardable(url: &str) -> bool {
	loopback_target(url).is_some()
}

/// A page of a remote host's `localhost` ready for this machine's default
/// browser ([`crate::daemon::client::Client::forward_page`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalPage {
	/// What the browser opens; good once.
	pub url:   String,
	/// The host's port.
	pub port:  u16,
	/// The loopback port here.
	pub local: u16,
	/// This call started the forward, rather than reuse it.
	pub fresh: bool,
}

/// A port of a remote host's `localhost` forwarded for this machine's
/// default browser ([`crate::daemon::client::Client::forwarded_ports`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardedPort {
	/// The host's name for its loopback (`localhost`, `127.0.0.1`, `::1`).
	pub name:  String,
	/// The host's port.
	pub port:  u16,
	/// The loopback port here.
	pub local: u16,
}

impl ForwardedPort {
	/// Where the host's server is, as a link writes it (`[::1]:3000`).
	pub fn address(&self) -> String {
		if self.name.contains(':') {
			format!("[{}]:{}", self.name, self.port)
		} else {
			format!("{}:{}", self.name, self.port)
		}
	}
}

/// A page a browser is on its way to.
struct Ticket {
	/// What its address carries (hex).
	token: String,
	/// The page's address on the forwarded port.
	page:  String,
}

/// A port of the host's `localhost` forwarded for the default browser.
pub(super) struct Forward {
	/// The host's name for its loopback (`localhost`, `127.0.0.1`, `::1`).
	name:    String,
	/// The host's port.
	port:    u16,
	/// The loopback port here.
	local:   u16,
	/// Whether it listens on `[::1]` too.
	v6:      bool,
	/// The secret its cookie holds, hex.
	secret:  String,
	/// The tickets no browser used yet, oldest first.
	tickets: Mutex<VecDeque<Ticket>>,
	/// Whether the user stopped it, ending its listeners and connections.
	stopped: watch::Sender<bool>,
}

impl Forward {
	/// Runs `work`, dropping it once the forward is stopped.
	async fn until_stopped(self: Arc<Self>, work: impl Future<Output = ()>) {
		let mut stopped = self.stopped.subscribe();
		let stop = async {
			while !*stopped.borrow_and_update() {
				if stopped.changed().await.is_err() {
					return;
				}
			}
		};
		tokio::select! {
			() = work => {},
			() = stop => {},
		}
	}

	/// The cookie carrying the secret: cookies are per address, not per
	/// port, so its name says the port.
	fn cookie(&self) -> String {
		format!("tern-{}", self.local)
	}

	/// The address a browser opens once for `rest` (a path, query and
	/// fragment) of this port.
	///
	/// # Errors
	/// No randomness is to be had.
	fn ticket(&self, rest: &str) -> io::Result<String> {
		let host = match self.name.as_str() {
			"::1" if self.v6 => "[::1]",
			"::1" => "127.0.0.1",
			name => name,
		};
		let at = format!("http://{host}:{}", self.local);
		let token = token()?;
		let opens = format!("{at}{GATE}{token}");
		let mut tickets = self.tickets.lock();
		if tickets.len() == MAX_TICKETS {
			tickets.pop_front();
		}
		tickets.push_back(Ticket { token, page: format!("{at}{}", plain(rest)) });
		Ok(opens)
	}

	/// The answer to request head `head` when it brings a ticket, used up
	/// with it: the cookie, and on to the page. `None` for any other.
	fn admitted(&self, head: &[u8]) -> Option<String> {
		let given = request_target(head)?.strip_prefix(GATE)?;
		let mut tickets = self.tickets.lock();
		let at = tickets
			.iter()
			.position(|ticket| token_matches(given, &ticket.token))?;
		let ticket = tickets.remove(at)?;
		// Lax: a page the user follows back from another site (a sign-in, say)
		// still gets through, and nothing another site loads by itself does.
		Some(admission(&ticket.page, &self.cookie(), &self.secret, "Lax"))
	}
}

impl Origin {
	/// Readies `url`, a page of the host's `localhost` ([`forwardable`]), for
	/// the default browser, forwarding its port the first time.
	///
	/// # Errors
	/// It is no such page, or no loopback port or randomness is to be had.
	pub(in crate::daemon::remote) fn forward_page(
		self: &Arc<Self>,
		url: &str,
	) -> io::Result<LocalPage> {
		let (name, port, rest) = loopback_target(url).ok_or(io::ErrorKind::InvalidInput)?;
		let (forward, fresh) = self.forward_outside(name, port)?;
		Ok(LocalPage { url: forward.ticket(&rest)?, port, local: forward.local, fresh })
	}

	/// The ports forwarded for the default browser, in the order they
	/// started.
	pub(in crate::daemon::remote) fn forwarded(&self) -> Vec<ForwardedPort> {
		self
			.outside
			.lock()
			.iter()
			.map(|f| ForwardedPort { name: f.name.clone(), port: f.port, local: f.local })
			.collect()
	}

	/// Stops forwarding `port`: its listeners here close, and so do the
	/// connections open through it. Nothing when it is not forwarded.
	pub(in crate::daemon::remote) fn stop_forward(&self, port: &ForwardedPort) {
		for stopped in self
			.outside
			.lock()
			.extract_if(.., |f| f.local == port.local && f.port == port.port && f.name == port.name)
		{
			stopped.stopped.send_replace(true);
			tracing::debug!(port = port.port, local = port.local, "stopped forwarding a port");
		}
	}

	/// The forward of the host's `name:port`, and whether this started it.
	///
	/// # Errors
	/// No loopback port or randomness is to be had.
	fn forward_outside(
		self: &Arc<Self>,
		name: String,
		port: u16,
	) -> io::Result<(Arc<Forward>, bool)> {
		let mut outside = self.outside.lock();
		if let Some(forward) = outside.iter().find(|f| f.port == port && f.name == name) {
			return Ok((Arc::clone(forward), false));
		}
		let (local, listeners) = bind(port).or_else(|error| {
			tracing::debug!(port, error = %error, "the port is not free here");
			bind_any()
		})?;
		let forward = Arc::new(Forward {
			name,
			port,
			local,
			v6: listeners.len() > 1,
			secret: token()?,
			tickets: Mutex::default(),
			stopped: watch::Sender::new(false),
		});
		for listener in listeners {
			let at = listener.local_addr()?;
			let (origin, serving) = (Arc::clone(self), Arc::clone(&forward));
			let taking = accept(listener, at, self.relisten.subscribe(), move |client| {
				Arc::clone(&serving).until_stopped(serve(
					client,
					Arc::clone(&origin),
					Arc::clone(&serving),
				))
			});
			self.runtime.spawn(tracing::Instrument::instrument(
				Arc::clone(&forward).until_stopped(taking),
				tracing::debug_span!("browser_forward", port),
			));
		}
		tracing::debug!(port, local, "forwarding a port for the default browser");
		outside.push(Arc::clone(&forward));
		Ok((forward, true))
	}
}

/// Serves one connection to `forward`: a ticket gets its page's redirect,
/// a request with the cookie goes on to the host, anything else is refused.
async fn serve(mut client: TcpStream, origin: Arc<Origin>, forward: Arc<Forward>) {
	let Ok(Ok((head, rest))) = tokio::time::timeout(HEAD_WAIT, pages::read_head(&mut client)).await
	else {
		return;
	};
	if let Some(answer) = forward.admitted(&head) {
		let _ = client.write_all(answer.as_bytes()).await;
		return;
	}
	if !carries(&head, &forward.cookie(), &forward.secret) {
		tracing::debug!(port = forward.port, "connection without the secret refused");
		let _ = client
			.write_all(Status::Forbidden.response().as_bytes())
			.await;
		return;
	}
	relay(client, &head, rest, &origin.tunnels, &forward.name, forward.port).await;
}

/// Listeners on loopback port `port`, which nothing on this machine uses:
/// on `127.0.0.1`, then on `[::1]` where there is one.
///
/// # Errors
/// Something uses the port, or this user may not.
fn bind(port: u16) -> io::Result<(u16, Vec<std::net::TcpListener>)> {
	// macOS and Windows let a loopback address take a port a server holds on
	// every address, whose local connections would come here from then on:
	// only every address failing to bind tells.
	for any in [
		SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
		SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
	] {
		if let Err(error) = socket(any).and_then(|socket| socket.bind(any))
			&& taken(&error)
		{
			return Err(error);
		}
	}
	listen(port)
}

/// Listeners as [`bind`]'s, on a port the system picks.
///
/// # Errors
/// None is free on both addresses.
fn bind_any() -> io::Result<(u16, Vec<std::net::TcpListener>)> {
	let mut tried = listen(0);
	for _ in 1..TRIES {
		if tried.is_ok() {
			break;
		}
		tried = listen(0);
	}
	tried
}

/// Listens on loopback port `port` (0: one the system picks).
///
/// # Errors
/// It is taken on either address, or this user may not use it.
fn listen(port: u16) -> io::Result<(u16, Vec<std::net::TcpListener>)> {
	let v4 = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
	v4.set_nonblocking(true)?;
	let port = v4.local_addr()?.port();
	let mut listeners = vec![v4];
	match std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, port)) {
		Ok(v6) => {
			v6.set_nonblocking(true)?;
			listeners.push(v6);
		},
		Err(error) if taken(&error) => return Err(error),
		Err(error) => tracing::debug!(error = %error, "no IPv6 loopback here"),
	}
	Ok((port, listeners))
}

/// Whether binding failed for the port, rather than for want of the
/// address's family.
fn taken(error: &io::Error) -> bool {
	matches!(error.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied)
}

/// `rest` of an address with what a header cannot hold as it is
/// percent-encoded.
fn plain(rest: &str) -> String {
	let mut out = String::with_capacity(rest.len());
	for byte in rest.bytes() {
		if byte.is_ascii_graphic() {
			out.push(char::from(byte));
		} else {
			escape(&mut out, byte);
		}
	}
	out
}

/// Appends `byte` percent-encoded.
fn escape(out: &mut String, byte: u8) {
	let _ = write!(out, "%{byte:02X}");
}

#[cfg(test)]
mod tests {
	use std::sync::Weak;

	use tokio::io::AsyncReadExt as _;

	use super::*;

	fn runtime() -> tokio::runtime::Runtime {
		tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("runtime")
	}

	fn origin(rt: &tokio::runtime::Runtime) -> Arc<Origin> {
		Origin::start(rt.handle().clone(), Weak::new(), stencil_thread::Wake::Noop).expect("starts")
	}

	/// What the server at `at` answers a `GET` of `target` with, with
	/// `cookie` if any.
	async fn get(at: SocketAddr, target: &str, cookie: Option<&str>) -> String {
		let mut stream = TcpStream::connect(at).await.expect("it listens");
		let cookie = cookie.map_or_else(String::new, |c| format!("Cookie: {c}\r\n"));
		let request = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n{cookie}\r\n");
		stream.write_all(request.as_bytes()).await.expect("request");
		let mut answer = String::new();
		stream.read_to_string(&mut answer).await.expect("an answer");
		answer
	}

	/// The value of `answer`'s header `name`.
	fn header<'a>(answer: &'a str, name: &str) -> &'a str {
		answer
			.lines()
			.find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
			.unwrap_or_else(|| panic!("no {name}: {answer}"))
	}

	/// The path of `url`, which `at` starts.
	fn path<'a>(url: &'a str, at: &str) -> &'a str {
		url.strip_prefix(at)
			.unwrap_or_else(|| panic!("{url} is not at {at}"))
	}

	#[test]
	fn a_ticket_opens_its_page_once_and_nothing_else_gets_in() {
		let rt = runtime();
		let origin = origin(&rt);
		let free = listen(0).expect("a free port").0;
		let page = origin
			.forward_page(&format!("http://localhost:{free}/a b?q=1&r=\u{e9}#top"))
			.expect("forwarded");
		let at = format!("http://localhost:{}", page.local);
		let here = SocketAddr::from((Ipv4Addr::LOCALHOST, page.local));
		rt.block_on(async {
			let refused = "HTTP/1.1 403 ";
			assert!(get(here, "/", None).await.starts_with(refused), "no secret");
			let guess = format!("{GATE}{}", "0".repeat(32));
			assert!(get(here, &guess, None).await.starts_with(refused), "a guessed ticket");

			let opened = get(here, path(&page.url, &at), None).await;
			assert!(opened.starts_with("HTTP/1.1 303 "), "{opened}");
			assert_eq!(header(&opened, "Location"), format!("{at}/a%20b?q=1&r=%C3%A9#top"));
			let cookie = header(&opened, "Set-Cookie");
			let (cookie, rules) = cookie.split_once("; ").expect("its rules");
			assert!(rules.contains("HttpOnly") && rules.contains("SameSite=Lax"), "{rules}");
			assert!(
				!page
					.url
					.contains(cookie.split_once('=').expect("a value").1),
				"{}",
				page.url
			);
			assert!(
				get(here, path(&page.url, &at), None)
					.await
					.starts_with(refused),
				"used up"
			);

			// The secret goes on to the link, which here is gone: no answer.
			assert_eq!(get(here, "/", Some(cookie)).await, "");
		});
	}

	#[test]
	fn a_port_keeps_its_number_unless_taken_and_is_forwarded_once() {
		let rt = runtime();
		let origin = origin(&rt);
		let free = listen(0).expect("a free port").0;
		let page = origin
			.forward_page(&format!("http://localhost:{free}/a"))
			.expect("forwarded");
		assert_eq!((page.port, page.local, page.fresh), (free, free, true));
		let again = origin
			.forward_page(&format!("http://LOCALHOST:{free}/b"))
			.expect("forwarded");
		assert_eq!((again.local, again.fresh), (free, false));
		assert_ne!(again.url, page.url, "a ticket each");

		// A server here on every address, or on one loopback address alone,
		// keeps its port.
		let every = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("bind");
		let alone = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
		let v6 = std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).ok();
		for held in [Some(every), Some(alone), v6].into_iter().flatten() {
			let port = held.local_addr().expect("addr").port();
			let page = origin
				.forward_page(&format!("http://127.0.0.1:{port}/"))
				.expect("forwarded elsewhere");
			assert!(page.fresh && page.local != port, "{page:?}");
			let at = format!("http://127.0.0.1:{}{GATE}", page.local);
			assert!(page.url.starts_with(&at), "{page:?}");
		}
	}

	#[test]
	fn forwards_listen_on_loopback_alone_where_localhost_resolves() {
		let rt = runtime();
		let _inside = rt.enter();
		let (port, listeners) = listen(0).expect("a free port");
		let at: Vec<_> = listeners
			.iter()
			.map(|l| l.local_addr().expect("addr"))
			.collect();
		assert!(
			at.iter()
				.all(|at| at.ip().is_loopback() && at.port() == port),
			"{at:?}"
		);
		assert!(at[0].is_ipv4());
	}

	#[test]
	fn only_plain_http_loopback_pages_forward() {
		for url in ["http://localhost:5173/", "http://127.0.0.1:80", "http://[::1]:3000/x?y"] {
			assert!(forwardable(url), "{url}");
		}
		for url in [
			"https://localhost:5173/",
			"http://localhost@example.com/",
			"http://localhost.example.com/",
			"http://192.168.1.2:5173/",
			"http://0.0.0.0:5173/",
		] {
			assert!(!forwardable(url), "{url}");
		}
	}
}
