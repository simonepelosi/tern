use std::sync::Weak;

use super::*;

/// A current-thread runtime.
fn runtime() -> tokio::runtime::Runtime {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.expect("runtime")
}

/// The grant token in loopback address `loaded` of `origin`'s files.
fn token_of<'a>(origin: &Origin, loaded: &'a str) -> &'a str {
	let prefix = format!("http://127.0.0.1:{}/", origin.port);
	let rest = loaded.strip_prefix(&prefix).expect("the files server");
	rest.split('/').next().expect("a token")
}

/// A `file:` address loads from the files server under its folder's grant,
/// query and fragment kept; what the page reports there (itself, a page
/// beside it, one in a subfolder) maps back to the host's `file:` address,
/// and the same folder keeps its grant. A Windows drive keeps its letter;
/// anything else, a file on another server and (without forwarding)
/// `localhost` load as written.
#[test]
fn file_addresses_load_from_the_files_server_and_map_back() {
	let rt = runtime();
	let origin =
		Origin::start(rt.handle().clone(), Weak::new(), stencil_thread::Wake::Noop).expect("starts");
	let page = "file:///Users/me/My%20Report/index.html?tab=2#top";
	let loaded = origin.load(page, false).expect("mapped");
	let token = token_of(&origin, &loaded).to_owned();
	assert_eq!(loaded, format!("http://127.0.0.1:{}/{token}/index.html?tab=2#top", origin.port));
	assert_eq!(origin.shown(&loaded).as_deref(), Some(page));
	// As the app names a file it opens, escapes and all.
	let written = file_url_of(b"/srv/(app)/r&d/index.html", PathStyle::Unix).expect("absolute");
	let served = origin.load(&written, false).expect("mapped");
	assert_eq!(origin.shown(&served), Some(written));
	let beside = format!("http://127.0.0.1:{}/{token}/css/app.css", origin.port);
	assert_eq!(origin.shown(&beside).as_deref(), Some("file:///Users/me/My%20Report/css/app.css"));
	let again = origin
		.load("file://localhost/Users/me/My%20Report/other.html", false)
		.expect("mapped");
	assert_eq!(token_of(&origin, &again), token, "one grant per folder");
	let elsewhere = origin.load("file:///tmp/test.html", false).expect("mapped");
	assert_ne!(token_of(&origin, &elsewhere), token, "another folder, another grant");

	let windows = origin
		.load("file:///C:/Users/me/r.html", false)
		.expect("mapped");
	assert_eq!(origin.root(token_of(&origin, &windows)).as_deref(), Some("C:/Users/me/"));
	assert_eq!(origin.shown(&windows).as_deref(), Some("file:///C:/Users/me/r.html"));

	assert!(origin.serves("127.0.0.1", origin.port), "the page proxy reaches it here");
	assert!(!origin.serves("10.0.0.2", origin.port), "another machine's");

	assert_eq!(origin.load("file://server/share/x.html", false), None);
	assert_eq!(origin.load("https://example.com/", false), None);
	assert_eq!(origin.load("http://localhost:3000/", false), None, "not forwarding");
	assert_eq!(origin.shown("http://127.0.0.1:1/x"), None, "not its own");
	let unknown = format!("http://127.0.0.1:{}/0000/x.html", origin.port);
	assert_eq!(origin.shown(&unknown), None, "no such grant");
}

/// Only `http:` addresses on the loopback are forwarded, port 80 by
/// default and the path at least `/`.
#[test]
fn loopback_addresses_name_the_hosts_port() {
	let target = |url: &str| loopback_target(url);
	let named = |name: &str, port: u16, path: &str| Some((name.to_owned(), port, path.to_owned()));
	assert_eq!(target("http://localhost:8765/a?b"), named("localhost", 8765, "/a?b"));
	assert_eq!(target("http://127.0.0.1"), named("127.0.0.1", 80, "/"));
	assert_eq!(target("HTTP://[::1]:3000#x"), named("::1", 3000, "/#x"));
	assert_eq!(target("https://localhost:8443/"), None, "its certificate names the host");
	assert_eq!(target("http://example.com/"), None);
	assert_eq!(target("http://localhost:0/"), None);
}

/// The grant's folder, as [`Origin::root`] answers for `"tok"`.
fn root(token: &str) -> Option<String> {
	(token == "tok").then(|| String::from("/srv/site/"))
}

/// A request `line`, with `headers`, read as the files server reads it.
fn asked(line: &str, headers: &[&str]) -> Result<Asked, Status> {
	let mut head = format!("{line}\r\nHost: 127.0.0.1\r\n");
	for header in headers {
		head.push_str(header);
		head.push_str("\r\n");
	}
	head.push_str("\r\n");
	parse(head.as_bytes(), root)
}

