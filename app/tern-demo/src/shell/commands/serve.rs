//! `serve`: the current directory over HTTP on this device.

use std::{
	fs::File,
	io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
	net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
	path::{Path, PathBuf},
	time::Duration,
};

use flume::Sender;
use stencil_encoding::percent;

use super::{Cx, walk::entries};
use crate::shell::{io::Done, vfs::Vfs};

/// The port without one named.
const PORT: u16 = 8000;
/// Ports tried after it when it is taken.
const TRIES: u16 = 20;
/// How long a browser may take to ask.
const PATIENCE: Duration = Duration::from_secs(10);
/// How often new connections are looked for.
const LOOK: Duration = Duration::from_millis(50);
/// The longest line of a request, and the most of them.
const LINE: u64 = 8 * 1024;
const LINES: usize = 100;

/// Listens on `port`, or without one on the first free from [`PORT`].
fn listen(port: Option<u16>) -> io::Result<TcpListener> {
	let bind = |port| TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
	match port {
		Some(port) => bind(port),
		None => {
			(PORT + 1..PORT + TRIES).fold(bind(PORT), |bound, port| bound.or_else(|_| bind(port)))
		},
	}
}

pub(super) fn serve(cx: &mut Cx<'_>) -> Done {
	let named = cx
		.args
		.iter()
		.find(|arg| arg.starts_with(|c: char| c.is_ascii_digit()));
	let port = match named.map(|port| port.parse::<u16>()) {
		Some(Err(_)) => return cx.misused("the port must be a number below 65536"),
		Some(Ok(port)) => Some(port),
		None => None,
	};
	run(cx, port)
}

/// Serves the current directory until ⌃C.
pub(super) fn run(cx: &mut Cx<'_>, port: Option<u16>) -> Done {
	let listener = listen(port).and_then(|listener| {
		listener.set_nonblocking(true)?;
		Ok((listener.local_addr()?.port(), listener))
	});
	let (port, listener) = match listener {
		Ok(listener) => listener,
		Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
			return cx.fail("that port is taken; `serve` alone finds a free one");
		},
		Err(error) => return cx.fail(&format!("cannot listen: {error}")),
	};
	let url = format!("http://127.0.0.1:{port}/");
	let shown = cx.shell.state.vfs.tilde(&cx.shell.state.cwd);
	write!(
		cx.io,
		"Serving {shown} at \x1b]8;;{url}\x1b\\{url}\x1b]8;;\x1b\\\nOnly this device can open it. \
		 ⌃C stops it.\n"
	)?;
	let (say, said) = flume::unbounded();
	loop {
		cx.io.sleep(LOOK)?;
		while let Ok((stream, _)) = listener.accept() {
			let (vfs, root, say) =
				(cx.shell.state.vfs.clone(), cx.shell.state.cwd.clone(), say.clone());
			let started = stencil_thread::Builder::new("tern-demo-http", stencil_thread::Qos::User)
				.spawn(move || {
					if let Err(error) = answer(stream, &vfs, &root, &say) {
						tracing::debug!(%error, "a page of the demo computer's server was not sent");
					}
				});
			if let Err(error) = started {
				cx.say(&format!("no thread for a connection: {error}"))?;
			}
		}
		for line in said.try_iter().collect::<Vec<String>>() {
			write!(cx.io, "{line}\n")?;
		}
	}
}

/// What is sent back.
struct Page {
	/// `200 OK`.
	status: &'static str,
	/// Its kind.
	kind:   &'static str,
	/// More header lines, each with its end.
	more:   String,
	/// What it is.
	body:   Body,
}

/// The body of an answer.
enum Body {
	/// Bytes made here.
	Text(String),
	/// Part of a file: where it starts and its length.
	File(File, u64, u64),
}

/// A short page that says `text`.
fn note(status: &'static str, text: &str) -> Page {
	Page {
		status,
		kind: "text/html; charset=utf-8",
		more: String::new(),
		body: Body::Text(format!("<!doctype html><title>{status}</title><h1>{status}</h1><p>{text}")),
	}
}

/// Reads a request from `stream` and answers it.
fn answer(stream: TcpStream, vfs: &Vfs, root: &Path, say: &Sender<String>) -> io::Result<()> {
	stream.set_nonblocking(false)?;
	stream.set_read_timeout(Some(PATIENCE))?;
	stream.set_write_timeout(Some(PATIENCE))?;
	let mut reader = BufReader::new(stream);
	let line = |reader: &mut BufReader<TcpStream>| {
		let mut line = String::new();
		reader
			.by_ref()
			.take(LINE)
			.read_line(&mut line)
			.map(|_| line.trim_end().to_owned())
	};
	let request = line(&mut reader)?;
	if request.is_empty() {
		// A browser opens connections it may never use.
		return Ok(());
	}
	let mut range = None;
	for _ in 0..LINES {
		let header = line(&mut reader)?;
		let Some((name, value)) = header.split_once(':') else {
			break;
		};
		if name.eq_ignore_ascii_case("range") {
			range = Some(value.trim().to_owned());
		}
	}
	let mut words = request.split(' ');
	let (method, target) = (words.next().unwrap_or_default(), words.next().unwrap_or("/"));
	let page = match method {
		"GET" | "HEAD" => page(vfs, root, target, range.as_deref()),
		_ => note("405 Method Not Allowed", "This small server only gives files out."),
	};
	let _ = say.send(format!("{method} {target} {}", &page.status[..3]));
	let len = match &page.body {
		Body::Text(text) => text.len() as u64,
		Body::File(_, _, len) => *len,
	};
	let mut stream = reader.into_inner();
	write!(
		stream,
		"HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {len}\r\nCache-Control: \
		 no-store\r\nConnection: close\r\n{}\r\n",
		page.status, page.kind, page.more
	)?;
	if method == "HEAD" {
		return Ok(());
	}
	match page.body {
		Body::Text(text) => stream.write_all(text.as_bytes()),
		Body::File(mut file, start, len) => {
			file.seek(SeekFrom::Start(start))?;
			io::copy(&mut file.take(len), &mut stream).map(|_| ())
		},
	}
}

