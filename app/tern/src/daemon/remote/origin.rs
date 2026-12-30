//! A remote host's files and `localhost` for this machine's web views: a
//! browser block or inline page of a pane on the host shows `file://` and
//! `http://localhost:N` addresses as written, and its web view loads them
//! from the host ([`PageRoute`], a [`WebRoute`]).
//!
//! The link runs an HTTP server on this machine's loopback for each
//! (`127.0.0.1`, [`Origin`]); the web view loads that instead, on every
//! platform (iOS and Android, whose web views take no proxy, too):
//! - **Files**: `file:///dir/page.html` loads as `http://127.0.0.1:P/<grant>/page.html`,
//!   the grant a random token standing for the page's folder on the host. The
//!   server reads what the page asks for there through the host's file hub, as
//!   file blocks read files ([`FileAsk`]: the window fetches it), with a media
//!   type by extension; pages beside it, their styles, scripts, ES modules and
//!   images resolve by relative address under the same grant. Nothing outside
//!   the folder (and its subfolders) is served: `..` cannot climb out of it,
//!   and a grant no address of the app's named is refused.
//! - **`localhost`**: `http://localhost:N/x` (or `127.0.0.1`, `[::1]`) loads as
//!   `http://127.0.0.1:Q/x`, a listener of its own for each host port, whose
//!   connections go over the link to the host's `localhost:N`
//!   ([`super::tunnel`], as the host's access policy forwards and Settings ›
//!   Hosts sends `localhost` there: `Settings::remote_localhost`). Each
//!   connection carries one request and its streamed response, or traffic both
//!   ways after a confirmed upgrade (WebSocket). Only connections from a page
//!   the app loaded get through: the address the web view loads first passes
//!   the link's secret ([`GATE`]) to the files server, answered with a cookie
//!   holding it and a redirect to the page on its port; a connection there
//!   whose first request carries no cookie is refused, so another program or
//!   user on this machine cannot reach the host's `localhost` through it.
//!   Neither the gate address nor its cookie is sent to the page's server.
//!
//! The user's own browser gets the host's `localhost` the same way on ports
//! of its own, one link at a time as the user picks them ([`outside`]).
//!
//! As the app comes back to the front, every one of these servers listens on
//! its port again ([`Origin::relisten`]): iOS reclaims a suspended app's
//! listening sockets, after which nothing reaches their ports.
//!
//! The web view reports the loopback addresses; the route maps them back
//! ([`WebRoute::shown`]), so the address bar, history and the session keep
//! the host's addresses. A page's own absolute links to `localhost` (written
//! in its HTML or scripts) still go to this machine's, and `https://localhost`
//! loads here as before: its certificate names the host, not a loopback port.

use std::{
	fmt::Write as _,
	io,
	net::{Ipv4Addr, SocketAddr},
	ops::Range,
	sync::{Arc, OnceLock, Weak},
	time::Duration,
};

use parking_lot::Mutex;
use stencil_webview::{WebAddresses, WebRoute};
use tokio::{
	io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt},
	net::{TcpListener, TcpSocket, TcpStream},
	runtime::Handle,
	sync::{oneshot, watch},
};

use super::pages::{self, Tunnels};
use crate::files::wire;

#[cfg(desktop)]
pub(super) mod outside;

/// The path on the files server a forwarded port's first address starts
/// with, then the link's secret and the port here: the page's own address
/// on that port follows.
pub(super) const GATE: &str = "/.tern-gate/";
/// The most a response head may take, status line and headers.
const MAX_HEAD: usize = 32 << 10;
/// How long a connection may take to send its request's head.
const HEAD_WAIT: Duration = Duration::from_secs(30);

/// A file a page asked the loopback server for: the window reads `range` of
/// the host's `path` through its file hub and hands the pieces back
/// ([`Self::piece`], [`Self::fail`]).
pub struct FileAsk {
	/// The file on the host.
	pub path:  String,
	/// The bytes asked for (`0..u64::MAX`: all).
	pub range: Range<u64>,
	/// Where the pieces go.
	reply:     flume::Sender<Piece>,
}

impl FileAsk {
	/// Hands over the next piece of the file: `bytes`, the file's whole
	/// `size`, and whether it is the `last`. Whether the page still reads
	/// it: once it hung up (a video seeking elsewhere, say), the rest of the
	/// file need not cross the link.
	#[must_use]
	pub fn piece(&self, bytes: bytes::Bytes, size: u64, last: bool) -> bool {
		self.reply.send(Piece::Bytes { bytes, size, last }).is_ok()
	}

	/// The file could not be read.
	pub fn fail(&self, error: wire::Error) {
		let _ = self.reply.send(Piece::Failed(error));
	}
}

/// What the window answers a [`FileAsk`] with.
#[derive(Debug)]
enum Piece {
	/// The next bytes, the file's size, whether they are the last.
	Bytes { bytes: bytes::Bytes, size: u64, last: bool },
	/// Why not.
	Failed(wire::Error),
}

/// What a link shares with its pages' routes: the two routes (with and
/// without `localhost`) and the loopback server once a page loads through
/// one.
#[derive(Default)]
pub(super) struct Origins {
	/// The routes, made the first time asked for: with forwarding, without.
	routes:            OnceLock<[WebAddresses; 2]>,
	/// The server, started for the first address mapped.
	pub(super) origin: Mutex<Option<Arc<Origin>>>,
	/// What wakes the window when a page asks for a file.
	pub(super) wake:   OnceLock<stencil_thread::Wake>,
}

impl Origins {
	/// The route of the link `tunnels` belongs to (`forward`: `localhost`
	/// too). `wake` wakes the window when a page asks for a file.
	pub(super) fn route(
		tunnels: &Arc<Tunnels>,
		forward: bool,
		wake: impl FnOnce() -> stencil_thread::Wake,
	) -> WebAddresses {
		let origins = tunnels.origins();
		let _ = origins.wake.get_or_init(wake);
		let [with, without] = origins.routes.get_or_init(|| {
			let route = |forward| {
				WebAddresses(Arc::new(PageRoute { tunnels: Arc::downgrade(tunnels), forward }))
			};
			[route(true), route(false)]
		});
		if forward {
			with.clone()
		} else {
			without.clone()
		}
	}

	/// The server, if started.
	pub(super) fn started(&self) -> Option<Arc<Origin>> {
		self.origin.lock().clone()
	}

	/// The app came back to the front: the loopback servers listen again
	/// ([`Origin::relisten`]).
	pub(super) fn relisten(&self) {
		if let Some(origin) = self.started() {
			origin.relisten();
		}
	}

	/// The files pages asked for since the last call.
	pub(super) fn asks(&self) -> Vec<FileAsk> {
		self
			.started()
			.map_or_else(Vec::new, |origin| origin.taken.try_iter().collect())
	}
}

/// A link's [`WebRoute`]: its host's files, and its `localhost` when
/// `forward`.
struct PageRoute {
	/// The link's tunnels.
	tunnels: Weak<Tunnels>,
	/// Whether its `localhost` is the host's: the window's settings say so
	/// ([`RemoteLocalhost::Host`]) and the host's access policy forwards
	/// connections.
	///
	/// [`RemoteLocalhost::Host`]: crate::settings::RemoteLocalhost::Host
	forward: bool,
}

impl WebRoute for PageRoute {
	fn load(&self, shown: &str) -> Option<String> {
		let tunnels = self.tunnels.upgrade()?;
		let origin = tunnels
			.origin()
			.inspect_err(|error| tracing::warn!(error = %error, "cannot start the page origin"))
			.ok()?;
		origin.load(shown, self.forward)
	}