/// A request names a file under its grant's folder: a folder its
/// `index.html`, escapes decoded, the query dropped; nothing climbs out of
/// the folder, an unknown grant reads nothing and only `GET` and `HEAD` are
/// served.
#[test]
fn requests_resolve_under_their_grants_folder_alone() {
	let path = |line| asked(line, &[]).map(|a| a.path);
	assert_eq!(path("GET /tok/index.html HTTP/1.1"), Ok("/srv/site/index.html".into()));
	assert_eq!(path("GET /tok/ HTTP/1.1"), Ok("/srv/site/index.html".into()));
	assert_eq!(path("GET /tok HTTP/1.1"), Ok("/srv/site/index.html".into()));
	assert_eq!(path("GET /tok/js/app.mjs?v=2 HTTP/1.1"), Ok("/srv/site/js/app.mjs".into()));
	assert_eq!(path("GET /tok/docs/ HTTP/1.1"), Ok("/srv/site/docs/index.html".into()));
	assert_eq!(path("GET /tok/my%20file.css HTTP/1.1"), Ok("/srv/site/my file.css".into()));
	assert_eq!(path("GET /tok/./a//b.png HTTP/1.1"), Ok("/srv/site/a/b.png".into()));
	assert_eq!(path("GET /tok/../secret HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("GET /tok/a/%2e%2e/%2E%2E/secret HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("GET /tok/..%2Fsecret HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("GET /tok/a%5C..%5Csecret HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("GET /other/index.html HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("POST /tok/index.html HTTP/1.1"), Err(Status::Method));
	assert_eq!(path("GET tok/index.html HTTP/1.1"), Err(Status::Bad));
}

/// A file answers with its media type by extension and its length; a
/// range asked for answers that part (`206`), a range past the end `416`,
/// and `HEAD` the whole file's head.
#[test]
fn responses_carry_the_files_type_length_and_range() {
	let module = asked("GET /tok/app.mjs HTTP/1.1", &[]).expect("asked");
	assert_eq!(module.hub_range(), 0..u64::MAX);
	let head = module.head(1234).expect("a head");
	assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
	assert!(head.contains("Content-Type: text/javascript; charset=utf-8\r\n"), "{head}");
	assert!(head.contains("Content-Length: 1234\r\n"), "{head}");
	assert_eq!(content_type("/srv/site/index.HTML"), "text/html; charset=utf-8");
	assert_eq!(content_type("/srv/site/style.css"), "text/css; charset=utf-8");
	assert_eq!(content_type("/srv/site/model.wasm"), "application/wasm");
	assert_eq!(content_type("/srv/site/.hidden/README"), "application/octet-stream");

	let part = asked("GET /tok/v.mp4 HTTP/1.1", &["Range: bytes=10-19"]).expect("asked");
	assert_eq!(part.hub_range(), 10..20);
	let head = part.head(1234).expect("a head");
	assert!(head.starts_with("HTTP/1.1 206 Partial Content\r\n"), "{head}");
	assert!(head.contains("Content-Range: bytes 10-19/1234\r\n"), "{head}");
	assert!(head.contains("Content-Length: 10\r\n"), "{head}");
	let open = asked("GET /tok/v.mp4 HTTP/1.1", &["range: bytes=1000-"]).expect("asked");
	let head = open.head(1234).expect("a head");
	assert!(head.contains("Content-Range: bytes 1000-1233/1234\r\n"), "{head}");
	assert_eq!(open.head(10), Err(Status::Range(10)));
	let several = asked("GET /tok/v.mp4 HTTP/1.1", &["Range: bytes=0-1,5-6"]).expect("asked");
	assert_eq!(several.range, None, "answered whole");

	let peek = asked("HEAD /tok/v.mp4 HTTP/1.1", &["Range: bytes=10-19"]).expect("asked");
	assert_eq!(peek.hub_range(), 0..0, "no bytes but the size");
	let head = peek.head(1234).expect("a head");
	assert!(head.contains("Content-Length: 1234\r\n"), "{head}");
}

/// A forwarded port lets through a connection whose first request carries
/// the secret's cookie; one with another secret, or none, is refused, and
/// so is the gate address there: only the files server opens it.
#[test]
fn forwarded_ports_let_through_only_what_carries_the_secret() {
	let head = |line: &str, cookie: Option<&str>| {
		let cookie = cookie.map_or_else(String::new, |c| format!("Cookie: a=1; {c}\r\n"));
		format!("{line}\r\nHost: 127.0.0.1:9\r\n{cookie}\r\n").into_bytes()
	};
	let carries = |head: &[u8]| carries(head, "tern-7", "s3cret");
	assert!(carries(&head("GET /api HTTP/1.1", Some("tern-7=s3cret"))));
	assert!(!carries(&head("GET /api HTTP/1.1", Some("tern-7=guess1"))));
	assert!(!carries(&head("GET /api HTTP/1.1", Some("tern-8=s3cret"))));
	assert!(!carries(&head("GET /api HTTP/1.1", None)));
	assert!(!carries(&head("GET /.tern-gate/s3cret/9/app HTTP/1.1", None)));
}

/// The page's server never sees a gate's cookie, this port's or another's,
/// persistent connections are rewritten to close after one request unless both
/// `Connection: upgrade` and `Upgrade` are present, and ambiguous framing
/// headers are rejected.
#[test]
fn forwarded_requests_drop_the_gate_cookie_and_force_close() {
	let mixed = b"GET / HTTP/1.1\r\nHost: 127.0.0.1:9\r\nConnection: keep-alive\r\nKeep-Alive: \
	              timeout=5\r\nProxy-Connection: keep-alive\r\nCookie: a=1; tern-7=s3cret; tern-52011=other; tern-theme=dark; b=2\r\n\r\n";
	let parsed = forward_head(mixed).expect("valid");
	assert!(!parsed.head_request);
	assert_eq!(parsed.body, ForwardBody::Empty);
	assert!(parsed.upgrade.is_empty());
	assert_eq!(
		parsed.head,
		b"GET / HTTP/1.1\r\nHost: 127.0.0.1:9\r\nCookie: a=1; tern-theme=dark; b=2\r\nConnection: close\r\n\r\n"
	);

	let alone = b"HEAD /app HTTP/1.1\r\ncookie: tern-7=s3cret\r\nAccept: */*\r\n\r\n";
	let parsed = forward_head(alone).expect("valid");
	assert!(parsed.head_request);
	assert_eq!(parsed.body, ForwardBody::Empty);
	assert!(parsed.upgrade.is_empty());
	assert_eq!(parsed.head, b"HEAD /app HTTP/1.1\r\nAccept: */*\r\nConnection: close\r\n\r\n");

	let upgrade = b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1:9\r\nConnection: keep-alive, \
	                Upgrade\r\nUpgrade: websocket\r\nCookie: a=1; tern-7=s3cret\r\n\r\n";
	let parsed = forward_head(upgrade).expect("valid");
	assert!(!parsed.head_request);
	assert_eq!(parsed.body, ForwardBody::Empty);
	assert_eq!(parsed.upgrade, vec![b"websocket".to_vec()]);
	assert_eq!(
		parsed.head,
		b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1:9\r\nConnection: Upgrade\r\nUpgrade: \
		  websocket\r\nCookie: a=1\r\n\r\n"
	);

	// `Upgrade` without `Connection: upgrade` is downgraded to a normal close
	// request with no upgrade eligibility.
	let bare_upgrade =
		b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1:9\r\nUpgrade: websocket\r\nCookie: tern-7=s3cret\r\n\r\n";
	let parsed = forward_head(bare_upgrade).expect("valid");
	assert!(parsed.upgrade.is_empty());
	assert_eq!(parsed.head, b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1:9\r\nConnection: close\r\n\r\n");

	// `Upgrade` paired with a fixed body still tracks HTTP body framing.
	let upgrade_with_len = b"POST /ws HTTP/1.1\r\nHost: 127.0.0.1:9\r\nConnection: \
	                         Upgrade\r\nUpgrade: websocket\r\nContent-Length: 4\r\n\r\n";
	let parsed = forward_head(upgrade_with_len).expect("valid");
	assert_eq!(parsed.body, ForwardBody::Fixed(4));
	assert_eq!(parsed.upgrade, vec![b"websocket".to_vec()]);

	// Valid `Transfer-Encoding` uses chunked framing; non-UTF-8 extension header
	// bytes survive untouched.
	let chunked = b"POST /upload HTTP/1.1\r\nHost: 127.0.0.1:9\r\nX-Opaque: \
	                \xff\xfe\r\nTransfer-Encoding: gzip, chunked\r\nCookie: tern-7=s3cret\r\n\r\n";
	assert!(carries(chunked, "tern-7", "s3cret"));
	let parsed = forward_head(chunked).expect("valid");
	assert_eq!(parsed.body, ForwardBody::Chunked);
	assert_eq!(
		parsed.head,
		b"POST /upload HTTP/1.1\r\nHost: 127.0.0.1:9\r\nX-Opaque: \xff\xfe\r\nTransfer-Encoding: \
		  gzip, chunked\r\nConnection: close\r\n\r\n"
	);

	// Unsupported, non-final, or duplicate `Transfer-Encoding` and conflicting
	// framing are rejected with `400 Bad Request`.
	for bad in [
		&b"POST /api HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 10\r\nCookie: tern-7=s3cret\r\n\r\n"[..],
		b"POST /api HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\nCookie: tern-7=s3cret\r\n\r\n",
		b"POST /api HTTP/1.1\r\nTransfer-Encoding: foo\r\n\r\n",
		b"POST /api HTTP/1.1\r\nTransfer-Encoding: gzip\r\n\r\n",
		b"POST /api HTTP/1.1\r\nTransfer-Encoding: chunked, chunked\r\n\r\n",
		b"POST /api HTTP/1.1\r\nTransfer-Encoding: chunked, gzip\r\n\r\n",
		b"GET /ws HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
	] {
		assert_eq!(forward_head(bad), Err(Status::Bad), "{bad:?}");
	}
}

#[test]
fn response_heads_replace_keep_alive_with_close_except_informational_and_upgrade() {
	let keep = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\nKeep-Alive: \
	             timeout=5\r\n\r\n";
	let (out, kind) = close_response_head(keep, false, &[]).expect("valid 200");
	assert_eq!(kind, ResponseHead::Final(DownBody::Fixed(2)));
	assert_eq!(out, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n");

	// Non-UTF-8 reason phrase and header bytes still rewrite persistence and
	// preserve `Content-Length` instead of falling back to close-delimited.
	let non_utf8 = b"HTTP/1.1 200 \xffOK\r\nX-Note: caf\xe9\r\nContent-Length: 2\r\nConnection: \
	                 keep-alive\r\n\r\n";
	let (out, kind) = close_response_head(non_utf8, false, &[]).expect("valid non-utf8 200");
	assert_eq!(kind, ResponseHead::Final(DownBody::Fixed(2)));
	assert_eq!(
		out,
		b"HTTP/1.1 200 \xffOK\r\nX-Note: caf\xe9\r\nContent-Length: 2\r\nConnection: close\r\n\r\n"
	);

	let switching = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: WebSocket\r\nConnection: \
	                  Upgrade\r\n\r\n";
	let requested = vec![b"websocket".to_vec()];
	let (out, kind) = close_response_head(switching, false, &requested).expect("matching 101");
	assert_eq!(kind, ResponseHead::Upgrade);
	assert_eq!(out, switching);

	// Unexpected, unconfirmed, or protocol-mismatched `101` responses fail.
	assert_eq!(
		close_response_head(switching, false, &[])
			.unwrap_err()
			.kind(),
		io::ErrorKind::InvalidData
	);
	let missing_conn = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n";
	assert_eq!(
		close_response_head(missing_conn, false, &requested)
			.unwrap_err()
			.kind(),
		io::ErrorKind::InvalidData
	);
	let mismatched = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: h2c\r\nConnection: \
	                   Upgrade\r\n\r\n";
	assert_eq!(
		close_response_head(mismatched, false, &requested)
			.unwrap_err()
			.kind(),
		io::ErrorKind::InvalidData
	);

	let interim = b"HTTP/1.1 100 Continue\r\n\r\n";
	let (out, kind) = close_response_head(interim, false, &requested).expect("100");
	assert_eq!(kind, ResponseHead::Informational);
	assert_eq!(out, interim);
}

/// A `localhost` address loads through the gate on the files server, never
/// on its forwarded port, which sends requests on to the host. The gate sets
/// the cookie and sends the page on to its port (never to another site), and
/// what the web view reports at either maps back to the host's address. A gate
/// address with another secret, or of a port not forwarded, opens nothing.
#[test]
fn localhost_addresses_open_through_the_files_server() {
	let rt = runtime();
	let origin =
		Origin::start(rt.handle().clone(), Weak::new(), stencil_thread::Wake::Noop).expect("starts");
	let page = "http://localhost:8054/app?x=1#top";
	let loaded = origin.load(page, true).expect("forwarded");
	let local = origin.forwards.lock()[0].local;
	let secret = origin.secret.clone();
	assert_eq!(
		loaded,
		format!("http://127.0.0.1:{}{GATE}{secret}/{local}/app?x=1#top", origin.port)
	);
	assert_eq!(origin.load(page, true), Some(loaded.clone()), "one port per host port");
	assert_eq!(origin.shown(&loaded).as_deref(), Some(page));
	let there = format!("http://127.0.0.1:{local}/app?x=1#top");
	assert_eq!(origin.shown(&there).as_deref(), Some(page));

	let head =
		|target: &str| format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").into_bytes();
	let answer = origin
		.opened(&head(&format!("{GATE}{secret}/{local}//evil.example/?x=1")))
		.expect("opened");
	assert!(answer.starts_with("HTTP/1.1 303 See Other\r\n"), "{answer}");
	let location = format!("Location: http://127.0.0.1:{local}/evil.example/?x=1\r\n");
	assert!(answer.contains(&location), "{answer}");
	let cookie = format!("Set-Cookie: {}={secret}; Path=/;", origin.cookie());
	assert!(answer.contains(&cookie), "{answer}");
	let root = origin
		.opened(&head(&format!("{GATE}{secret}/{local}")))
		.expect("opened");
	assert!(root.contains(&format!("Location: http://127.0.0.1:{local}/\r\n")), "{root}");
	let other = "0".repeat(secret.len());
	assert_eq!(origin.opened(&head(&format!("{GATE}{other}/{local}/app"))), None);
	assert_eq!(origin.opened(&head(&format!("{GATE}{secret}/1/app"))), None);
	assert_eq!(origin.opened(&head("/app")), None);
	let split = format!("{GATE}{secret}/{local}/a\nSet-Cookie:x=1");
	assert_eq!(origin.opened(&head(&split)), None, "no header of the target's own");
}

/// Reads `stream` to its end.
async fn answer(stream: &mut TcpStream) -> String {
	let mut read = Vec::new();
	stream.read_to_end(&mut read).await.expect("an answer");
	String::from_utf8(read).expect("text")
}

/// A page's request reaches the window as the file to read on the host and
/// the range; what the window hands back, piece by piece, is the response's
/// body, typed by extension. A file the hub cannot find is `404`, and a
/// file outside the grant is refused without asking the window.
#[test]
fn the_files_server_streams_what_the_window_reads_from_the_host() {
	let rt = runtime();
	rt.block_on(async {
		let origin =
			Origin::start(tokio::runtime::Handle::current(), Weak::new(), stencil_thread::Wake::Noop)
				.expect("starts");
		let loaded = origin
			.load("file:///home/me/report/index.html", false)
			.expect("mapped");
		let token = token_of(&origin, &loaded).to_owned();
		let port = origin.port;
		let request = move |path: &str| {
			let path = path.to_owned();
			async move {
				let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
					.await
					.expect("connects");
				let head = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
				stream.write_all(head.as_bytes()).await.expect("asks");
				answer(&mut stream).await
			}
		};
		let window = async {
			let ask = origin.taken.recv_async().await.expect("an ask");
			assert_eq!(
				(ask.path.as_str(), ask.range.clone()),
				("/home/me/report/app.js", 0..u64::MAX)
			);
			assert!(
				ask.piece(bytes::Bytes::from_static(b"export const a "), 19, false),
				"the page reads"
			);
			assert!(ask.piece(bytes::Bytes::from_static(b"= 1;"), 19, true), "the page reads");
		};
		let missing = async {
			let ask = origin.taken.recv_async().await.expect("an ask");
			assert_eq!(ask.path, "/home/me/report/gone.png");
			ask.fail(wire::Error::NotFound);
		};
		let (script, ()) = tokio::join!(request(&format!("/{token}/app.js")), window);
		let (head, body) = script.split_once("\r\n\r\n").expect("a head");
		assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
		assert!(head.contains("Content-Type: text/javascript; charset=utf-8"), "{head}");
		assert!(head.contains("Content-Length: 19"), "{head}");
		assert_eq!(body, "export const a = 1;");
		let (gone, ()) = tokio::join!(request(&format!("/{token}/gone.png")), missing);
		assert!(gone.starts_with("HTTP/1.1 404 "), "{gone}");
		let outside = request(&format!("/{token}/../../.ssh/id_ed25519")).await;
		assert!(outside.starts_with("HTTP/1.1 403 "), "{outside}");
		assert!(origin.taken.is_empty(), "nothing asked of the window");
	});
}

/// Per-operation timeout for loopback forwarding tests so regressions surface
/// as explicit failures instead of hanging.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

async fn timed<F: std::future::Future>(label: &str, fut: F) -> F::Output {
	tokio::time::timeout(IO_TIMEOUT, fut)
		.await
		.unwrap_or_else(|_| panic!("{label} timed out"))
}

async fn read_head_timed(host: &mut tokio::io::DuplexStream) -> Vec<u8> {
	timed("read request head", async {
		let mut buf = Vec::new();
		let mut tmp = [0u8; 1024];
		while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
			let n = host.read(&mut tmp).await.expect("host reads head");
			assert!(n > 0, "unexpected EOF reading head");
			buf.extend_from_slice(&tmp[..n]);
		}
		buf
	})
	.await
}

async fn answer_bytes_timed(stream: &mut TcpStream) -> Vec<u8> {
	timed("client reads answer", async {
		let mut read = Vec::new();
		stream.read_to_end(&mut read).await.expect("an answer");
		read
	})
	.await
}

async fn answer_timed(stream: &mut TcpStream) -> String {
	String::from_utf8(answer_bytes_timed(stream).await).expect("text")
}

/// Connects a local client TCP pair through `forward_connection` to an
/// in-memory `(host_recv, host_send)` tunnel pair.
async fn spawn_forwarded(
	raw_request: Vec<u8>,
) -> (TcpStream, tokio::io::DuplexStream, tokio::task::JoinHandle<io::Result<()>>) {
	let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
		.await
		.expect("listener");
	let addr = listener.local_addr().expect("addr");
	let mut client = timed("connect", TcpStream::connect(addr))
		.await
		.expect("connect");
	let (mut proxy_tcp, _) = timed("accept", listener.accept()).await.expect("accept");
	timed("write request", client.write_all(&raw_request))
		.await
		.expect("write request");

	let (head, rest) = timed("read_head", pages::read_head(&mut proxy_tcp))
		.await
		.expect("read head");
	let req = forward_head(&head).expect("forward_head");
	let (proxy_end, host_end) = tokio::io::duplex(64 << 10);
	let (recv, send) = tokio::io::split(proxy_end);
	let handle = tokio::spawn(forward_connection(proxy_tcp, send, recv, req, rest));
	(client, host_end, handle)
}

/// A separator arriving in the same read as the excess byte does not
/// change the limit on a response head or a chunk line.
#[test]
fn forwarded_head_limits_include_the_separator() {
	runtime().block_on(async {
		let mut buf = vec![b'x'; MAX_HEAD - 3];
		let err = read_head_from(&mut &b"\r\n\r\n"[..], &mut buf)
			.await
			.expect_err("oversized response head");
		assert_eq!(err.kind(), io::ErrorKind::InvalidData);
		let mut buf = vec![b'0'; MAX_HEAD - 1];
		let err = read_crlf_line(&mut &b"\r\n"[..], &mut buf)
			.await
			.expect_err("oversized chunk line");
		assert_eq!(err.kind(), io::ErrorKind::InvalidData);
	});
}

/// The host can reject an upload before it starts. The client ends its
/// write half on seeing the rejection, but still reads the explanation.
#[test]
fn a_refused_upload_still_delivers_the_response_body() {
	runtime().block_on(async {
		let req = b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nExpect: \
		            100-continue\r\nCookie: tern-7=s3cret\r\n\r\n";
		let (mut client, mut host, proxy) = spawn_forwarded(req.to_vec()).await;
		let _ = read_head_timed(&mut host).await;
		host
			.write_all(b"HTTP/1.1 413 Content Too Large\r\nContent-Length: 3\r\n\r\n")
			.await
			.expect("refused");
		let (head, _) = timed("refusal", pages::read_head(&mut client))
			.await
			.expect("head");
		assert!(head.starts_with(b"HTTP/1.1 413 "));
		client.shutdown().await.expect("no upload");
		let mut byte = [0];
		assert_eq!(
			timed("end of upload", host.read(&mut byte))
				.await
				.expect("read"),
			0
		);
		host.write_all(b"big").await.expect("explanation");
		assert_eq!(answer_timed(&mut client).await, "big");
		timed("proxy", proxy)
			.await
			.expect("proxy task")
			.expect("ok");
	});
}

#[test]
fn forwarded_connections_block_keep_alive_and_pipelined_cookie_leaks() {
	let rt = runtime();
	rt.block_on(async {
		let mut tmp = [0u8; 1024];

		// 1. Stubborn Keep-Alive server + pipelined second request carrying
		//    secret cookie.
		let reqs = concat!(
			"GET /first HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\nCookie: keep=1; \
			 tern-7=s3cret\r\n\r\n",
			"GET /second HTTP/1.1\r\nHost: localhost\r\nCookie: tern-7=s3cret\r\n\r\n",
		)
		.as_bytes()
		.to_vec();
		let (mut client, mut host, proxy_task) = spawn_forwarded(reqs).await;
		let buf = read_head_timed(&mut host).await;
		let received = String::from_utf8_lossy(&buf);
		assert!(received.contains("Connection: close\r\n"), "{received}");
		assert!(received.contains("Cookie: keep=1\r\n"), "{received}");
		assert!(!received.contains("s3cret"), "{received}");
		assert!(!received.contains("/second"), "{received}");

		host
			.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok")
			.await
			.expect("host replies");
		let resp = answer_timed(&mut client).await;
		assert!(resp.contains("Connection: close\r\n"), "{resp}");
		assert!(resp.ends_with("\r\n\r\nok"), "{resp}");
		let mut tail = Vec::new();
		timed("host tail 1", host.read_to_end(&mut tail))
			.await
			.expect("eof");
		let tail_text = String::from_utf8_lossy(&tail);
		assert!(!tail_text.contains("s3cret") && !tail_text.contains("/second"), "{tail_text}");
		timed("proxy 1", proxy_task)
			.await
			.expect("proxy task")
			.expect("ok");

		// 2. POST with Content-Length: 5 followed immediately by pipelined second
		//    request.
		let post = concat!(
			"POST /submit HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nCookie: \
			 tern-7=s3cret\r\n\r\n",
			"hello",
			"GET /leak HTTP/1.1\r\nHost: localhost\r\nCookie: tern-7=s3cret\r\n\r\n",
		)
		.as_bytes()
		.to_vec();
		let (mut client, mut host, proxy_task) = spawn_forwarded(post).await;
		let received = timed("read post body", async {
			let mut received = Vec::new();
			loop {
				if let Some(pos) = received.windows(4).position(|w| w == b"\r\n\r\n")
					&& received.len() >= pos + 4 + 5
				{
					return received;
				}
				let n = host.read(&mut tmp).await.expect("host reads post");
				assert!(n > 0);
				received.extend_from_slice(&tmp[..n]);
			}
		})
		.await;
		let received_str = String::from_utf8_lossy(&received);
		assert!(received_str.ends_with("\r\n\r\nhello"), "{received_str}");
		assert!(
			!received_str.contains("/leak") && !received_str.contains("s3cret"),
			"{received_str}"
		);
		// Confirm the request write side has not prematurely sent FIN before
		// server replies.
		tokio::task::yield_now().await;
		let mut probe = [0u8; 16];
		let mut read_buf = tokio::io::ReadBuf::new(&mut probe);
		let polled = std::future::poll_fn(|cx| {
			std::task::Poll::Ready(std::pin::Pin::new(&mut host).poll_read(cx, &mut read_buf))
		})
		.await;
		assert!(polled.is_pending(), "host stream should remain open without premature FIN");
		host
			.write_all(
				b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: \
		                  keep-alive\r\n\r\n2\r\nok\r\n0\r\n\r\n",
			)
			.await
			.expect("host chunked reply");
		let resp = answer_timed(&mut client).await;
		assert!(resp.contains("Connection: close\r\n"), "{resp}");
		assert!(resp.ends_with("2\r\nok\r\n0\r\n\r\n"), "{resp}");
		let mut tail = Vec::new();
		timed("host tail 2", host.read_to_end(&mut tail))
			.await
			.expect("eof");
		assert!(!String::from_utf8_lossy(&tail).contains("s3cret"));
		timed("proxy 2", proxy_task)
			.await
			.expect("proxy task")
			.expect("ok");

		// 3. POST with Transfer-Encoding: chunked followed immediately by
		//    pipelined `/leak` carrying the secret cookie.
		let chunked_post = concat!(
			"POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nCookie: \
			 tern-7=s3cret\r\n\r\n",
			"5\r\nhello\r\n0\r\n\r\n",
			"GET /leak HTTP/1.1\r\nHost: localhost\r\nCookie: tern-7=s3cret\r\n\r\n",
		)
		.as_bytes()
		.to_vec();
		let (mut client, mut host, proxy_task) = spawn_forwarded(chunked_post).await;
		let received = timed("read chunked post", async {
			let mut received = Vec::new();
			loop {
				if received.windows(5).any(|w| w == b"0\r\n\r\n") {
					return received;
				}
				let n = host.read(&mut tmp).await.expect("host reads chunked post");
				assert!(n > 0);
				received.extend_from_slice(&tmp[..n]);
			}
		})
		.await;
		let received_str = String::from_utf8_lossy(&received);
		assert!(received_str.ends_with("\r\n\r\n5\r\nhello\r\n0\r\n\r\n"), "{received_str}");
		assert!(
			!received_str.contains("/leak") && !received_str.contains("s3cret"),
			"{received_str}"
		);
		host
			.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok")
			.await
			.expect("host chunked post reply");
		let resp = answer_timed(&mut client).await;
		assert!(resp.contains("Connection: close\r\n"), "{resp}");
		assert!(resp.ends_with("\r\n\r\nok"), "{resp}");
		let mut tail = Vec::new();
		timed("host tail 3", host.read_to_end(&mut tail))
			.await
			.expect("eof");
		assert!(!String::from_utf8_lossy(&tail).contains("s3cret"));
		timed("proxy 3", proxy_task)
			.await
			.expect("proxy task")
			.expect("ok");

		// 4. Upgrade with pipelined `/leak` bytes withheld until `101`, then
		//    discarded when host rejects with `200 OK`.
		let rejected_ws = concat!(
			"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: \
			 websocket\r\nCookie: tern-7=s3cret\r\n\r\n",
			"GET /leak HTTP/1.1\r\nHost: localhost\r\nCookie: tern-7=s3cret\r\n\r\n",
		)
		.as_bytes()
		.to_vec();
		let (mut client, mut host, proxy_task) = spawn_forwarded(rejected_ws).await;
		let head_buf = read_head_timed(&mut host).await;
		let head_str = String::from_utf8_lossy(&head_buf);
		assert!(!head_str.contains("s3cret") && !head_str.contains("/leak"), "{head_str}");
		tokio::time::sleep(Duration::from_millis(20)).await;
		let mut read_buf = tokio::io::ReadBuf::new(&mut probe);
		let polled = std::future::poll_fn(|cx| {
			std::task::Poll::Ready(std::pin::Pin::new(&mut host).poll_read(cx, &mut read_buf))
		})
		.await;
		assert!(polled.is_pending(), "pipelined upgrade bytes must stay buffered before 101");
		host
			.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive\r\n\r\ndeny")
			.await
			.expect("host reply");
		let resp = answer_timed(&mut client).await;
		assert!(resp.contains("Connection: close\r\n"), "{resp}");
		assert!(resp.ends_with("deny"), "{resp}");
		let mut tail = Vec::new();
		timed("host tail 4", host.read_to_end(&mut tail))
			.await
			.expect("eof");
		assert!(!String::from_utf8_lossy(&tail).contains("s3cret"));
		timed("proxy 4", proxy_task)
			.await
			.expect("proxy task")
			.expect("ok");

		// 5a. Genuine matching `101 Switching Protocols` unlocks full-duplex
		//     WebSocket tunnel.
		let ws = b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: \
		           websocket\r\nCookie: keep=1; tern-7=s3cret\r\n\r\n"
			.to_vec();
		let (mut client, mut host, proxy_task) = spawn_forwarded(ws).await;
		let head_buf = read_head_timed(&mut host).await;
		let head_str = String::from_utf8_lossy(&head_buf);
		assert!(head_str.contains("Upgrade: websocket") && !head_str.contains("s3cret"));
		host
			.write_all(
				b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: \
		                  websocket\r\n\r\n",
			)
			.await
			.expect("101");
		client.write_all(b"ping").await.expect("client frame");
		let mut ping = [0u8; 4];
		timed("host reads ping", host.read_exact(&mut ping))
			.await
			.expect("host reads frame");
		assert_eq!(&ping, b"ping");
		host.write_all(b"pong").await.expect("host frame");
		drop(host);
		client.shutdown().await.expect("client shutdown");
		let resp = answer_timed(&mut client).await;
		assert!(resp.contains("HTTP/1.1 101 Switching Protocols"));
		assert!(resp.ends_with("pong"));
		timed("proxy 5a", proxy_task)
			.await
			.expect("proxy task")
			.expect("ok");

		// 5b. Mismatched `101` (`Upgrade: h2c` vs requested `websocket`) rejects
		//     the upgrade instead of unlocking raw client forwarding.
		let mismatch_ws = b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: \
		                    websocket\r\nCookie: tern-7=s3cret\r\n\r\n"
			.to_vec();
		let (mut client, mut host, proxy_task) = spawn_forwarded(mismatch_ws).await;
		let _ = read_head_timed(&mut host).await;
		host
			.write_all(
				b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n",
			)
			.await
			.expect("mismatched 101");
		let _ = client
			.write_all(b"GET /leak HTTP/1.1\r\nCookie: tern-7=s3cret\r\n\r\n")
			.await;
		let err = timed("proxy 5b", proxy_task)
			.await
			.expect("proxy task")
			.expect_err("mismatched 101 must fail");
		assert_eq!(err.kind(), io::ErrorKind::InvalidData);
		let mut tail = Vec::new();
		timed("host tail 5b", host.read_to_end(&mut tail))
			.await
			.expect("eof");
		assert!(!String::from_utf8_lossy(&tail).contains("s3cret"));

		// 6. Non-UTF-8 response head with `Content-Length: 2` and `Connection:
		//    keep-alive` on a host that keeps its stream open.
		let req = b"GET /bytes HTTP/1.1\r\nHost: localhost\r\nCookie: tern-7=s3cret\r\n\r\n".to_vec();
		let (mut client, mut host, proxy_task) = spawn_forwarded(req).await;
		let _ = read_head_timed(&mut host).await;
		host
			.write_all(
				b"HTTP/1.1 200 \xffOK\r\nX-Note: caf\xe9\r\nContent-Length: 2\r\nConnection: \
		                  keep-alive\r\n\r\nhi",
			)
			.await
			.expect("non-utf8 reply");
		let resp = answer_bytes_timed(&mut client).await;
		assert!(
			resp
				.windows(b"X-Note: caf\xe9".len())
				.any(|w| w == b"X-Note: caf\xe9")
		);
		assert!(
			resp
				.windows(b"Connection: close\r\n".len())
				.any(|w| w == b"Connection: close\r\n")
		);
		assert!(resp.ends_with(b"\r\n\r\nhi"));
		timed("proxy 6", proxy_task)
			.await
			.expect("proxy task")
			.expect("ok");
		drop(host);

		// 7. Malformed chunk sizes and bad chunk terminators error immediately
		//    instead of falling back to raw copy and hanging keep-alive hosts.
		for malformed in [
			&b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\nzz\r\n"[..],
			b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n2\r\nokXX",
		] {
			let req =
				b"GET /bad-chunk HTTP/1.1\r\nHost: localhost\r\nCookie: tern-7=s3cret\r\n\r\n".to_vec();
			let (_client, mut host, proxy_task) = spawn_forwarded(req).await;
			let _ = read_head_timed(&mut host).await;
			host
				.write_all(malformed)
				.await
				.expect("malformed chunked response");
			let err = timed("proxy 7", proxy_task)
				.await
				.expect("proxy task")
				.expect_err("malformed chunk must fail");
			assert_eq!(err.kind(), io::ErrorKind::InvalidData);
			drop(host);
		}
	});
}
