//! Browser blocks on a remote host load their pages through it: the
//! window's link to the host runs an HTTP proxy on this machine's loopback
//! ([`PageProxy`]), which the blocks' web views use, and carries each of
//! its connections over the link to the host, which connects to the page's
//! server ([`super::tunnel`]). Names resolve on the host, so its
//! `localhost` and the names and addresses of its networks load as they
//! would there; what the host connects to is up to its access policy
//! (`forward` in `access.toml`).
//!
//! The proxy takes `CONNECT host:port` (HTTPS, secure `WebSockets`, and
//! anything an engine tunnels) and absolute-form requests for `http://` and
//! `ws://` addresses (libsoup, `WebKitGTK`'s and WPE's network library, sends
//! a plain WebSocket's handshake to its proxy as `GET ws://…`), which go to
//! the server in origin form with `Connection: close` (an upgrade, a plain
//! WebSocket, keeps its own). A head with control characters in it is
//! refused: a server that ends lines at a bare line feed would read other
//! headers than the proxy did. A tunnel the host cannot open closes without
//! an answer: libsoup hands a `CONNECT`'s error status to the request it
//! tunnels as though the server answered it, so a page's `fetch` of a site
//! the host may not reach would resolve. Every request must carry
//! the proxy's Basic credentials (`Proxy-Authorization`), random per link:
//! another program or user on this machine cannot reach the host's
//! networks through it, and a page's own requests to it are refused.
//! Requests for the link's own loopback servers ([`super::origin`]: the
//! host's files and forwarded `localhost` ports, which the blocks' routes
//! load) go to them on this machine, not through the host, as do those for
//! any loopback name or address (`localhost`, `*.localhost`, `127.0.0.0/8`,
//! `[::1]`) while Settings › Hosts sends `localhost` to this machine
//! ([`RemoteLocalhost::ThisMachine`]).

use std::{
	fmt::{self, Write as _},
	io,
	net::{IpAddr, Ipv4Addr},
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use noq::{RecvStream, SendStream};
use parking_lot::Mutex;
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_net::Conn;
use tokio::{
	io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt},
	net::{TcpListener, TcpStream},
	runtime::Handle,
};

use super::{
	origin::{Origin, Origins, token_matches},
	tunnel,
};
use crate::settings::RemoteLocalhost;

/// The proxy on this machine through which browser blocks load pages from
/// a remote host (`Client::page_proxy`): HTTP on loopback (`127.0.0.1`)
/// port `port`, asking for Basic credentials `user` and `password`.
#[derive(Clone, PartialEq, Eq)]
pub struct PageProxy {
	/// The loopback port it listens on.
	pub port:     u16,
	/// The user name it asks for.
	pub user:     String,
	/// The password it asks for: random, for this link's life.
	pub password: String,
}

impl fmt::Debug for PageProxy {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("PageProxy")
			.field("port", &self.port)
			.field("user", &self.user)
			.finish_non_exhaustive()
	}
}

/// The most a request's head may take, request line and headers.
const MAX_HEAD: usize = 32 << 10;
/// How long a connection may take to send its request's head.
const HEAD_WAIT: Duration = Duration::from_secs(30);
/// The user name of every [`PageProxy`].
const USER: &str = "tern";

/// What a link shares with its [`PageProxy`]: the runtime the proxy runs
/// on (the link's), the connection its tunnels open on (the link's
/// current one) and the proxy once started.
#[derive(Default)]
pub(super) struct Tunnels {
	/// The link's runtime, once the link runs.
	runtime: OnceLock<Handle>,
	/// The connection the link established last.
	conn:    Mutex<Option<Conn>>,
	/// The proxy, once asked for.
	proxy:   Mutex<Option<PageProxy>>,
	/// Whether the proxy connects loopback names and addresses on this
	/// machine ([`RemoteLocalhost::ThisMachine`]), not on the host.
	local:   AtomicBool,
	/// The routes of the link's pages and their loopback servers.
	origins: Origins,
}