	fn shown(&self, loaded: &str) -> Option<String> {
		self.tunnels.upgrade()?.origins().started()?.shown(loaded)
	}
}

/// A folder of the host a page may read, under its token.
struct Grant {
	/// The token (hex).
	token: String,
	/// The folder, ending in `/`.
	root:  String,
}

/// A port of the host's `localhost` forwarded to a loopback port here.
struct Forwarded {
	/// The name the page wrote (`localhost`, `127.0.0.1`, `::1`).
	name:  String,
	/// The host's port.
	port:  u16,
	/// The loopback port here.
	local: u16,
}

/// The loopback server of a link's pages (see the module docs).
pub(super) struct Origin {
	/// The link's runtime.
	runtime:  Handle,
	/// The link's tunnels, for forwarded ports.
	tunnels:  Weak<Tunnels>,
	/// The files server's port.
	port:     u16,
	/// The secret a forwarded port's pages pass ([`GATE`]), hex.
	secret:   String,
	/// The folders pages may read.
	grants:   Mutex<Vec<Grant>>,
	/// The ports forwarded.
	forwards: Mutex<Vec<Forwarded>>,
	/// The ports forwarded for the default browser.
	#[cfg(desktop)]
	outside:  Mutex<Vec<Arc<outside::Forward>>>,
	/// Files asked for, for the window.
	asks:     flume::Sender<FileAsk>,
	/// The window's end.
	taken:    flume::Receiver<FileAsk>,
	/// Wakes the window.
	wake:     stencil_thread::Wake,
	/// Counts the asks to listen again, each server watching it
	/// ([`Self::relisten`]).
	relisten: watch::Sender<u64>,
}

impl Origin {
	/// Starts the files server on `runtime`, for the link of `tunnels`.
	///
	/// # Errors
	/// No loopback port or randomness is to be had.
	pub(super) fn start(
		runtime: Handle,
		tunnels: Weak<Tunnels>,
		wake: stencil_thread::Wake,
	) -> io::Result<Arc<Self>> {
		let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
		listener.set_nonblocking(true)?;
		let at = listener.local_addr()?;
		let (asks, taken) = flume::unbounded();
		let origin = Arc::new(Self {
			port: at.port(),
			secret: token()?,
			runtime,
			tunnels,
			grants: Mutex::default(),
			forwards: Mutex::default(),
			#[cfg(desktop)]
			outside: Mutex::default(),
			asks,
			taken,
			wake,
			relisten: watch::Sender::new(0),
		});
		let serving = Arc::clone(&origin);
		origin.runtime.spawn(tracing::Instrument::instrument(
			accept(listener, at, origin.relisten.subscribe(), move |client| {
				serve_file(client, Arc::clone(&serving))
			}),
			tracing::debug_span!("page_files"),
		));
		tracing::debug!(port = origin.port, "page origin listening");
		Ok(origin)
	}

	/// Has each of its loopback servers close its listener and listen on the
	/// same port again, so the web views' addresses stay good: iOS reclaims
	/// a suspended app's listening sockets (Apple's TN2277), and a reclaimed
	/// one takes no more connections, nor says so.
	pub(super) fn relisten(&self) {
		self
			.relisten
			.send_modify(|asks| *asks = asks.wrapping_add(1));
	}

	/// Whether `host:port` is one of its loopback servers.
	pub(super) fn serves(&self, host: &str, port: u16) -> bool {
		matches!(host, "127.0.0.1" | "localhost")
			&& (port == self.port || self.forwards.lock().iter().any(|f| f.local == port))
	}

	/// What a web view loads for `url` (see the module docs): a `file:`
	/// address's loopback one, and with `forward` a `localhost` one's;
	/// `None` for anything else.
	fn load(self: &Arc<Self>, url: &str, forward: bool) -> Option<String> {
		if let Some((root, tail)) = file_target(url) {
			let token = self.grant(root).ok()?;
			return Some(format!("http://127.0.0.1:{}/{token}/{tail}", self.port));
		}
		let (name, port, rest) = loopback_target(url).filter(|_| forward)?;
		if self.serves(&name, port) {
			// Already one of its own.
			return None;
		}
		let local = self
			.forward(name, port)
			.inspect_err(|error| tracing::warn!(error = %error, "cannot forward a port"))
			.ok()?;
		Some(format!("http://127.0.0.1:{}{GATE}{}/{local}{rest}", self.port, self.secret))
	}

	/// The address the app shows for `url`, one of its loopback ones a web
	/// view reported (see [`Self::load`]); `None` for any other.
	fn shown(&self, url: &str) -> Option<String> {
		let rest = strip_ascii_prefix(url, "http://127.0.0.1:")?;
		let at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
		let port: u16 = rest[..at].parse().ok()?;
		let rest = &rest[at..];
		let (port, rest) = if port != self.port {
			(port, rest)
		} else if let Some(opened) = gated(rest, &self.secret) {
			opened
		} else {
			let rest = rest.strip_prefix('/')?;
			let (token, tail) = rest.split_once('/').unwrap_or((rest, ""));
			let grants = self.grants.lock();
			let grant = grants.iter().find(|g| g.token == token)?;
			let lead = if grant.root.starts_with('/') {
				"file://"
			} else {
				"file:///"
			};
			return Some(format!("{lead}{}{tail}", encode_path(&grant.root)));
		};
		let forwards = self.forwards.lock();
		let f = forwards.iter().find(|f| f.local == port)?;
		let name = if f.name.contains(':') {
			format!("[{}]", f.name)
		} else {
			f.name.clone()
		};
		let port = if f.port == 80 {
			String::new()
		} else {
			format!(":{}", f.port)
		};
		let rest = if rest.starts_with('/') {
			rest.to_owned()
		} else {
			format!("/{rest}")
		};
		Some(format!("http://{name}{port}{rest}"))
	}

	/// The token of folder `root` (ending in `/`), made the first time.
	///
	/// # Errors
	/// No randomness is to be had.
	fn grant(&self, root: String) -> io::Result<String> {
		let mut grants = self.grants.lock();
		if let Some(grant) = grants.iter().find(|g| g.root == root) {
			return Ok(grant.token.clone());
		}
		let token = token()?;
		grants.push(Grant { token: token.clone(), root });
		Ok(token)
	}

	/// The folder (ending in `/`) of grant `token`.
	fn root(&self, token: &str) -> Option<String> {
		let grants = self.grants.lock();
		grants
			.iter()
			.find(|g| token_matches(token, &g.token))
			.map(|g| g.root.clone())
	}

	/// The loopback port forwarding the host's `name:port`, started the
	/// first time.
	///
	/// # Errors
	/// No loopback port is to be had.
	fn forward(self: &Arc<Self>, name: String, port: u16) -> io::Result<u16> {
		let mut forwards = self.forwards.lock();
		if let Some(f) = forwards
			.iter()
			.find(|f| f.port == port && f.name.eq_ignore_ascii_case(&name))
		{
			return Ok(f.local);
		}
		let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
		listener.set_nonblocking(true)?;
		let at = listener.local_addr()?;
		let local = at.port();
		let origin = Arc::clone(self);
		let target = name.clone();
		self.runtime.spawn(tracing::Instrument::instrument(
			accept(listener, at, self.relisten.subscribe(), move |client| {
				serve_forward(client, Arc::clone(&origin), target.clone(), port)
			}),
			tracing::debug_span!("page_forward", port),
		));
		tracing::debug!(port, local, "forwarding a port of the host's localhost");
		forwards.push(Forwarded { name, port, local });
		Ok(local)
	}

