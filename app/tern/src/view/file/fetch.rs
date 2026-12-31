//! Bytes, stats and searches asked of a host's file hub: media, downloads,
//! assets, hex pages and other blocks' reads.

use super::*;

/// Streams remote document `id`'s file (`file`) into a local copy for the
/// platform's reader or player.
pub(super) fn copy_external(app: &mut Tern, id: u64, file: &FileRef, head: Arc<[u8]>, size: u64) {
	stream_copy(app, ReadOwner::Document(id), file, head, size, move |app, copy| {
		if let Some(d) = app.files.doc_mut(id) {
			match copy {
				Ok(copy) => {
					d.local = Some(copy);
					d.load = Load::Ready;
				},
				Err(err) => d.load = Load::Failed(failure(&err)),
			}
		}
	});
}

/// Runs a blocking disk operation off the window thread. The file-service wake
/// delivers its answer unless the owner canceled it in the meantime.
pub(crate) fn worker_io<T: Send + 'static>(
	app: &mut Tern,
	owner: ReadOwner,
	job: impl FnOnce() -> T + Send + 'static,
	reply: impl FnOnce(&mut Tern, T) + 'static,
) {
	submit_io(app, Some(owner), job, reply);
}

/// [`worker_io`] for a followed link's lookup ([`super::paths::look_up`]),
/// which no block's reload or close cancels.
pub(super) fn link_io<T: Send + 'static>(
	app: &mut Tern,
	job: impl FnOnce() -> T + Send + 'static,
	reply: impl FnOnce(&mut Tern, T) + 'static,
) {
	submit_io(app, None, job, reply);
}

/// Whether a followed link's file is still being looked up: what it opens is
/// not in the session yet.
pub(crate) fn looking_up(app: &Tern) -> bool {
	app.files.io.iter().any(|(owner, _)| owner.is_none())
}

/// Runs `job` on the blocking pool, whose threads may wait for a disk or a
/// mount that never answers without taking one a frame's work needs.
fn submit_io<T: Send + 'static>(
	app: &mut Tern,
	owner: Option<ReadOwner>,
	job: impl FnOnce() -> T + Send + 'static,
	reply: impl FnOnce(&mut Tern, T) + 'static,
) {
	let (tx, rx) = flume::bounded(1);
	let wake = app.files.waker.clone();
	let run = move || {
		if tx.send(job()).is_ok() {
			wake.wake();
		}
	};
	#[cfg(native)]
	if let Err(error) = stencil_thread::blocking::run(stencil_thread::Qos::User, run) {
		tracing::error!(%error, "cannot start disk work");
		return;
	}
	#[cfg(not(native))]
	run();
	let mut reply = Some(reply);
	app.files.io.push((
		owner,
		Box::new(move || {
			let result = rx.try_recv().ok()?;
			let reply = reply.take()?;
			Some(Box::new(move |app: &mut Tern| reply(app, result)))
		}),
	));
}

pub(super) fn poll_io(app: &mut Tern) -> bool {
	let mut changed = false;
	let mut i = 0;
	while i < app.files.io.len() {
		if let Some(done) = (app.files.io[i].1)() {
			// In the order asked: links followed together open in turn.
			drop(app.files.io.remove(i));
			done(app);
			changed = true;
		} else {
			i += 1;
		}
	}
	changed
}

/// Streams a remote file to a native reader. Ask for the next chunk only
/// after the previous write has landed, bounding both memory and disk work.
pub(crate) fn stream_copy(
	app: &mut Tern,
	owner: ReadOwner,
	file: &FileRef,
	head: impl AsRef<[u8]> + Send + 'static,
	size: u64,
	reply: impl FnOnce(&mut Tern, Result<LocalCopy, wire::Error>) + 'static,
) {
	let key = match owner {
		ReadOwner::Document(id) | ReadOwner::Viewer(id) => id,
	};
	let target = file.clone();
	let path = file.clone();
	let at = head.as_ref().len() as u64;
	worker_io(
		app,
		owner,
		move || {
			use std::io::Write;
			let (mut out, copy) = LocalCopy::create(key, &path)?;
			out.write_all(head.as_ref())?;
			Ok((out, copy))
		},
		move |app, result: std::io::Result<_>| match result {
			Ok((out, copy)) => copy_more(app, owner, target, out, copy, at, size, Box::new(reply)),
			Err(err) => reply(app, Err(wire::Error::Io(err.to_string()))),
		},
	);
}