impl Tunnels {
	/// Notes the runtime the link runs on: the proxy's from then on.
	pub(super) fn runs_on(&self, runtime: Handle) {
		let _ = self.runtime.set(runtime);
	}

	/// Notes the connection the link established: tunnels open on it.
	pub(super) fn connected(&self, conn: &Conn) {
		*self.conn.lock() = Some(conn.clone());
	}

	/// The proxy, started on the link's runtime the first time, from now on
	/// connecting loopback names and addresses on the machine `localhost`
	/// says.
	///
	/// # Errors
	/// When the link is not running yet, or no loopback port or randomness
	/// is to be had.
	pub(super) fn proxy(self: &Arc<Self>, localhost: RemoteLocalhost) -> io::Result<PageProxy> {
		self
			.local
			.store(localhost == RemoteLocalhost::ThisMachine, Ordering::Relaxed);
		let mut proxy = self.proxy.lock();
		if let Some(proxy) = &*proxy {
			return Ok(proxy.clone());
		}
		let runtime = self.runtime.get().ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::NotConnected,
				stencil_i18n::tr!("daemon.remote_pages.link_running",).into_owned(),
			)
		})?;
		let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
		listener.set_nonblocking(true)?;
		let mut secret = [0u8; 16];
		getrandom::fill(&mut secret).map_err(io::Error::other)?;
		let made = PageProxy {
			port:     listener.local_addr()?.port(),
			user:     String::from(USER),
			password: stencil_encoding::hex::encode(&secret),
		};
		let credentials: Arc<[u8]> = format!("{}:{}", made.user, made.password)
			.into_bytes()
			.into();
		runtime.spawn(tracing::Instrument::instrument(
			listen(listener, Arc::clone(self), credentials),
			tracing::debug_span!("page_proxy"),
		));
		tracing::debug!(port = made.port, "page proxy listening");
		*proxy = Some(made.clone());
		Ok(made)
	}

	/// The routes of the link's pages and their loopback servers.
	pub(super) const fn origins(&self) -> &Origins {
		&self.origins
	}

	/// The loopback server of the link's pages, started on the link's
	/// runtime the first time.
	///
	/// # Errors
	/// When the link is not running yet, or no loopback port or randomness
	/// is to be had.
	pub(super) fn origin(self: &Arc<Self>) -> io::Result<Arc<Origin>> {
		let mut origin = self.origins.origin.lock();
		if let Some(origin) = &*origin {
			return Ok(Arc::clone(origin));
		}
		let runtime = self.runtime.get().ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::NotConnected,
				stencil_i18n::tr!("daemon.remote_pages.link_running",).into_owned(),
			)
		})?;
		let wake = self.origins.wake.get().cloned().unwrap_or_default();
		let made = Origin::start(runtime.clone(), Arc::downgrade(self), wake)?;
		*origin = Some(Arc::clone(&made));
		Ok(made)
	}

	/// Opens a tunnel to `host`'s TCP `port` from the host.
	pub(super) async fn dial(&self, host: &str, port: u16) -> io::Result<(SendStream, RecvStream)> {
		let conn = self.conn.lock().clone().ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::NotConnected,
				stencil_i18n::tr!("daemon.remote_pages.connected_host_yet",).into_owned(),
			)
		})?;
		tunnel::open(&conn, host, port).await
	}
}

/// Takes the proxy's connections on `listener`, each served on a task of
/// its own ([`serve`]) if it carries `credentials` (`user:password`).
async fn listen(listener: std::net::TcpListener, tunnels: Arc<Tunnels>, credentials: Arc<[u8]>) {
	let listener = match TcpListener::from_std(listener) {
		Ok(listener) => listener,
		Err(error) => {
			tracing::warn!(error = %error, "page proxy cannot listen");
			return;
		},
	};
	loop {
		match listener.accept().await {
			Ok((client, _)) => {
				tokio::spawn(serve(client, Arc::clone(&tunnels), Arc::clone(&credentials)));
			},
			Err(error) => {
				// Out of descriptors, most likely: wait for some to free up.
				tracing::debug!(kind = ?error.kind(), "page proxy cannot accept");
				tokio::time::sleep(Duration::from_millis(100)).await;
			},
		}
	}
}