	/// The cookie a forwarded port's pages carry the secret in: the link's
	/// own (cookies are per address, not per port).
	fn cookie(&self) -> String {
		format!("tern-{}", self.port)
	}

	/// The files server's answer to request head `head` when it asks for
	/// the gate address of one of its forwarded ports ([`GATE`]): the cookie
	/// that port lets through, and on to the page there (never to another
	/// site). `None` for any other request.
	fn opened(&self, head: &[u8]) -> Option<String> {
		let (local, rest) = gated(request_target(head)?, &self.secret)?;
		if !self.forwards.lock().iter().any(|f| f.local == local) {
			return None;
		}
		let page = format!("http://127.0.0.1:{local}/{}", rest.trim_start_matches('/'));
		Some(admission(&page, &self.cookie(), &self.secret, "Strict"))
	}
}

/// The target of request head `head`; `None` when it is no request, or one
/// whose target holds what no header may.
fn request_target(head: &[u8]) -> Option<&str> {
	let line = std::str::from_utf8(split_crlf_lines(head).next()?).ok()?;
	let target = line.split(' ').nth(1)?;
	target
		.bytes()
		.all(|b| !b.is_ascii_control())
		.then_some(target)
}

/// The answer letting a browser in: cookie `cookie` holding `secret`, sent
/// back as `same_site` says, and on to `page`.
fn admission(page: &str, cookie: &str, secret: &str, same_site: &str) -> String {
	format!(
		"HTTP/1.1 303 See Other\r\nLocation: {page}\r\nSet-Cookie: {cookie}={secret}; Path=/; \
		 HttpOnly; SameSite={same_site}\r\nCache-Control: no-store\r\nContent-Length: \
		 0\r\nConnection: close\r\n\r\n"
	)
}

/// The port here and the page's address on it (its path, query and
/// fragment, as written) of gate address `target` with secret `secret`
/// (`/.tern-gate/<secret>/<port>/x`, see [`GATE`]); `None` for any other
/// address, or another secret.
fn gated<'a>(target: &'a str, secret: &str) -> Option<(u16, &'a str)> {
	let rest = target.strip_prefix(GATE)?;
	if !token_matches(rest.get(..secret.len())?, secret) {
		return None;
	}
	let rest = rest[secret.len()..].strip_prefix('/')?;
	let at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
	Some((rest[..at].parse().ok()?, &rest[at..]))
}

/// A random token: 16 bytes, hex.
///
/// # Errors
/// No randomness is to be had.
fn token() -> io::Result<String> {
	let mut bytes = [0u8; 16];
	getrandom::fill(&mut bytes).map_err(io::Error::other)?;
	Ok(stencil_encoding::hex::encode(&bytes))
}

/// Whether `given` is `token`, in time independent of where they differ.
pub(super) fn token_matches(given: impl AsRef<[u8]>, token: impl AsRef<[u8]>) -> bool {
	let (given, token) = (given.as_ref(), token.as_ref());
	given.len() == token.len()
		&& given
			.iter()
			.zip(token)
			.fold(0u8, |diff, (a, b)| diff | (a ^ b))
			== 0
}

/// `text` after `prefix`, matched without regard to ASCII case.
fn strip_ascii_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
	text
		.get(..prefix.len())
		.filter(|head| head.eq_ignore_ascii_case(prefix))
		.map(|_| &text[prefix.len()..])
}

/// The folder (decoded, ending in `/`) of a `file:` address on the host, and
/// what follows it as written (the file's name, query and fragment);
/// `None` for any other address, and a file on another server
/// (`file://server/…`). A Windows drive's path (`file:///C:/x`) is `C:/x`.
fn file_target(url: &str) -> Option<(String, &str)> {
	let rest = strip_ascii_prefix(url, "file://")?;
	let at = rest.find('/')?;
	let (authority, rest) = rest.split_at(at);
	if !(authority.is_empty() || authority.eq_ignore_ascii_case("localhost")) {
		return None;
	}
	let end = rest.find(['?', '#']).unwrap_or(rest.len());
	let slash = rest[..end].rfind('/')?;
	let (folder, tail) = (&rest[..=slash], &rest[slash + 1..]);
	let folder = stencil_encoding::percent::decode_str(folder)?;
	let drive = folder.as_bytes();
	let folder = if drive.len() >= 3 && drive[1].is_ascii_alphabetic() && drive[2] == b':' {
		folder[1..].to_owned()
	} else {
		folder.into_owned()
	};
	Some((folder, tail))
}

/// The name and port of an `http:` address on the loopback (`localhost`,
/// `127.0.0.1`, `[::1]`; port 80 when it names none), and its path, query
/// and fragment (`/` when empty); `None` for any other.
fn loopback_target(url: &str) -> Option<(String, u16, String)> {
	let rest = strip_ascii_prefix(url, "http://")?;
	let at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
	let (authority, path) = rest.split_at(at);
	let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
	let (name, port) = if let Some(v6) = authority.strip_prefix('[') {
		let (name, after) = v6.split_once(']')?;
		(name, after.strip_prefix(':'))
	} else {
		match authority.split_once(':') {
			Some((name, port)) => (name, Some(port)),
			None => (authority, None),
		}
	};
	let name = name.to_ascii_lowercase();
	if !matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1") {
		return None;
	}
	let port = match port {
		Some(port) => port.parse().ok().filter(|&p| p != 0)?,
		None => 80,
	};
	let path = if path.starts_with('/') {
		path.to_owned()
	} else {
		format!("/{path}")
	};
	Some((name, port, path))
}

/// `path` with what an address's path cannot hold as it is
/// percent-encoded.
fn encode_path(path: &str) -> String {
	let mut out = String::with_capacity(path.len());
	for byte in path.bytes() {
		let plain = byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&byte);
		if plain {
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

/// Why the files server answers no file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
	/// Not a request it serves (400).
	Bad,
	/// Outside what the page may read (403).
	Forbidden,
	/// No such file (404).
	NotFound,
	/// A method other than `GET` and `HEAD` (405).
	Method,
	/// A range past the file's end (416).
	Range(u64),
	/// The window could not read it (500).
	Failed,
}

impl Status {
	/// The response saying so; the connection closes behind it.
	fn response(self) -> String {
		let (line, extra) = match self {
			Self::Bad => ("400 Bad Request", String::new()),
			Self::Forbidden => ("403 Forbidden", String::new()),
			Self::NotFound => ("404 Not Found", String::new()),
			Self::Method => ("405 Method Not Allowed", String::from("Allow: GET, HEAD\r\n")),
			Self::Range(size) => {
				("416 Range Not Satisfiable", format!("Content-Range: bytes */{size}\r\n"))
			},
			Self::Failed => ("500 Internal Server Error", String::new()),
		};
		format!("HTTP/1.1 {line}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n")
	}

	/// The status of a file the hub could not read.
	const fn of(error: &wire::Error) -> Self {
		match error {
			wire::Error::NotFound | wire::Error::Directory | wire::Error::NotFile => Self::NotFound,
			wire::Error::Denied => Self::Forbidden,
			_ => Self::Failed,
		}
	}
}

/// A request to the files server.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
	/// `HEAD`: no body.
	head:  bool,
	/// The file on the host.
	path:  String,
	/// The `Range` asked for: first byte, and the last (inclusive) if
	/// named.
	range: Option<(u64, Option<u64>)>,
}

impl Asked {
	/// The bytes to ask the hub for.
	fn hub_range(&self) -> Range<u64> {
		match self.range {
			_ if self.head => 0..0,
			Some((first, last)) => first..last.map_or(u64::MAX, |l| l.saturating_add(1)),
			None => 0..u64::MAX,
		}
	}