type CopyReply = Box<dyn FnOnce(&mut Tern, Result<LocalCopy, wire::Error>)>;

fn copy_more(
	app: &mut Tern,
	owner: ReadOwner,
	target: FileRef,
	mut out: std::fs::File,
	copy: LocalCopy,
	at: u64,
	size: u64,
	reply: CopyReply,
) {
	if at >= size {
		drop(out);
		reply(app, Ok(copy));
		return;
	}
	let end = size.min(at.saturating_add(1 << 20));
	let file = target.clone();
	range(app, owner, &file, Vec::new(), at..end, move |app, read| {
		let (bytes, actual_size) = match read {
			Ok(read) => read,
			Err(err) => return reply(app, Err(err)),
		};
		let next = at + bytes.len() as u64;
		worker_io(
			app,
			owner,
			move || {
				use std::io::Write;
				out.write_all(&bytes).map(|()| out)
			},
			move |app, result| match result {
				Ok(out) => copy_more(app, owner, target, out, copy, next, size.min(actual_size), reply),
				Err(err) => reply(app, Err(wire::Error::Io(err.to_string()))),
			},
		);
	});
}

/// Streams `file` for download `job` ([`crate::view::transfer::piece`] writes
/// each piece where it goes, [`crate::view::transfer::unread`] hears why not);
/// the hub's ticket.
#[cfg(desktop)]
pub fn fetch_download(app: &mut Tern, job: u64, file: &FileRef) -> u64 {
	let ticket = app.files.client.bytes(file, 0..u64::MAX);
	app.files.fetches.push(Fetch {
		ticket,
		what: Fetching::Download(job),
		bytes: Vec::new(),
		size: 0,
	});
	ticket
}

/// Streams a browser download through the ordinary windowed hub read.
#[cfg(wasm)]
pub(in crate::view) fn fetch_web_download(app: &mut Tern, read: crate::view::web_download::Read) {
	let (file, size) = read.source();
	let ticket = app.files.client.bytes(file, 0..size);
	app.files.fetches.push(Fetch {
		ticket,
		what: Fetching::WebDownload(read),
		bytes: Vec::new(),
		size: 0,
	});
}

/// Reads only the file's signature window, through the owning host's hub.
pub(crate) fn inspect(
	app: &mut Tern,
	id: ReadOwner,
	file: &FileRef,
	reply: impl FnOnce(&mut Tern, Result<(Vec<u8>, u64), wire::Error>) + 'static,
) {
	read_through(app, id, file, Vec::new(), stencil_editor::SNIFF_LEN as u64, reply);
}

/// Extends an inspected prefix through `end` without rereading the prefix.
pub(crate) fn read_through(
	app: &mut Tern,
	id: ReadOwner,
	file: &FileRef,
	bytes: Vec<u8>,
	end: u64,
	reply: impl FnOnce(&mut Tern, Result<(Vec<u8>, u64), wire::Error>) + 'static,
) {
	let from = bytes.len() as u64;
	range(app, id, file, bytes, from..end, reply);
}

fn range(
	app: &mut Tern,
	id: ReadOwner,
	file: &FileRef,
	bytes: Vec<u8>,
	range: std::ops::Range<u64>,
	reply: impl FnOnce(&mut Tern, Result<(Vec<u8>, u64), wire::Error>) + 'static,
) {
	let ticket = app.files.client.bytes(file, range);
	app.files.fetches.push(Fetch {
		ticket,
		what: Fetching::Read(id, Box::new(reply)),
		bytes,
		size: 0,
	});
}

/// Reads `file` whole as asset `path` of media viewer `id` (a model's
/// sibling file): the answer goes to the viewer (`MediaView::asset`).
pub fn fetch_asset(app: &mut Tern, id: u64, file: &FileRef, path: &str) {
	let ticket = app.files.client.bytes(file, 0..u64::MAX);
	app.files.fetches.push(Fetch {
		ticket,
		what: Fetching::Asset(id, path.to_owned()),
		bytes: Vec::new(),
		size: 0,
	});
}