/// Serves one connection to the proxy: reads its request's head, refuses
/// it or opens a tunnel to the server it names, then carries it.
async fn serve(mut client: TcpStream, tunnels: Arc<Tunnels>, credentials: Arc<[u8]>) {
	let _ = client.set_nodelay(true);
	let Ok(Ok((head, rest))) = tokio::time::timeout(HEAD_WAIT, read_head(&mut client)).await else {
		return;
	};
	let route = match route(&head, &credentials) {
		Ok(route) => route,
		Err(refusal) => {
			let _ = client.write_all(refusal.response().as_bytes()).await;
			return;
		},
	};
	let (host, port) = match &route {
		Route::Tunnel { host, port } | Route::Forward { host, port, .. } => (host.as_str(), *port),
	};
	// The link's own loopback servers are this machine's, and so is every
	// loopback server while `localhost` names this machine.
	let here = if tunnels
		.origins
		.started()
		.is_some_and(|origin| origin.serves(host, port))
	{
		Some("127.0.0.1")
	} else if tunnels.local.load(Ordering::Relaxed) {
		loopback(host)
	} else {
		None
	};
	let opened: io::Result<(Box<dyn AsyncWrite + Unpin + Send>, Box<dyn AsyncRead + Unpin + Send>)> =
		if let Some(name) = here {
			// Not `TcpStream::connect((name, port))`: tokio looks `localhost`
			// up on a blocking thread that panics when the OS refuses it.
			let connected = match stencil_os::lookup(name, port).await {
				Ok(addresses) => TcpStream::connect(addresses.as_slice()).await,
				Err(error) => Err(error),
			};
			connected.map(|stream| {
				let (recv, send) = stream.into_split();
				(Box::new(send) as Box<_>, Box::new(recv) as Box<_>)
			})
		} else {
			tunnels
				.dial(host, port)
				.await
				.map(|(send, recv)| (Box::new(send) as Box<_>, Box::new(recv) as Box<_>))
		};
	let (mut send, recv) = match opened {
		Ok(stream) => stream,
		Err(error) => {
			tracing::debug!(kind = ?error.kind(), error = %error, "page proxy cannot open a tunnel");
			// A tunnel fails as a network error: an engine would take a
			// `CONNECT`'s error status for the server's answer (see the
			// module docs).
			if matches!(route, Route::Forward { .. }) {
				let _ = client
					.write_all(bad_gateway(&error.to_string()).as_bytes())
					.await;
			}
			return;
		},
	};
	let opened = async {
		match &route {
			Route::Tunnel { .. } => {
				client
					.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
					.await?;
			},
			Route::Forward { head, .. } => AsyncWriteExt::write_all(&mut send, head).await?,
		}
		AsyncWriteExt::write_all(&mut send, &rest).await
	};
	if opened.await.is_err() {
		return;
	}
	let _ = tunnel::splice(client, send, recv).await;
}

/// Reads `client`'s request head: the bytes through its blank line, and
/// those that came behind it.
///
/// # Errors
/// When the connection fails or ends first, or the head passes
/// [`MAX_HEAD`].
pub(super) async fn read_head(client: &mut TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
	let mut buf = Vec::with_capacity(4 << 10);
	let mut chunk = [0u8; 4 << 10];
	loop {
		let read = client.read(&mut chunk).await?;
		if read == 0 {
			return Err(io::ErrorKind::UnexpectedEof.into());
		}
		let from = buf.len().saturating_sub(3);
		buf.extend_from_slice(&chunk[..read]);
		if let Some(at) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
			let rest = buf.split_off(from + at + 4);
			return Ok((buf, rest));
		}
		if buf.len() > MAX_HEAD {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				stencil_i18n::tr!("daemon.remote_pages.request_head_too_large",).into_owned(),
			));
		}
	}
}