	/// The response head for a file of `size` bytes named `self.path`.
	///
	/// # Errors
	/// The range starts past its end.
	fn head(&self, size: u64) -> Result<String, Status> {
		let kind = content_type(&self.path);
		let (status, len, range) = match self.range {
			Some((first, last)) if !self.head && size > 0 => {
				if first >= size {
					return Err(Status::Range(size));
				}
				let last = last.map_or(size - 1, |l| l.min(size - 1));
				let range = format!("Content-Range: bytes {first}-{last}/{size}\r\n");
				("206 Partial Content", last - first + 1, range)
			},
			_ => ("200 OK", size, String::new()),
		};
		Ok(format!(
			"HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: \
			 {len}\r\n{range}Accept-Ranges: bytes\r\nCache-Control: \
			 no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
		))
	}
}

/// Request head `head` to the files server, its file resolved under the
/// grant its path starts with (`root` gives a token's folder).
fn parse(head: &[u8], root: impl FnOnce(&str) -> Option<String>) -> Result<Asked, Status> {
	let head = std::str::from_utf8(head).map_err(|_| Status::Bad)?;
	let mut lines = head.split("\r\n").take_while(|line| !line.is_empty());
	let mut first = lines.next().ok_or(Status::Bad)?.split(' ');
	let (Some(method), Some(target), Some(_), None) =
		(first.next(), first.next(), first.next(), first.next())
	else {
		return Err(Status::Bad);
	};
	let head = match method {
		"GET" => false,
		"HEAD" => true,
		_ => return Err(Status::Method),
	};
	let path = resolve(target, root)?;
	let range = lines
		.filter_map(|line| line.split_once(':'))
		.find(|(name, _)| name.trim().eq_ignore_ascii_case("range"))
		.and_then(|(_, value)| byte_range(value.trim()));
	Ok(Asked { head, path, range })
}

/// The file on the host request target `target` (`/<token>/<path>`, any
/// query dropped) names, under the folder `root` gives its token: a folder
/// itself names its `index.html`. A segment climbing out (`..`) or holding
/// a separator once decoded is refused, and so is a token without a folder.
fn resolve(target: &str, root: impl FnOnce(&str) -> Option<String>) -> Result<String, Status> {
	let path = target.split(['?', '#']).next().unwrap_or_default();
	let path = path.strip_prefix('/').ok_or(Status::Bad)?;
	let (token, rest) = path.split_once('/').unwrap_or((path, ""));
	let mut out = root(token).ok_or(Status::Forbidden)?;
	let mut last = "";
	for segment in rest.split('/') {
		last = segment;
		let name = stencil_encoding::percent::decode_str(segment).ok_or(Status::Bad)?;
		match name.as_ref() {
			"" | "." => continue,
			".." => return Err(Status::Forbidden),
			name if name.contains(['/', '\\', '\0']) => return Err(Status::Forbidden),
			_ => {},
		}
		if !out.ends_with('/') {
			out.push('/');
		}
		out.push_str(&name);
	}
	if matches!(last, "" | ".") {
		if !out.ends_with('/') {
			out.push('/');
		}
		out.push_str("index.html");
	}
	Ok(out)
}

/// The single range a `Range` header's `value` asks for (`bytes=a-b`,
/// `bytes=a-`); `None` for any other (several ranges, a suffix), which is
/// answered whole.
fn byte_range(value: &str) -> Option<(u64, Option<u64>)> {
	let spec = strip_ascii_prefix(value, "bytes=")?.trim();
	if spec.contains(',') {
		return None;
	}
	let (first, last) = spec.split_once('-')?;
	let first = first.trim().parse().ok()?;
	let last = match last.trim() {
		"" => None,
		last => Some(last.parse().ok().filter(|&l: &u64| l >= first)?),
	};
	Some((first, last))
}

/// The HTTP type of a file requested from the remote origin.
fn content_type(path: &str) -> &'static str {
	stencil_filetype::http_content_type(path.as_ref())
}

/// Whether request head `head` to a forwarded port carries the secret
/// `secret` in cookie `cookie`: only then does its connection go on to the
/// host.
fn carries(head: &[u8], cookie: &str, secret: &str) -> bool {
	split_crlf_lines(head)
		.skip(1)
		.take_while(|line| !line.is_empty())
		.filter_map(split_request_header)
		.filter(|&(_, name, _)| name.eq_ignore_ascii_case(b"cookie"))
		.flat_map(|(_, _, value)| value.split(|&b| b == b';'))
		.filter_map(|pair| std::str::from_utf8(trim_ows(pair)).ok()?.split_once('='))
		.any(|(name, value)| name == cookie && token_matches(value, secret))
}

/// Whether cookie `name` is a gate's (`tern-<port>`): this one's, or that
/// of another port or link, which a browser sends to every loopback port.
fn is_gate_cookie(name: &[u8]) -> bool {
	name
		.strip_prefix(b"tern-")
		.is_some_and(|port| !port.is_empty() && port.iter().all(u8::is_ascii_digit))
}

/// How a forwarded request's HTTP body travels after its head so a connection
/// never forwards pipelined bytes past the end of that request's body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardBody {
	/// No request body (`Content-Length: 0` or neither length nor chunked
	/// framing).
	Empty,
	/// A `Content-Length` body of this many bytes.
	Fixed(u64),
	/// A `Transfer-Encoding: chunked` body (with optional earlier standard
	/// codings).
	Chunked,
}

/// Validated outbound request head and framing contract for
/// [`forward_connection`].
#[derive(Clone, Debug, PartialEq, Eq)]
struct ForwardedRequest {
	/// Rewritten HTTP/1.x request head bytes (gate cookie and hop-by-hop
	/// persistence removed).
	head:         Vec<u8>,
	/// Whether the request method was `HEAD` (so any response carries no body).
	head_request: bool,
	/// How the request body on `from_tcp` is delimited.
	body:         ForwardBody,
	/// Protocol tokens requested via `Upgrade` when `Connection: upgrade` is
	/// present; empty otherwise.
	upgrade:      Vec<Vec<u8>>,
}

/// How the host server's response head tells [`forward_connection`] to frame
/// what follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseHead {
	/// A `1xx` interim status other than `101`: passed through before the
	/// next response head.
	Informational,
	/// Verified `101 Switching Protocols` matching the request's `Upgrade`:
	/// passed through before unlocking raw bidirectional forwarding.
	Upgrade,
	/// A final response whose body ends after `Content-Length`, chunked
	/// framing, empty status (`HEAD`, `204`, `304`), or EOF.
	Final(DownBody),
}

/// How a final HTTP response body is delimited on [`forward_connection`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownBody {
	/// No body (`HEAD` request, `204`, `304`, or `Content-Length: 0`).
	Empty,
	/// A `Content-Length` body of this many bytes.
	Fixed(u64),
	/// `Transfer-Encoding: chunked`.
	Chunked,
	/// Wait for the upstream stream to reach EOF.
	CloseDelimited,
}

/// Trims optional HTTP whitespace (`SP` / `HTAB`) from both ends of `bytes`.
const fn trim_ows(mut bytes: &[u8]) -> &[u8] {
	while let Some((&first, rest)) = bytes.split_first() {
		if first == b' ' || first == b'\t' {
			bytes = rest;
		} else {
			break;
		}
	}
	trim_end_ows(bytes)
}

/// Trims optional HTTP whitespace (`SP` / `HTAB`) from the end of `bytes`.
const fn trim_end_ows(mut bytes: &[u8]) -> &[u8] {
	while let Some((&last, rest)) = bytes.split_last() {
		if last == b' ' || last == b'\t' {
			bytes = rest;
		} else {
			break;
		}
	}
	bytes
}