/// Where image `src` (as a Markdown file `base` writes it) is on the file's
/// host: a `file://` URL's path; `/`-rooted, under the root of the
/// repository holding the file when it is there, as GitHub reads a
/// README's, else that absolute path; `~/` under the home; otherwise under
/// the file's folder. Its `?query` and `#fragment` (GitHub's
/// `#gh-dark-mode-only`) name no part of its file; its `%XX` escapes are
/// its name's. An image kept with a note is `note:<name>`, which the note's
/// hub reads ([`wire::Request::SaveNoteImage`]).
pub(super) fn asset_path(base: &FileRef, src: &str) -> PathBuf {
	if base.is_note()
		&& let Some(name) = wire::linked_image(src)
	{
		return PathBuf::from(format!("{}{name}", wire::NOTE_PREFIX));
	}
	let src = src.split(['#', '?']).next().unwrap_or(src);
	if let Some((path, ..)) = super::paths::file_url(src, base.host, &base.dir()) {
		return normalize(&path);
	}
	let name = stencil_encoding::percent::decode_str(src);
	let name = name.as_deref().unwrap_or(src);
	let dir = base.dir();
	if let Some(rest) = name.strip_prefix('/')
		&& crate::session::hosts::on_this_machine(base.host)
		&& let Some(root) = dir.ancestors().find(|d| d.join(".git").exists())
		&& root.join(rest).exists()
	{
		return normalize(&root.join(rest));
	}
	normalize(&super::paths::anchored(base.host, Path::new(name), || dir))
}

/// Drops owner `key`'s reads under way (a surface media viewer's file, its
/// local copy, its model's sibling files): it reloads or went. Their
/// answers are ignored; a copy's file is removed.
pub(crate) fn cancel_fetches(app: &mut Tern, key: u64) {
	cancel_reads(app, ReadOwner::Viewer(key));
	app.files
		.fetches
		.retain(|f| !matches!(f.what, Fetching::Asset(id, _) if id == key));
}

pub(super) fn cancel_reads(app: &mut Tern, owner: ReadOwner) {
	for fetch in app
		.files
		.fetches
		.extract_if(.., |f| matches!(f.what, Fetching::Read(id, _) if id == owner))
	{
		app.files.client.cancel_bytes(fetch.ticket);
	}
	app.files.io.retain(|(id, _)| *id != Some(owner));
}

/// Fetches External document `id`'s bytes for the hex view (they are not
/// held while the platform's reader shows the file).
pub(super) fn fetch_hex(app: &mut Tern, id: u64) {
	let Some(file) = app
		.files
		.doc_mut(id)
		.filter(|d| d.fetch.is_none())
		.map(|d| d.file.clone())
	else {
		return;
	};
	let local = if crate::session::hosts::on_this_machine(file.host) {
		Some(file.path.clone())
	} else {
		app.files
			.doc(id)
			.and_then(|d| d.local.as_ref())
			.map(|copy| copy.path().to_path_buf())
	};
	if let Some(path) = local {
		open_pages(app, id, path);
		return;
	}
	let ticket = app.files.client.bytes(&file, 0..u64::MAX);
	if let Some(d) = app.files.doc_mut(id) {
		d.fetch = Some((ticket, Vec::new()));
		d.load = Load::Loading { done: 0, total: d.size };
	}
}

/// A byte fetch finished: hands an asset to its view, opens Compare,
/// shows a remote External file's local copy, or keeps a block's bytes
/// for [`fetched_bytes`].
pub(super) fn fetched(app: &mut Tern, fetch: Fetch) {
	match fetch.what {
		Fetching::Read(_, reply) => reply(app, Ok((fetch.bytes, fetch.size))),
		Fetching::Thumbnail(reply) => reply(app, Some(fetch.bytes)),
		Fetching::Asset(block, path) => answer_asset(app, block, &path, Ok(Arc::from(fetch.bytes))),
		Fetching::Disk(block) => {
			let Tern { ui, stage, files, .. } = app;
			let Some(text) = files.doc_of_block(block).and_then(|d| d.text.clone()) else {
				return;
			};
			let Some(handle) = stage
				.registered::<stencil_editor::FileHandle>(block)
				.copied()
			else {
				return;
			};
			let text = text.borrow();
			let disk = stencil_textbuf::encoding::decode_as(&fetch.bytes, text.meta.stored.encoding);
			handle.with_view(ui, |ui, view| view.compare(ui, &text, &disk.rope));
		},
		Fetching::Note(block) => disk::fetched(app, block, &fetch.bytes),
		Fetching::Image(file) => app
			.notebooks
			.images
			.arrived(file, Ok(Arc::from(fetch.bytes))),
		Fetching::Block(block, key) => {
			app.files
				.arrived
				.push((block, key, Ok(Arc::from(fetch.bytes))));
		},
		// Parsed as its pieces came (`profiler::piece`).
		Fetching::Profile(_) => {},
		// Written as its pieces came (`transfer::piece`).
		#[cfg(desktop)]
		Fetching::Download(_) => {},
		#[cfg(wasm)]
		Fetching::WebDownload(_) => {},
		// Handed over as its pieces came.
		#[cfg(native)]
		Fetching::Page(_) => {},
	}
}