/// Where a request to the proxy goes.
#[derive(Debug, PartialEq, Eq)]
enum Route {
	/// `CONNECT host:port`: a tunnel, the client speaking once it hears
	/// `200`.
	Tunnel {
		/// The server's name or address.
		host: String,
		/// Its port.
		port: u16,
	},
	/// An absolute-form request for an `http://` or `ws://` address: `head`
	/// is what goes to the server.
	Forward {
		/// The server's name or address.
		host: String,
		/// Its port (80 when the address names none).
		port: u16,
		/// The request's head in origin form, without the proxy's headers.
		head: Vec<u8>,
	},
}

/// Why the proxy refuses a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
	/// It is no proxy request this proxy serves.
	Malformed,
	/// It lacks the proxy's credentials.
	Unauthorized,
}

impl Refusal {
	/// The response saying so; the connection closes behind it.
	const fn response(self) -> &'static str {
		match self {
			Self::Malformed => {
				"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
			},
			Self::Unauthorized => {
				"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic \
				 realm=\"Tern\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
			},
		}
	}
}

/// The response saying the host could not connect, and `why`.
pub(super) fn bad_gateway(why: &str) -> String {
	format!(
		"HTTP/1.1 502 Bad Gateway\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: \
		 close\r\n\r\n{why}",
		stencil_filetype::mime::HTTP_TEXT_PLAIN,
		why.len()
	)
}

/// Whether `text` is an HTTP token (RFC 9110 §5.6.2), as methods and header
/// names are.
fn is_token(text: &str) -> bool {
	!text.is_empty()
		&& text
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Where request head `head` goes, if it carries `credentials`
/// (`user:password`, Basic).
///
/// # Errors
/// [`Refusal::Malformed`] when it is no proxy request, or a line of it holds
/// control characters (tabs in header values aside);
/// [`Refusal::Unauthorized`] when it lacks the credentials.
fn route(head: &[u8], credentials: &[u8]) -> Result<Route, Refusal> {
	let head = std::str::from_utf8(head).map_err(|_| Refusal::Malformed)?;
	let mut lines = head.split("\r\n").take_while(|line| !line.is_empty());
	let first = lines.next().ok_or(Refusal::Malformed)?;
	if first.bytes().any(|b| b.is_ascii_control()) {
		return Err(Refusal::Malformed);
	}
	let mut first = first.split(' ');
	let (Some(method), Some(target), Some(version), None) =
		(first.next(), first.next(), first.next(), first.next())
	else {
		return Err(Refusal::Malformed);
	};
	if !is_token(method) || !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
		return Err(Refusal::Malformed);
	}
	let mut has_host = false;
	let mut has_length = false;
	let headers: Vec<(&str, &str)> = lines
		.map(|line| {
			let (name, value) = line
				.split_once(':')
				.filter(|(name, value)| {
					is_token(name) && !value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
				})
				.ok_or(Refusal::Malformed)?;
			let value = value.trim_matches([' ', '\t']);
			if name.eq_ignore_ascii_case("host") {
				if has_host {
					return Err(Refusal::Malformed);
				}
				has_host = true;
			} else if name.eq_ignore_ascii_case("content-length") {
				if has_length || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
					return Err(Refusal::Malformed);
				}
				has_length = true;
			}
			Ok((name, value))
		})
		.collect::<Result<_, _>>()?;
	let has = |wanted: &str| {
		headers
			.iter()
			.any(|&(name, _)| name.eq_ignore_ascii_case(wanted))
	};
	if has_length && has("transfer-encoding") {
		return Err(Refusal::Malformed);
	}
	let authorized = headers.iter().any(|&(name, value)| {
		name.eq_ignore_ascii_case("proxy-authorization")
			&& value.split_once(' ').is_some_and(|(scheme, token)| {
				scheme.eq_ignore_ascii_case("basic")
					&& STANDARD
						.decode(token.trim())
						.is_ok_and(|decoded| token_matches(decoded, credentials))
			})
	});
	if !authorized {
		return Err(Refusal::Unauthorized);
	}
	if method == "CONNECT" {
		let (host, port) = authority(target, None).ok_or(Refusal::Malformed)?;
		return Ok(Route::Tunnel { host, port });
	}
	let rest = ["http://", "ws://"]
		.into_iter()
		.find_map(|scheme| {
			target
				.get(..scheme.len())
				.filter(|given| given.eq_ignore_ascii_case(scheme))
				.map(|_| &target[scheme.len()..])
		})
		.ok_or(Refusal::Malformed)?;
	let (named, path) = match rest.find(['/', '?']) {
		Some(at) => rest.split_at(at),
		None => (rest, ""),
	};
	let server = named.rsplit_once('@').map_or(named, |(_, at)| at);
	let (host, port) = authority(server, Some(80)).ok_or(Refusal::Malformed)?;
	let path = match path {
		"" => String::from("/"),
		query if query.starts_with('?') => format!("/{query}"),
		path => path.to_owned(),
	};
	// `Upgrade` means something only when `Connection` names it (RFC 9110
	// §7.8); otherwise it goes with the other connection headers.
	let upgrade = has("upgrade")
		&& headers.iter().any(|&(name, value)| {
			name.eq_ignore_ascii_case("connection")
				&& value
					.split(',')
					.any(|option| option.trim().eq_ignore_ascii_case("upgrade"))
		});
	let mut out = format!("{method} {path} {version}\r\n");
	for &(name, value) in &headers {
		let proxy_only = name.eq_ignore_ascii_case("proxy-authorization")
			|| name.eq_ignore_ascii_case("proxy-connection");
		let connection = name.eq_ignore_ascii_case("connection")
			|| name.eq_ignore_ascii_case("keep-alive")
			|| name.eq_ignore_ascii_case("upgrade");
		if proxy_only || (connection && !upgrade) {
			continue;
		}
		let _ = write!(out, "{name}: {value}\r\n");
	}
	if !has_host {
		let _ = write!(out, "Host: {server}\r\n");
	}
	if !upgrade {
		out.push_str("Connection: close\r\n");
	}
	out.push_str("\r\n");
	Ok(Route::Forward { host, port, head: out.into_bytes() })
}