/// Whether `b` is a valid HTTP token character (`RFC 9110` §5.6.2).
const fn is_token_byte(b: u8) -> bool {
	matches!(
		b,
		b'!' | b'#'
			| b'$' | b'%'
			| b'&' | b'\''
			| b'*' | b'+'
			| b'-' | b'.'
			| b'^' | b'_'
			| b'`' | b'|'
			| b'~' | b'0'..=b'9'
			| b'a'..=b'z'
			| b'A'..=b'Z'
	)
}

/// Splits raw `head` bytes on `\r\n` without requiring UTF-8 in opaque header
/// values or reason phrases.
fn split_crlf_lines(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
	std::iter::from_fn(move || {
		if bytes.is_empty() {
			return None;
		}
		if let Some(pos) = bytes.windows(2).position(|w| w == b"\r\n") {
			let line = &bytes[..pos];
			bytes = &bytes[pos + 2..];
			Some(line)
		} else {
			let line = bytes;
			bytes = &[];
			Some(line)
		}
	})
}

/// Splits an HTTP/1.x request header line `(line, name, trimmed_value)`,
/// rejecting empty or whitespace-bearing field names and embedded CR/LF/NUL.
fn split_request_header(line: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
	if line.iter().any(|&b| matches!(b, b'\0' | b'\r' | b'\n')) {
		return None;
	}
	let colon = line.iter().position(|&b| b == b':')?;
	let name = &line[..colon];
	if name.is_empty() || !name.iter().copied().all(is_token_byte) {
		return None;
	}
	let value = trim_ows(&line[colon + 1..]);
	Some((line, name, value))
}

/// Whether comma-separated header `value` contains `needle` case-insensitively.
fn has_token_ci(value: &[u8], needle: &[u8]) -> bool {
	value
		.split(|&b| b == b',')
		.any(|item| trim_ows(item).eq_ignore_ascii_case(needle))
}

/// Parses an unsigned decimal integer strictly from non-empty ASCII digits.
fn parse_u64_ascii(bytes: &[u8]) -> Option<u64> {
	if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
		return None;
	}
	std::str::from_utf8(bytes).ok()?.parse::<u64>().ok()
}

/// Whether an `Upgrade` protocol token from the host response matches one
/// requested by the client (protocol name case-insensitive, version exact).
fn protocol_matches(requested: &[u8], responded: &[u8]) -> bool {
	fn split_protocol(proto: &[u8]) -> (&[u8], Option<&[u8]>) {
		match proto.iter().position(|&b| b == b'/') {
			Some(pos) => (&proto[..pos], Some(&proto[pos + 1..])),
			None => (proto, None),
		}
	}
	let (req_name, req_ver) = split_protocol(requested);
	let (resp_name, resp_ver) = split_protocol(responded);
	req_name.eq_ignore_ascii_case(resp_name) && req_ver == resp_ver
}

/// Whether `token` is a standard non-chunked `Transfer-Encoding` coding.
const fn is_known_non_chunked_coding(token: &[u8]) -> bool {
	token.eq_ignore_ascii_case(b"gzip")
		|| token.eq_ignore_ascii_case(b"x-gzip")
		|| token.eq_ignore_ascii_case(b"deflate")
		|| token.eq_ignore_ascii_case(b"compress")
		|| token.eq_ignore_ascii_case(b"x-compress")
}

/// Joins byte slices into `out` separated by `sep`.
fn push_joined_bytes(out: &mut Vec<u8>, parts: &[&[u8]], sep: &[u8]) {
	for (idx, part) in parts.iter().enumerate() {
		if idx > 0 {
			out.extend_from_slice(sep);
		}
		out.extend_from_slice(part);
	}
}

/// Request head `head` without the gates' cookies ([`is_gate_cookie`]: the
/// page's server never sees a secret), with persistent-connection headers
/// replaced by `Connection: close` for non-upgrade requests, plus whether the
/// request method is `HEAD`, how its body is framed, and any requested
/// `Upgrade` tokens (`Connection: upgrade` + non-empty `Upgrade`).
///
/// # Errors
/// [`Status::Bad`] if the request line or any header is malformed, or if it
/// carries conflicting or unsupported `Content-Length` / `Transfer-Encoding`
/// framing headers.
fn forward_head(head: &[u8]) -> Result<ForwardedRequest, Status> {
	let mut lines = split_crlf_lines(head);
	let first = lines.next().ok_or(Status::Bad)?;
	if first.iter().any(|&b| matches!(b, b'\0' | b'\r' | b'\n')) {
		return Err(Status::Bad);
	}
	let mut request_line = first.split(|&b| b == b' ');
	let (Some(method), Some(target), Some(version), None) =
		(request_line.next(), request_line.next(), request_line.next(), request_line.next())
	else {
		return Err(Status::Bad);
	};
	if method.is_empty()
		|| !method.iter().copied().all(is_token_byte)
		|| target.is_empty()
		|| version.len() != 8
		|| !version.starts_with(b"HTTP/1.")
		|| !version[7].is_ascii_digit()
	{
		return Err(Status::Bad);
	}
	let head_request = method == b"HEAD";
	let mut headers = Vec::new();
	for line in lines {
		if line.is_empty() {
			break;
		}
		headers.push(split_request_header(line).ok_or(Status::Bad)?);
	}

	let has_conn_upgrade = headers.iter().any(|&(_, name, value)| {
		name.eq_ignore_ascii_case(b"connection") && has_token_ci(value, b"upgrade")
	});
	let mut upgrade = Vec::new();
	if has_conn_upgrade {
		for &(_, name, value) in &headers {
			if name.eq_ignore_ascii_case(b"upgrade") {
				for item in value.split(|&b| b == b',') {
					let token = trim_ows(item);
					if !token.is_empty() {
						upgrade.push(token.to_vec());
					}
				}
			}
		}
	}
	let body = request_body_framing(&headers)?;

	let mut out = Vec::with_capacity(head.len() + 32);
	out.extend_from_slice(first);
	out.extend_from_slice(b"\r\n");
	for &(line, name, value) in &headers {
		if name.eq_ignore_ascii_case(b"cookie") {
			let kept: Vec<&[u8]> = value
				.split(|&b| b == b';')
				.map(trim_ows)
				.filter(|pair| !pair.is_empty())
				.filter(|pair| {
					pair
						.iter()
						.position(|&b| b == b'=')
						.is_none_or(|eq| !is_gate_cookie(trim_ows(&pair[..eq])))
				})
				.collect();
			if !kept.is_empty() {
				out.extend_from_slice(name);
				out.extend_from_slice(b": ");
				push_joined_bytes(&mut out, &kept, b"; ");
				out.extend_from_slice(b"\r\n");
			}
			continue;
		}
		if name.eq_ignore_ascii_case(b"keep-alive") || name.eq_ignore_ascii_case(b"proxy-connection")
		{
			continue;
		}
		if upgrade.is_empty() {
			if name.eq_ignore_ascii_case(b"connection") || name.eq_ignore_ascii_case(b"upgrade") {
				continue;
			}
		} else if name.eq_ignore_ascii_case(b"connection") {
			let kept: Vec<&[u8]> = value
				.split(|&b| b == b',')
				.map(trim_ows)
				.filter(|item| !item.is_empty() && !item.eq_ignore_ascii_case(b"keep-alive"))
				.collect();
			if !kept.is_empty() {
				out.extend_from_slice(name);
				out.extend_from_slice(b": ");
				push_joined_bytes(&mut out, &kept, b", ");
				out.extend_from_slice(b"\r\n");
			}
			continue;
		}
		out.extend_from_slice(line);
		out.extend_from_slice(b"\r\n");
	}
	if upgrade.is_empty() {
		out.extend_from_slice(b"Connection: close\r\n");
	}
	out.extend_from_slice(b"\r\n");
	Ok(ForwardedRequest { head: out, head_request, body, upgrade })
}