/// Hands asset `path` of file block `block` to its view.
pub(super) fn answer_asset(
	app: &mut Tern,
	block: u64,
	path: &str,
	bytes: Result<Arc<[u8]>, String>,
) {
	if let Some(handle) = file_handle(app, block) {
		handle.with_view(&mut app.ui, |ui, view| view.asset(ui, path, bytes));
	}
}

/// When the file at `path` on this machine last changed (ns since the
/// epoch), for a card the hub sent only the size for.
pub(super) fn local_mtime(path: &Path) -> Option<i64> {
	std::fs::metadata(path)
		.and_then(|m| m.modified())
		.ok()
		.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
		.and_then(|t| i64::try_from(t.as_nanos()).ok())
}

/// A modification time as people read it.
pub(super) fn modified(ns: i64) -> String {
	let secs = ns.div_euclid(1_000_000_000);
	jiff_like(secs)
}

/// `secs` since the epoch as `2026-09-29 08:41` in UTC (headless-stable).
pub(super) fn jiff_like(secs: i64) -> String {
	let days = secs.div_euclid(86_400);
	let rem = secs.rem_euclid(86_400);
	let (h, m) = (rem / 3600, (rem % 3600) / 60);
	// Civil from days (Howard Hinnant's algorithm).
	let z = days + 719_468;
	let era = z.div_euclid(146_097);
	let doe = z - era * 146_097;
	let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
	let y = yoe + era * 400;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let d = doy - (153 * mp + 2) / 5 + 1;
	let mo = if mp < 10 { mp + 3 } else { mp - 9 };
	let y = if mo <= 2 { y + 1 } else { y };
	format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}")
}

/// Asks `file`'s hub what it is; `reply` gets the answer.
pub fn stat(
	app: &mut Tern,
	file: &FileRef,
	reply: impl FnOnce(&mut Tern, Result<wire::Stat, wire::Error>) + 'static,
) {
	let ticket = app.files.client.stat(file);
	let reply: StatReply = Box::new(move |app, found| reply(app, found.map(|(_, stat)| stat)));
	app.files.stats.push((ticket, reply));
}

/// Asks `file`'s hub for its canonical path (a remote `~` expanded); `reply`
/// gets `None` when nothing is there.
pub(super) fn locate(
	app: &mut Tern,
	file: &FileRef,
	reply: impl FnOnce(&mut Tern, Option<PathBuf>) + 'static,
) {
	let ticket = app.files.client.stat(file);
	let reply: StatReply =
		Box::new(move |app, found| reply(app, found.ok().map(|(path, _)| PathBuf::from(path))));
	app.files.stats.push((ticket, reply));
}

/// Finds `query` in the project holding `dir` on `host` through its hub
/// ([`client::Files::search`]), ending the search before.
pub(in crate::view) fn search(app: &mut Tern, host: HostId, dir: &Path, query: &str) -> u64 {
	search_with_options(app, host, dir, query, stencil_files::search::SearchOptions::default())
}

/// Finds `query` in the project holding `dir` on `host` with explicit
/// [`stencil_files::search::SearchOptions`].
pub(in crate::view) fn search_with_options(
	app: &mut Tern,
	host: HostId,
	dir: &Path,
	query: &str,
	options: stencil_files::search::SearchOptions,
) -> u64 {
	let ticket = app
		.files
		.client
		.search_with_options(host, dir, query, options);
	// A search that fails at once (no link, an old daemon) is heard on the
	// next poll.
	app.files.waker.wake();
	ticket
}

/// Stops search `ticket` ([`search`]).
pub(in crate::view) fn end_search(app: &mut Tern, ticket: u64) {
	app.files.client.end_search(ticket);
}