/// What to connect to on this machine for `host` when it is a loopback name
/// or address: `localhost` for `localhost` and its subdomains (every
/// loopback address the name resolves to, `::1` and `127.0.0.1`), the
/// address itself for a loopback one; `None` for any other host.
fn loopback(host: &str) -> Option<&str> {
	let last = host.rsplit_once('.').map_or(host, |(_, last)| last);
	if last.eq_ignore_ascii_case("localhost") {
		return Some("localhost");
	}
	host
		.parse::<IpAddr>()
		.is_ok_and(|ip| ip.to_canonical().is_loopback())
		.then_some(host)
}

/// The host and port of `authority` (`host:port`, `[v6]:port`); without a
/// port, `default` (none: no authority).
fn authority(authority: &str, default: Option<u16>) -> Option<(String, u16)> {
	let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
		let (host, after) = bracketed.split_once(']')?;
		match after {
			"" => (host, None),
			port => (host, Some(port.strip_prefix(':')?)),
		}
	} else {
		match authority.rsplit_once(':') {
			Some((host, _)) if host.contains(':') => return None,
			Some((host, port)) => (host, Some(port)),
			None => (authority, None),
		}
	};
	let port = match port {
		Some(port) => port.parse().ok().filter(|&p| p != 0)?,
		None => default?,
	};
	(!host.is_empty()).then(|| (host.to_owned(), port))
}

#[cfg(test)]
mod tests {
	use super::*;

	const CREDENTIALS: &[u8] = b"tern:secret";

	/// `head`'s lines with the proxy's credentials (`auth`) after the first.
	fn request(first: &str, rest: &[&str], auth: bool) -> Vec<u8> {
		let token = STANDARD.encode(CREDENTIALS);
		let mut out = format!("{first}\r\n");
		if auth {
			let _ = write!(out, "Proxy-Authorization: Basic {token}\r\n");
		}
		for line in rest {
			out.push_str(line);
			out.push_str("\r\n");
		}
		out.push_str("\r\n");
		out.into_bytes()
	}