/// Request body framing derived from `Content-Length` and
/// `Transfer-Encoding` headers, rejecting ambiguous or unsupported framing.
fn request_body_framing(headers: &[(&[u8], &[u8], &[u8])]) -> Result<ForwardBody, Status> {
	let mut te_codings = Vec::new();
	let mut content_length: Option<u64> = None;
	for &(_, name, value) in headers {
		if name.eq_ignore_ascii_case(b"transfer-encoding") {
			for item in value.split(|&b| b == b',') {
				let coding = trim_ows(item);
				if coding.is_empty() {
					return Err(Status::Bad);
				}
				te_codings.push(coding);
			}
		} else if name.eq_ignore_ascii_case(b"content-length") {
			for item in value.split(|&b| b == b',') {
				let parsed = parse_u64_ascii(trim_ows(item)).ok_or(Status::Bad)?;
				if content_length.is_some_and(|prev| prev != parsed) {
					return Err(Status::Bad);
				}
				content_length = Some(parsed);
			}
		}
	}
	if !te_codings.is_empty() && content_length.is_some() {
		return Err(Status::Bad);
	}
	if let Some((&last, earlier)) = te_codings.split_last() {
		if !last.eq_ignore_ascii_case(b"chunked")
			|| !earlier.iter().copied().all(is_known_non_chunked_coding)
		{
			return Err(Status::Bad);
		}
		return Ok(ForwardBody::Chunked);
	}
	match content_length {
		Some(len) if len > 0 => Ok(ForwardBody::Fixed(len)),
		_ => Ok(ForwardBody::Empty),
	}
}

/// Rewrites an HTTP/1.x final response head so persistent connections are
/// replaced with `Connection: close` even when opaque header values or reason
/// phrases contain non-UTF-8 bytes, validates `101 Switching Protocols`
/// against `requested_upgrades`, and leaves `1xx` interim responses untouched.
fn close_response_head(
	head: &[u8],
	head_request: bool,
	requested_upgrades: &[Vec<u8>],
) -> io::Result<(Vec<u8>, ResponseHead)> {
	let mut lines = split_crlf_lines(head);
	let status_line = lines
		.next()
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing response status line"))?;
	if status_line.len() < 12
		|| !status_line.starts_with(b"HTTP/1.")
		|| !status_line[7].is_ascii_digit()
		|| status_line[8] != b' '
		|| (status_line.len() > 12 && status_line[12] != b' ')
	{
		return Err(io::Error::new(io::ErrorKind::InvalidData, "malformed response status line"));
	}
	let code = parse_u64_ascii(&status_line[9..12])
		.and_then(|n| u16::try_from(n).ok())
		.ok_or_else(|| {
			io::Error::new(io::ErrorKind::InvalidData, "malformed response status code")
		})?;

	let mut header_lines = Vec::new();
	let mut has_conn_upgrade = false;
	let mut resp_upgrades = Vec::new();
	let mut te_codings = Vec::new();
	let mut content_length: Option<u64> = None;
	let mut ambiguous_length = false;

	for line in lines {
		if line.is_empty() {
			break;
		}
		header_lines.push(line);
		let Some(colon) = line.iter().position(|&b| b == b':') else {
			continue;
		};
		let name = trim_ows(&line[..colon]);
		let value = trim_ows(&line[colon + 1..]);
		if name.eq_ignore_ascii_case(b"connection") {
			if has_token_ci(value, b"upgrade") {
				has_conn_upgrade = true;
			}
		} else if name.eq_ignore_ascii_case(b"upgrade") {
			for item in value.split(|&b| b == b',') {
				let proto = trim_ows(item);
				if !proto.is_empty() {
					resp_upgrades.push(proto);
				}
			}
		} else if name.eq_ignore_ascii_case(b"transfer-encoding") {
			for item in value.split(|&b| b == b',') {
				let coding = trim_ows(item);
				if !coding.is_empty() {
					te_codings.push(coding);
				}
			}
		} else if name.eq_ignore_ascii_case(b"content-length") {
			for item in value.split(|&b| b == b',') {
				if let Some(parsed) = parse_u64_ascii(trim_ows(item)) {
					if content_length.is_some_and(|prev| prev != parsed) {
						ambiguous_length = true;
					}
					content_length = Some(parsed);
				} else {
					ambiguous_length = true;
				}
			}
		}
	}

	if code == 101 {
		let valid_upgrade = !requested_upgrades.is_empty()
			&& has_conn_upgrade
			&& !resp_upgrades.is_empty()
			&& resp_upgrades.iter().all(|resp| {
				requested_upgrades
					.iter()
					.any(|req| protocol_matches(req, resp))
			});
		if valid_upgrade {
			return Ok((head.to_vec(), ResponseHead::Upgrade));
		}
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"unexpected or mismatched 101 switching protocols response",
		));
	}
	if (100..200).contains(&code) {
		return Ok((head.to_vec(), ResponseHead::Informational));
	}

	let mut out = Vec::with_capacity(head.len() + 24);
	out.extend_from_slice(status_line);
	out.extend_from_slice(b"\r\n");
	for line in header_lines {
		let hop_by_hop = line.iter().position(|&b| b == b':').is_some_and(|colon| {
			let name = trim_ows(&line[..colon]);
			name.eq_ignore_ascii_case(b"connection")
				|| name.eq_ignore_ascii_case(b"keep-alive")
				|| name.eq_ignore_ascii_case(b"proxy-connection")
		});
		if !hop_by_hop {
			out.extend_from_slice(line);
			out.extend_from_slice(b"\r\n");
		}
	}
	out.extend_from_slice(b"Connection: close\r\n\r\n");

	let body = if head_request || matches!(code, 204 | 304) {
		DownBody::Empty
	} else if let Some(&last_te) = te_codings.last() {
		if last_te.eq_ignore_ascii_case(b"chunked") {
			DownBody::Chunked
		} else {
			DownBody::CloseDelimited
		}
	} else if ambiguous_length {
		DownBody::CloseDelimited
	} else {
		match content_length {
			Some(0) => DownBody::Empty,
			Some(len) => DownBody::Fixed(len),
			None => DownBody::CloseDelimited,
		}
	};
	Ok((out, ResponseHead::Final(body)))
}

/// Takes `listener`'s connections (at loopback address `at`), each served on a
/// task of its own. Each ask to listen again (`relisten`, see
/// [`Origin::relisten`]) closes the listener and listens at `at` anew; if
/// that fails, the next ask tries again. Ends with the origin.
async fn accept<F, S>(
	listener: std::net::TcpListener,
	at: SocketAddr,
	mut relisten: watch::Receiver<u64>,
	serve: S,
) where
	S: Fn(TcpStream) -> F,
	F: Future<Output = ()> + Send + 'static,
{
	let port = at.port();
	let mut listener = TcpListener::from_std(listener)
		.inspect_err(|error| tracing::warn!(port, error = %error, "page origin cannot listen"))
		.ok();
	loop {
		let asked = match &listener {
			Some(live) => tokio::select! {
				accepted = live.accept() => {
					match accepted {
						Ok((client, _)) => {
							let _ = client.set_nodelay(true);
							tokio::spawn(serve(client));
						},
						Err(error) => {
							// Out of descriptors, most likely: wait for some to free up.
							tracing::debug!(kind = ?error.kind(), "page origin cannot accept");
							tokio::time::sleep(Duration::from_millis(100)).await;
						},
					}
					continue;
				},
				asked = relisten.changed() => asked,
			},
			None => relisten.changed().await,
		};
		if asked.is_err() {
			return;
		}
		// Closed first: the port is not shared.
		drop(listener.take());
		listener = listen(at)
			.inspect_err(|error| {
				tracing::warn!(port, error = %error, "page origin cannot listen again");
			})
			.ok();
		tracing::debug!(port, listening = listener.is_some(), "page origin listened again");
	}
}