/// Replaces matches across `dir`'s project on `host` through its hub.
pub(in crate::view) fn replace(
	app: &mut Tern,
	host: HostId,
	dir: &Path,
	query: &str,
	replacement: &str,
	options: stencil_files::search::SearchOptions,
	targets: Vec<wire::ReplaceTarget>,
) -> u64 {
	let ticket = app
		.files
		.client
		.replace(host, dir, query, replacement, options, targets);
	app.files.waker.wake();
	ticket
}

/// Queries workspace symbols across `dir`'s project on `host`.
pub(in crate::view) fn workspace_symbols(
	app: &mut Tern,
	host: HostId,
	dir: &Path,
	query: &str,
	limit: u32,
) -> u64 {
	let ticket = app.files.client.workspace_symbols(host, dir, query, limit);
	app.files.waker.wake();
	ticket
}

/// Stops workspace symbol query `ticket`.
pub(in crate::view) fn end_workspace_symbols(app: &mut Tern, ticket: u64) {
	app.files.client.end_workspace_symbols(ticket);
}

/// Asks the owning host for a bounded PNG preview, or `None` if the host
/// is unavailable or cannot generate it. No media bytes cross the link.
pub fn fetch_thumbnail(
	app: &mut Tern,
	file: &FileRef,
	reply: impl FnOnce(&mut Tern, Option<Vec<u8>>) + 'static,
) {
	let ticket = app.files.client.thumbnail(file);
	app.files.fetches.push(Fetch {
		ticket,
		what: Fetching::Thumbnail(Box::new(reply)),
		bytes: Vec::new(),
		size: 0,
	});
}

/// Reads into the window's image cache, even if the requesting pane closes.
pub(in crate::view) fn fetch_image(app: &mut Tern, file: FileRef) {
	let ticket = app.files.client.bytes(&file, 0..u64::MAX);
	app.files.fetches.push(Fetch {
		ticket,
		what: Fetching::Image(file),
		bytes: Vec::new(),
		size: 0,
	});
}

/// Reads `file` whole through its host's hub for block `block`: the bytes,
/// or why not, come from [`fetched_bytes`] under `key`.
pub fn fetch_bytes(app: &mut Tern, block: u64, file: &FileRef, key: String) {
	fetch_range(app, block, file, 0..u64::MAX, key);
}

/// [`fetch_bytes`] for `range` of `file`'s bytes alone.
pub fn fetch_range(
	app: &mut Tern,
	block: u64,
	file: &FileRef,
	range: std::ops::Range<u64>,
	key: String,
) {
	let ticket = app.files.client.bytes(file, range);
	app.files.fetches.push(Fetch {
		ticket,
		what: Fetching::Block(block, key),
		bytes: Vec::new(),
		size: 0,
	});
}

/// Block `block`'s [`fetch_bytes`] that ended since the last call: key,
/// and the bytes or why not.
pub fn fetched_bytes(app: &mut Tern, block: u64) -> Vec<(String, Fetched)> {
	app.files
		.arrived
		.extract_if(.., |(b, ..)| *b == block)
		.map(|(_, key, bytes)| (key, bytes))
		.collect()
}

/// Block `block`'s [`fetch_bytes`] under keys starting with `prefix` that
/// ended since the last call.
///
/// Each is its key, and the bytes or why not. Readers
/// sharing a block (a pane's images, a surface's file reads) each take
/// only their own.
pub fn fetched_bytes_under(app: &mut Tern, block: u64, prefix: &str) -> Vec<(String, Fetched)> {
	app.files
		.arrived
		.extract_if(.., |(b, key, _)| *b == block && key.starts_with(prefix))
		.map(|(_, key, bytes)| (key, bytes))
		.collect()
}

/// Reads profile block `block`'s `file` through its host's hub, at most
/// [`crate::view::profiler::MAX_PROFILE_BYTES`] of it, when that hub is reached
/// (`None`: not now). Its pieces go to [`crate::view::profiler::piece`] by the
/// returned ticket, a failure to [`crate::view::profiler::unread`].
pub(in crate::view) fn read_profile(app: &mut Tern, block: u64, file: &FileRef) -> Option<u64> {
	if !app.files.client.reaches(file.host) {
		return None;
	}
	let ticket = app
		.files
		.client
		.bytes(file, 0..crate::view::profiler::MAX_PROFILE_BYTES);
	app.files.fetches.push(Fetch {
		ticket,
		what: Fetching::Profile(block),
		bytes: Vec::new(),
		size: 0,
	});
	Some(ticket)
}