	/// A `CONNECT` names a tunnel's server; a request without the proxy's
	/// credentials, or with others, is asked for them, and anything but a
	/// proxy request is malformed.
	#[test]
	fn connects_tunnel_and_only_with_the_proxys_credentials() {
		let connect = request("CONNECT localhost:3000 HTTP/1.1", &["Host: localhost:3000"], true);
		assert_eq!(
			route(&connect, CREDENTIALS),
			Ok(Route::Tunnel { host: String::from("localhost"), port: 3000 })
		);
		let v6 = request("CONNECT [fd00::1]:443 HTTP/1.1", &[], true);
		assert_eq!(
			route(&v6, CREDENTIALS),
			Ok(Route::Tunnel { host: String::from("fd00::1"), port: 443 })
		);
		let bare = request("CONNECT localhost:3000 HTTP/1.1", &[], false);
		assert_eq!(route(&bare, CREDENTIALS), Err(Refusal::Unauthorized));
		for other in [&b"tern:other"[..], b"tern:secreT", b"Tern:secret", b"tern:secret2", b""] {
			assert_eq!(route(&connect, other), Err(Refusal::Unauthorized));
		}
		// A page's own request to the proxy (origin form) is no proxy request.
		let page = request("GET / HTTP/1.1", &["Host: 127.0.0.1:1234"], true);
		assert_eq!(route(&page, CREDENTIALS), Err(Refusal::Malformed));
		let no_port = request("CONNECT localhost HTTP/1.1", &[], true);
		assert_eq!(route(&no_port, CREDENTIALS), Err(Refusal::Malformed));
	}

	/// An absolute-form request goes to its server in origin form, without
	/// the proxy's headers and asking the server to close after it; an
	/// upgrade keeps its own `Connection`.
	#[test]
	fn plain_http_goes_to_the_server_in_origin_form() {
		let get = request(
			"GET http://dev.lan:8080/app?x=1 HTTP/1.1",
			&[
				"Host: dev.lan:8080",
				"Proxy-Connection: keep-alive",
				"Connection: keep-alive",
				"Accept: */*",
			],
			true,
		);
		let Ok(Route::Forward { host, port, head }) = route(&get, CREDENTIALS) else {
			panic!("not forwarded");
		};
		assert_eq!((host.as_str(), port), ("dev.lan", 8080));
		assert_eq!(
			String::from_utf8(head).expect("text"),
			"GET /app?x=1 HTTP/1.1\r\nHost: dev.lan:8080\r\nAccept: */*\r\nConnection: close\r\n\r\n"
		);
		let socket = request(
			"GET http://localhost HTTP/1.1",
			&["Connection: Upgrade", "Upgrade: websocket"],
			true,
		);
		let Ok(Route::Forward { host, port, head }) = route(&socket, CREDENTIALS) else {
			panic!("not forwarded");
		};
		assert_eq!((host.as_str(), port), ("localhost", 80));
		assert_eq!(
			String::from_utf8(head).expect("text"),
			"GET / HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nHost: localhost\r\n\r\n"
		);
		let tls = request("GET https://example.com/ HTTP/1.1", &[], true);
		assert_eq!(route(&tls, CREDENTIALS), Err(Refusal::Malformed), "HTTPS tunnels");
	}