/// A listener at loopback address `at`, which its own connections closed on
/// just now do not keep it from.
///
/// # Errors
/// Another socket holds the port.
fn listen(at: SocketAddr) -> io::Result<TcpListener> {
	let socket = socket(at)?;
	socket.bind(at)?;
	socket.listen(1024)
}

/// A socket to bind at `at`, which connections closed there do not keep it
/// from.
///
/// # Errors
/// This machine has no such addresses.
fn socket(at: SocketAddr) -> io::Result<TcpSocket> {
	let socket = if at.is_ipv4() {
		TcpSocket::new_v4()?
	} else {
		TcpSocket::new_v6()?
	};
	// Not on Windows, where it lets a socket take a port another holds.
	#[cfg(unix)]
	socket.set_reuseaddr(true)?;
	Ok(socket)
}

/// Serves one request to the files server: asks the window for the file
/// and streams what it hands back.
async fn serve_file(mut client: TcpStream, origin: Arc<Origin>) {
	let Ok(Ok((head, _))) =
		tokio::time::timeout(HEAD_WAIT, super::pages::read_head(&mut client)).await
	else {
		return;
	};
	if let Some(answer) = origin.opened(&head) {
		let _ = client.write_all(answer.as_bytes()).await;
		return;
	}
	let asked = match parse(&head, |token| origin.root(token)) {
		Ok(asked) => asked,
		Err(status) => {
			tracing::debug!(?status, "page file refused");
			let _ = client.write_all(status.response().as_bytes()).await;
			return;
		},
	};
	let (reply, pieces) = flume::unbounded();
	let ask = FileAsk { path: asked.path.clone(), range: asked.hub_range(), reply };
	if origin.asks.send(ask).is_err() {
		return;
	}
	origin.wake.wake();
	let mut started = false;
	loop {
		let piece = pieces.recv_async().await;
		let (bytes, size, last) = match piece {
			Ok(Piece::Bytes { bytes, size, last }) => (bytes, size, last),
			Ok(Piece::Failed(error)) if !started => {
				let status = Status::of(&error);
				tracing::debug!(?status, "page file unread");
				let _ = client.write_all(status.response().as_bytes()).await;
				return;
			},
			// Failed midway, or the window went: the response ends short.
			Ok(Piece::Failed(_)) | Err(_) => return,
		};
		if !started {
			started = true;
			let head = match asked.head(size) {
				Ok(head) => head,
				Err(status) => {
					let _ = client.write_all(status.response().as_bytes()).await;
					return;
				},
			};
			if client.write_all(head.as_bytes()).await.is_err() || asked.head {
				return;
			}
		}
		if client.write_all(&bytes).await.is_err() {
			return;
		}
		if last {
			let _ = client.shutdown().await;
			return;
		}
	}
}

/// Serves one connection to forwarded port `port` of the host's `name`:
/// its first request carrying the secret ([`carries`]), it strips the gates'
/// cookies and forces non-upgrade connections to close after that request so a
/// subsequent Keep-Alive or pipelined request never leaks the cookie.
async fn serve_forward(mut client: TcpStream, origin: Arc<Origin>, name: String, port: u16) {
	let Ok(Ok((head, rest))) = tokio::time::timeout(HEAD_WAIT, pages::read_head(&mut client)).await
	else {
		return;
	};
	if !carries(&head, &origin.cookie(), &origin.secret) {
		tracing::debug!(port, "forwarded connection without the secret refused");
		let _ = client
			.write_all(Status::Forbidden.response().as_bytes())
			.await;
		return;
	}
	relay(client, &head, rest, &origin.tunnels, &name, port).await;
}

/// Carries one admitted request (its head `head`, then `rest`) from
/// `client` to the host's `name:port` through `tunnels`, and the answer
/// back.
async fn relay(
	mut client: TcpStream,
	head: &[u8],
	rest: Vec<u8>,
	tunnels: &Weak<Tunnels>,
	name: &str,
	port: u16,
) {
	let req = match forward_head(head) {
		Ok(parsed) => parsed,
		Err(status) => {
			let _ = client.write_all(status.response().as_bytes()).await;
			return;
		},
	};
	let Some(tunnels) = tunnels.upgrade() else {
		return;
	};
	let (send, recv) = match tunnels.dial(name, port).await {
		Ok(stream) => stream,
		Err(error) => {
			tracing::debug!(kind = ?error.kind(), "forwarded port cannot open a tunnel");
			let _ = client
				.write_all(pages::bad_gateway(&error.to_string()).as_bytes())
				.await;
			return;
		},
	};
	let _ = forward_connection(client, send, recv, req, rest).await;
}