/// The page at `target` below `root`.
fn page(vfs: &Vfs, root: &Path, target: &str, range: Option<&str>) -> Page {
	let missing = || note("404 Not Found", "No such file here.");
	let path = target.split(['?', '#']).next().unwrap_or_default();
	let path = percent::decode_str_lossy(path).into_owned();
	// `resolve` keeps to the home; the server keeps to its directory.
	let Ok(mut real) = vfs.resolve(root, &format!("./{path}")) else {
		return missing();
	};
	if !real.starts_with(root) {
		return missing();
	}
	if real.is_dir() {
		if !path.ends_with('/') {
			let mut page = note("301 Moved Permanently", "It is a directory.");
			page.more = format!("Location: {}/\r\n", target.split(['?', '#']).next().unwrap_or("/"));
			return page;
		}
		match vfs.resolve(&real, "index.html") {
			Ok(index) if index.is_file() => real = index,
			_ => return listing(&real, &path),
		}
	}
	file(&real, range).unwrap_or_else(|_| missing())
}

/// The file at `path`, or the part of it `range` asks for: players ask for
/// parts, and play nothing without them.
fn file(path: &PathBuf, range: Option<&str>) -> io::Result<Page> {
	let file = File::open(path)?;
	let len = file.metadata()?.len();
	let part = range.and_then(|range| {
		let (first, last) = range.strip_prefix("bytes=")?.split_once('-')?;
		let (first, last) = if first.is_empty() {
			(len.saturating_sub(last.parse().ok()?), len.checked_sub(1)?)
		} else {
			let last = last.parse().unwrap_or(u64::MAX).min(len.checked_sub(1)?);
			(first.parse().ok()?, last)
		};
		(first <= last).then_some((first, last))
	});
	let (status, more, start, count) = match part {
		Some((first, last)) => (
			"206 Partial Content",
			format!("Accept-Ranges: bytes\r\nContent-Range: bytes {first}-{last}/{len}\r\n"),
			first,
			last - first + 1,
		),
		None => ("200 OK", "Accept-Ranges: bytes\r\n".to_owned(), 0, len),
	};
	Ok(Page { status, kind: kind(path), more, body: Body::File(file, start, count) })
}

/// The names in the directory at `real` as a page.
fn listing(real: &Path, shown: &str) -> Page {
	let escape = |text: &str| {
		text
			.replace('&', "&amp;")
			.replace('<', "&lt;")
			.replace('"', "&quot;")
	};
	let title = escape(shown);
	let mut body = format!(
		"<!doctype html><meta name=viewport content=\"width=device-width\"><meta \
		 charset=utf-8><title>{title}</title><style>body{{font:17px/1.6 \
		 system-ui;margin:24px;color-scheme:light \
		 dark}}ul{{padding:0;list-style:none}}</style><h1>{title}</h1><ul>"
	);
	if shown.trim_matches('/') != "" {
		body.push_str("<li><a href=\"../\">../</a>");
	}
	for (name, path) in entries(real) {
		if name.starts_with('.') {
			continue;
		}
		let end = if path.is_dir() { "/" } else { "" };
		// `./` keeps a name with a colon from being read as a scheme.
		let link = super::file_url(Path::new(&name));
		let link = link.trim_start_matches("file://");
		body.push_str(&format!("<li><a href=\"./{link}{end}\">{}{end}</a>", escape(&name)));
	}
	Page {
		status: "200 OK",
		kind:   "text/html; charset=utf-8",
		more:   String::new(),
		body:   Body::Text(body + "</ul>"),
	}
}

/// The kind of the file at `path`, by its name.
fn kind(path: &Path) -> &'static str {
	let end = path
		.extension()
		.unwrap_or_default()
		.to_string_lossy()
		.to_lowercase();
	match end.as_str() {
		"html" | "htm" => "text/html; charset=utf-8",
		"css" => "text/css; charset=utf-8",
		"js" | "mjs" => "text/javascript; charset=utf-8",
		"json" | "map" => "application/json",
		"svg" => "image/svg+xml",
		"png" => "image/png",
		"jpg" | "jpeg" => "image/jpeg",
		"gif" => "image/gif",
		"webp" => "image/webp",
		"ico" => "image/x-icon",
		"pdf" => "application/pdf",
		"wasm" => "application/wasm",
		"woff2" => "font/woff2",
		"mp4" => "video/mp4",
		"mov" => "video/quicktime",
		"mp3" => "audio/mpeg",
		"wav" => "audio/wav",
		"txt" | "md" | "py" | "rs" | "ts" | "toml" | "yaml" | "yml" | "sh" | "csv" | "log" | "" => {
			"text/plain; charset=utf-8"
		},
		_ => "application/octet-stream",
	}
}