	/// A head a server could read other lines or headers in than the proxy did
	/// is refused, even with the proxy's credentials.
	#[test]
	fn ambiguous_heads_are_malformed() {
		for first in [
			"GET http://dev.lan/\nX-Injected:1 HTTP/1.1",
			"GET http://dev.lan/\rX-Injected:1 HTTP/1.1",
			"GET http://dev.lan\n/ HTTP/1.1",
			"GET http://dev.lan/\0 HTTP/1.1",
			"GET http://dev.lan/\t HTTP/1.1",
			"GET http://dev.lan/\x7f HTTP/1.1",
			"GET\nX: http://dev.lan/ HTTP/1.1",
			"G(T http://dev.lan/ HTTP/1.1",
			" http://dev.lan/ HTTP/1.1",
			"GET http://dev.lan/ HTTP/1.1\nX-Injected:1",
			"GET http://dev.lan/ HTTP/1.",
			"GET http://dev.lan/ HTTP/1.2",
			"GET http://dev.lan/ HTTP/1.10",
			"CONNECT dev.lan\n:443 HTTP/1.1",
		] {
			let head = request(first, &[], true);
			assert_eq!(route(&head, CREDENTIALS), Err(Refusal::Malformed), "{first:?}");
		}
		for header in [
			"X: a\nConnection: keep-alive",
			"X: a\rConnection: keep-alive",
			"X: a\n\nGET /smuggled HTTP/1.1",
			"X: a\n",
			"X: a\0b",
			"X\nY: a",
			"Connection : keep-alive",
			" folded: a",
			": a",
			"no colon",
			"Content-Length: 1, 1",
			"Content-Length: 1, 2",
		] {
			let head = request("GET http://dev.lan/ HTTP/1.1", &[header], true);
			assert_eq!(route(&head, CREDENTIALS), Err(Refusal::Malformed), "{header:?}");
		}
		for headers in [
			["Content-Length: 1", "content-length: 1"],
			["Content-Length: 1", "Content-Length: 2"],
			["Content-Length: 1", "Transfer-Encoding: chunked"],
			["Transfer-Encoding: chunked", "CONTENT-LENGTH: 1"],
			["Host: dev.lan", "hOsT: other.lan"],
		] {
			let head = request("POST http://dev.lan/ HTTP/1.1", &headers, true);
			assert_eq!(route(&head, CREDENTIALS), Err(Refusal::Malformed), "{headers:?}");
		}
		for header in ["Content-Length: 1", "Transfer-Encoding: chunked"] {
			let head = request("POST http://dev.lan/ HTTP/1.1", &[header], true);
			let Ok(Route::Forward { head, .. }) = route(&head, CREDENTIALS) else {
				panic!("not forwarded: {header}");
			};
			assert_eq!(
				String::from_utf8(head).expect("text"),
				format!("POST / HTTP/1.1\r\n{header}\r\nHost: dev.lan\r\nConnection: close\r\n\r\n")
			);
		}
		let kept = request("GET http://dev.lan/ HTTP/1.0", &["X-Note: a\tb é"], true);
		let Ok(Route::Forward { head, .. }) = route(&kept, CREDENTIALS) else {
			panic!("not forwarded");
		};
		assert_eq!(
			String::from_utf8(head).expect("text"),
			"GET / HTTP/1.0\r\nX-Note: a\tb é\r\nHost: dev.lan\r\nConnection: close\r\n\r\n"
		);
	}

	/// Only an `Upgrade` that `Connection` names, among other options or in
	/// another `Connection` header, keeps the connection's headers; any other
	/// goes, and the server is asked to close.
	#[test]
	fn an_upgrade_is_one_only_when_connection_names_it() {
		let closed = "GET / HTTP/1.1\r\nHost: dev.lan\r\nConnection: close\r\n\r\n";
		for (headers, sent) in [
			(&["Host: dev.lan", "Upgrade: websocket"][..], closed),
			(
				&["Host: dev.lan", "Upgrade: x", "Connection: keep-alive", "Keep-Alive: timeout=60"],
				closed,
			),
			(&["Host: dev.lan", "Upgrade: x", "Connection: not-upgrade"], closed),
			(&["Host: dev.lan", "Connection: Upgrade"], closed),
			(
				&["Host: dev.lan", "Connection: keep-alive, UPGRADE", "Upgrade: websocket"],
				"GET / HTTP/1.1\r\nHost: dev.lan\r\nConnection: keep-alive, UPGRADE\r\nUpgrade: \
				 websocket\r\n\r\n",
			),
			(
				&[
					"Host: dev.lan",
					"Connection: keep-alive",
					"Connection: upgrade",
					"Upgrade: websocket",
				],
				"GET / HTTP/1.1\r\nHost: dev.lan\r\nConnection: keep-alive\r\nConnection: \
				 upgrade\r\nUpgrade: websocket\r\n\r\n",
			),
		] {
			let head = request("GET http://dev.lan/ HTTP/1.1", headers, true);
			let Ok(Route::Forward { head, .. }) = route(&head, CREDENTIALS) else {
				panic!("not forwarded: {headers:?}");
			};
			assert_eq!(String::from_utf8(head).expect("text"), sent, "{headers:?}");
		}
	}