/// Forwards a single validated request/response exchange between `client` and
/// the host tunnel (`send`, `recv`), framing request bodies strictly and only
/// unlocking raw `Upgrade` forwarding after the host confirms a matching
/// `101 Switching Protocols` response.
async fn forward_connection<W, R>(
	client: TcpStream,
	mut send: W,
	mut recv: R,
	req: ForwardedRequest,
	rest: Vec<u8>,
) -> io::Result<()>
where
	W: AsyncWrite + Unpin,
	R: AsyncRead + Unpin,
{
	let (mut from_tcp, mut to_tcp) = client.into_split();
	let (upgrade_tx, mut upgrade_rx) = oneshot::channel::<bool>();
	let mut upgrade_tx = Some(upgrade_tx);
	let up = async {
		let mut req_buf = rest;
		send.write_all(&req.head).await?;
		let upload = match req.body {
			ForwardBody::Empty => Ok(()),
			ForwardBody::Fixed(len) => {
				forward_fixed(&mut from_tcp, &mut req_buf, &mut send, len).await
			},
			ForwardBody::Chunked => forward_chunked(&mut from_tcp, &mut req_buf, &mut send).await,
		};
		if let Err(error) = upload {
			// The client may stop sending after an early final response (e.g.
			// a 413 instead of 100 Continue). Still deliver the response body.
			if error.kind() == io::ErrorKind::UnexpectedEof
				&& matches!(upgrade_rx.try_recv(), Ok(false))
			{
				return send.shutdown().await;
			}
			return Err(error);
		}
		// Flush without closing the write half prematurely: Node.js servers with
		// `allowHalfOpen: false` abort responses on early FIN, and pipelined
		// trailing bytes stay buffered until `down` confirms `101`.
		send.flush().await?;
		if !req.upgrade.is_empty() && upgrade_rx.await == Ok(true) {
			if !req_buf.is_empty() {
				send.write_all(&req_buf).await?;
				req_buf.clear();
			}
			tokio::io::copy(&mut from_tcp, &mut send).await?;
			return send.shutdown().await;
		}
		req_buf.clear();
		let _ = tokio::io::copy(&mut from_tcp, &mut tokio::io::sink()).await;
		let _ = send.shutdown().await;
		Ok::<(), io::Error>(())
	};
	let down = async {
		let mut buf = Vec::with_capacity(4 << 10);
		loop {
			let Some(head) = read_head_from(&mut recv, &mut buf).await? else {
				if let Some(tx) = upgrade_tx.take() {
					let _ = tx.send(false);
				}
				if !buf.is_empty() {
					to_tcp.write_all(&buf).await?;
				}
				to_tcp.shutdown().await?;
				return Ok::<bool, io::Error>(false);
			};
			let (rewritten, kind) = close_response_head(&head, req.head_request, &req.upgrade)?;
			match kind {
				ResponseHead::Informational => {
					to_tcp.write_all(&rewritten).await?;
					to_tcp.flush().await?;
				},
				ResponseHead::Upgrade => {
					to_tcp.write_all(&rewritten).await?;
					to_tcp.flush().await?;
					if let Some(tx) = upgrade_tx.take() {
						let _ = tx.send(true);
					}
					if !buf.is_empty() {
						to_tcp.write_all(&buf).await?;
					}
					tokio::io::copy(&mut recv, &mut to_tcp).await?;
					to_tcp.shutdown().await?;
					return Ok(true);
				},
				ResponseHead::Final(framing) => {
					if let Some(tx) = upgrade_tx.take() {
						let _ = tx.send(false);
					}
					to_tcp.write_all(&rewritten).await?;
					match framing {
						DownBody::Empty => {},
						DownBody::Fixed(len) => {
							forward_fixed(&mut recv, &mut buf, &mut to_tcp, len).await?;
						},
						DownBody::Chunked => {
							forward_chunked(&mut recv, &mut buf, &mut to_tcp).await?;
						},
						DownBody::CloseDelimited => {
							if !buf.is_empty() {
								to_tcp.write_all(&buf).await?;
							}
							tokio::io::copy(&mut recv, &mut to_tcp).await?;
						},
					}
					to_tcp.shutdown().await?;
					return Ok(false);
				},
			}
		}
	};
	tokio::pin!(up);
	tokio::pin!(down);
	let mut up_done = false;
	let upgraded = loop {
		tokio::select! {
			res = &mut down => break res?,
			res = &mut up, if !up_done => {
				up_done = true;
				res?;
			},
		}
	};
	if upgraded && !up_done {
		up.await?;
	}
	Ok(())
}

/// Reads an HTTP/1.x head ending with `\r\n\r\n` from `reader`, preserving any
/// trailing bytes in `buf`; returns `Ok(None)` if EOF arrives before a head
/// separator is found.
async fn read_head_from<R: AsyncRead + Unpin>(
	reader: &mut R,
	buf: &mut Vec<u8>,
) -> io::Result<Option<Vec<u8>>> {
	let mut checked = 0_usize;
	let mut chunk = [0u8; 4 << 10];
	loop {
		let from = checked.saturating_sub(3);
		let limit = buf.len().min(MAX_HEAD);
		if let Some(at) = buf[from..limit].windows(4).position(|w| w == b"\r\n\r\n") {
			let end = from + at + 4;
			let rest = buf.split_off(end);
			let head = std::mem::replace(buf, rest);
			return Ok(Some(head));
		}
		checked = buf.len();
		if buf.len() >= MAX_HEAD {
			return Err(io::Error::new(io::ErrorKind::InvalidData, "response head too large"));
		}
		let read = reader.read(&mut chunk).await?;
		if read == 0 {
			return Ok(None);
		}
		buf.extend_from_slice(&chunk[..read]);
	}
}

/// Reads exactly `out.len()` bytes from `buf` first, then `recv`.
async fn read_exact_from<R: AsyncRead + Unpin>(
	recv: &mut R,
	buf: &mut Vec<u8>,
	out: &mut [u8],
) -> io::Result<()> {
	let from_buf = out.len().min(buf.len());
	if from_buf > 0 {
		out[..from_buf].copy_from_slice(&buf[..from_buf]);
		buf.drain(..from_buf);
	}
	if from_buf < out.len() {
		recv.read_exact(&mut out[from_buf..]).await?;
	}
	Ok(())
}

/// Forwards `remaining` body bytes from `buf` and `recv` into `to_tcp`,
/// failing with [`io::ErrorKind::UnexpectedEof`] on premature EOF.
async fn forward_fixed<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
	recv: &mut R,
	buf: &mut Vec<u8>,
	to_tcp: &mut W,
	mut remaining: u64,
) -> io::Result<()> {
	let take = usize::try_from(remaining)
		.unwrap_or(usize::MAX)
		.min(buf.len());
	if take > 0 {
		to_tcp.write_all(&buf[..take]).await?;
		buf.drain(..take);
		remaining -= take as u64;
	}
	if remaining > 0 {
		let mut limited = recv.take(remaining);
		let copied = tokio::io::copy(&mut limited, to_tcp).await?;
		if copied < remaining {
			return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated fixed-length body"));
		}
	}
	Ok(())
}

/// Reads until the next `\r\n` from `buf`/`recv`, returning `None` on EOF
/// before a line ending is seen.
async fn read_crlf_line<R: AsyncRead + Unpin>(
	recv: &mut R,
	buf: &mut Vec<u8>,
) -> io::Result<Option<Vec<u8>>> {
	let mut checked = 0_usize;
	let mut chunk = [0u8; 4 << 10];
	loop {
		let from = checked.saturating_sub(1);
		let limit = buf.len().min(MAX_HEAD);
		if let Some(at) = buf[from..limit].windows(2).position(|w| w == b"\r\n") {
			let end = from + at + 2;
			let rest = buf.split_off(end);
			let line = std::mem::replace(buf, rest);
			return Ok(Some(line));
		}
		checked = buf.len();
		if buf.len() >= MAX_HEAD {
			return Err(io::Error::new(io::ErrorKind::InvalidData, "chunk header too large"));
		}
		let read = recv.read(&mut chunk).await?;
		if read == 0 {
			return Ok(None);
		}
		buf.extend_from_slice(&chunk[..read]);
	}
}

/// Streams a `Transfer-Encoding: chunked` body through to `to_tcp`, stopping
/// immediately after the terminating `0\r\n...\r\n` chunk and rejecting
/// malformed chunk headers, premature EOF, or bad chunk terminators.
async fn forward_chunked<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
	recv: &mut R,
	buf: &mut Vec<u8>,
	to_tcp: &mut W,
) -> io::Result<()> {
	loop {
		let line = read_crlf_line(recv, buf)
			.await?
			.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunked body"))?;
		let size_field = &line[..line.len() - 2];
		let size_digits = size_field
			.split(|&b| b == b';')
			.next()
			.map_or(&[][..], trim_end_ows);
		if size_digits.is_empty() || !size_digits.iter().all(u8::is_ascii_hexdigit) {
			return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"));
		}
		let size = std::str::from_utf8(size_digits)
			.ok()
			.and_then(|s| u64::from_str_radix(s, 16).ok())
			.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;

		to_tcp.write_all(&line).await?;
		if size == 0 {
			loop {
				let trailer = read_crlf_line(recv, buf).await?.ok_or_else(|| {
					io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunked trailers")
				})?;
				to_tcp.write_all(&trailer).await?;
				if trailer == b"\r\n" {
					break;
				}
			}
			return Ok(());
		}
		forward_fixed(recv, buf, to_tcp, size).await?;
		let mut crlf = [0u8; 2];
		read_exact_from(recv, buf, &mut crlf).await?;
		if &crlf != b"\r\n" {
			return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid chunk terminator"));
		}
		to_tcp.write_all(&crlf).await?;
	}
}

#[cfg(test)]
mod tests;