	/// libsoup sends a plain WebSocket's handshake to its proxy in absolute
	/// form with the `ws:` scheme: it goes to the server like an `http:`
	/// upgrade, keeping its `Connection`; a secure one tunnels.
	#[test]
	fn a_plain_websocket_handshake_goes_to_the_server() {
		let socket = request(
			"GET ws://127.0.0.1:5173/ws?token=x HTTP/1.1",
			&[
				"Host: 127.0.0.1:5173",
				"Connection: Upgrade",
				"Upgrade: websocket",
				"Sec-WebSocket-Version: 13",
				"Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==",
			],
			true,
		);
		let Ok(Route::Forward { host, port, head }) = route(&socket, CREDENTIALS) else {
			panic!("not forwarded");
		};
		assert_eq!((host.as_str(), port), ("127.0.0.1", 5173));
		assert_eq!(
			String::from_utf8(head).expect("text"),
			"GET /ws?token=x HTTP/1.1\r\nHost: 127.0.0.1:5173\r\nConnection: Upgrade\r\nUpgrade: \
			 websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: \
			 dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
		);
		let default_port = request("GET WS://dev.lan/ HTTP/1.1", &["Upgrade: websocket"], true);
		assert!(
			matches!(route(&default_port, CREDENTIALS), Ok(Route::Forward { port: 80, .. })),
			"port 80 when the address names none"
		);
		let secure = request("GET wss://dev.lan/ws HTTP/1.1", &["Upgrade: websocket"], true);
		assert_eq!(route(&secure, CREDENTIALS), Err(Refusal::Malformed), "secure WebSockets tunnel");
	}

	/// A `CONNECT` the host cannot open ends without an answer, which every
	/// engine takes for a network error (libsoup would hand a `502` to the
	/// page as the server's response); a plain request hears `502` and why.
	#[tokio::test]
	async fn a_tunnel_that_cannot_open_fails_as_a_network_error() {
		let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
			.await
			.expect("listen");
		let at = listener.local_addr().expect("address");
		// No connection to the host: every tunnel fails to open.
		let tunnels = Arc::new(Tunnels::default());
		for (first, answered) in
			[("CONNECT example.com:443 HTTP/1.1", false), ("GET http://example.com/ HTTP/1.1", true)]
		{
			let mut client = TcpStream::connect(at).await.expect("connect");
			let (server, _) = listener.accept().await.expect("accept");
			let serving = tokio::spawn(serve(server, Arc::clone(&tunnels), Arc::from(CREDENTIALS)));
			client
				.write_all(&request(first, &["Host: example.com"], true))
				.await
				.expect("ask");
			let mut answer = Vec::new();
			client.read_to_end(&mut answer).await.expect("read");
			serving.await.expect("served");
			let answer = String::from_utf8(answer).expect("text");
			if answered {
				assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{first}: {answer}");
			} else {
				assert_eq!(answer, "", "{first}");
			}
		}
	}

	/// With `localhost` on this machine, the proxy connects here for every
	/// loopback name and address, and through the host for anything else,
	/// names that merely contain `localhost` included.
	#[test]
	fn loopback_names_and_addresses_connect_here() {
		for (host, here) in [
			("localhost", Some("localhost")),
			("LocalHost", Some("localhost")),
			("app.localhost", Some("localhost")),
			("127.0.0.1", Some("127.0.0.1")),
			("127.3.2.1", Some("127.3.2.1")),
			("::1", Some("::1")),
			("::ffff:127.0.0.1", Some("::ffff:127.0.0.1")),
			("localhost.example.com", None),
			("mylocalhost", None),
			("10.0.0.1", None),
			("::2", None),
			("example.com", None),
		] {
			assert_eq!(loopback(host), here, "{host}");
		}
	}
}
