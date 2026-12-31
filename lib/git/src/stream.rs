//! Streaming one file's diff into a [`DiffStream`].
//!
//! Both sides are read in chunks (worktree files directly, index and commit
//! blobs through `git cat-file`); [`diff`] reports the complete lines seen so
//! far, so the UI can show a provisional file view (and highlight it) long
//! before a large file finishes loading, and the aligned [`DiffDoc`] follows
//! once both sides are in.
//!
//! Only lines both sides agree on from the top are stable before the end:
//! any later input can change the alignment after the first mismatch.

use std::{
	fs::File,
	path::Path,
	process::Stdio,
	sync::atomic::{AtomicBool, Ordering},
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use stencil_i18n::tr;
use stencil_thread::{Builder, Qos};

use crate::{
	Encoding, GitError, Repo,
	asset::{self, MAX_FILE_BYTES, Sides, Source},
	diff,
	model::{DiffDoc, DiffRequest, ModeChange, Progress, Scope, Side, Update, Whitespace, short},
};

/// Bytes read per chunk.
const CHUNK: usize = 64 * 1024;

/// How many leading bytes are scanned for a NUL to call a side binary (as
/// git does).
const BINARY_PROBE: usize = 8000;

/// How often [`diff`] reports progress while the sides load.
const TICK: Duration = Duration::from_millis(16);

/// How often [`diff`] checks for finished readers and cancellation.
const POLL: Duration = Duration::from_millis(2);

/// Context lines around each change (as `git diff -U3`).
const CONTEXT: u32 = 3;

/// Changed lines past which the in-process differ hands over to git.
const MAX_EDIT: usize = 20_000;

/// Working-tree sides up to this size skip the provisional stream: `git diff`
/// shows them sooner than a stream would show anything. Their lines come in
/// one update with the doc ([`whole`]).
const STREAM_BYTES: u64 = 256 * 1024;

/// What a side's reader hands over to the final diff besides the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Read {
	/// Nothing: a worktree file (read from disk again when needed) or a blob
	/// read only in part (binary, too large, canceled).
	Nothing,
	/// The whole blob, in the stream.
	Blob,
	/// No such side.
	Missing,
}

/// One side's bytes and where its complete lines end.
#[derive(Debug, Default)]
struct SideState {
	/// Everything read so far.
	bytes:     Vec<u8>,
	/// End (exclusive, past the `\n`) of each complete line.
	line_ends: Vec<usize>,
	/// Finished: an unterminated last line counts as complete.
	done:      bool,
	/// A NUL within the probe window.
	binary:    bool,
	/// Over the size limit (no content kept).
	too_large: bool,
}

impl SideState {
	/// Appends `chunk`, recording line ends and a NUL in the probe window.
	fn append(&mut self, chunk: &[u8]) {
		let start = self.bytes.len();
		if start < BINARY_PROBE {
			self.binary |= chunk[..chunk.len().min(BINARY_PROBE - start)].contains(&0);
		}
		self.bytes.extend_from_slice(chunk);
		self.line_ends.extend(
			chunk
				.iter()
				.enumerate()
				.filter(|&(_, &b)| b == b'\n')
				.map(|(i, _)| start + i + 1),
		);
	}

	/// Marks the side complete; an unterminated last line becomes visible.
	fn finish(&mut self) {
		if self.done {
			return;
		}
		if self.line_ends.last().copied().unwrap_or(0) < self.bytes.len() {
			self.line_ends.push(self.bytes.len());
		}
		self.done = true;
	}

	/// Line `index` without its `\n`.
	fn line(&self, index: usize) -> &[u8] {
		let start = index
			.checked_sub(1)
			.map_or_default(|prev| self.line_ends[prev]);
		let line = &self.bytes[start..self.line_ends[index]];
		line.strip_suffix(b"\n").unwrap_or(line)
	}
}

/// Both sides and the stable prefix.
#[derive(Debug, Default)]
struct State {
	/// Old side.
	old:           SideState,
	/// New side.
	new:           SideState,
	/// Leading complete lines proven equal.
	stable_common: usize,
}

impl State {
	/// One side.
	const fn side(&self, side: Side) -> &SideState {
		match side {
			Side::Old => &self.old,
			Side::New => &self.new,
		}
	}

	/// One side, mutably.
	const fn side_mut(&mut self, side: Side) -> &mut SideState {
		match side {
			Side::Old => &mut self.old,
			Side::New => &mut self.new,
		}
	}

	/// Extends the stable prefix over newly completed equal lines.
	fn update_stable_common(&mut self) {
		let available = self.old.line_ends.len().min(self.new.line_ends.len());
		while self.stable_common < available
			&& self.old.line(self.stable_common) == self.new.line(self.stable_common)
		{
			self.stable_common += 1;
		}
	}

	/// The current progress.
	const fn progress(&self) -> Progress {
		Progress {
			old_lines:           self.old.line_ends.len(),
			new_lines:           self.new.line_ends.len(),
			stable_common_lines: self.stable_common,
			old_done:            self.old.done,
			new_done:            self.new.done,
			binary:              self.old.binary || self.new.binary,
			too_large:           self.old.too_large || self.new.too_large,
		}
	}
}

/// Two sides ingested incrementally from any threads; complete lines are
/// readable while the sides load.
#[derive(Debug, Default)]
pub struct DiffStream {
	/// Both sides.
	state: Mutex<State>,
}

impl DiffStream {
	/// An empty stream.
	pub fn new() -> Self {
		Self::default()
	}

	/// Appends a chunk of raw bytes to `side` (ignored once it finished).
	pub fn push(&self, side: Side, chunk: &[u8]) -> Progress {
		let mut state = self.state.lock();
		if !state.side(side).done {
			state.side_mut(side).append(chunk);
			state.update_stable_common();
		}
		state.progress()
	}

	/// Marks `side` complete.
	pub fn finish_side(&self, side: Side) -> Progress {
		let mut state = self.state.lock();
		state.side_mut(side).finish();
		state.update_stable_common();
		state.progress()
	}

	/// Marks `side` too large: its content is dropped and it is complete.
	pub fn mark_too_large(&self, side: Side) -> Progress {
		let mut state = self.state.lock();
		*state.side_mut(side) = SideState { too_large: true, ..SideState::default() };
		state.side_mut(side).finish();
		state.progress()
	}

	/// The current progress.
	pub fn progress(&self) -> Progress {
		self.state.lock().progress()
	}

	/// Complete lines of `side` from `from` on, as display text.
	pub fn lines(&self, side: Side, from: usize, encoding: Encoding) -> Vec<String> {
		side_lines(self.state.lock().side(side), from, encoding)
	}

	/// Everything read into the old and new side.
	pub fn into_bytes(self) -> [Vec<u8>; 2] {
		let state = self.state.into_inner();
		[state.old.bytes, state.new.bytes]
	}

	/// The lines completed since `sent` (advanced past them) as an update,
	/// or `None` when neither lines nor state changed since `last`.
	fn update(
		&self,
		sent: &mut [usize; 2],
		last: &mut Option<Progress>,
		encoding: Encoding,
	) -> Option<Update> {
		// One lock: the lines and the counts `sent` advances to agree.
		let state = self.state.lock();
		let progress = state.progress();
		let old_lines = side_lines(&state.old, sent[0], encoding);
		let new_lines = side_lines(&state.new, sent[1], encoding);
		drop(state);
		let changed = last.is_none_or(|l| {
			l.stable_common_lines != progress.stable_common_lines
				|| l.old_done != progress.old_done
				|| l.new_done != progress.new_done
				|| l.binary != progress.binary
				|| l.too_large != progress.too_large
		});
		let update = (changed || !old_lines.is_empty() || !new_lines.is_empty()).then(|| Update {
			old_offset: sent[0],
			old_lines,
			new_offset: sent[1],
			new_lines,
			progress,
		});
		*sent = [progress.old_lines, progress.new_lines];
		*last = Some(progress);
		update
	}
}

/// Complete lines of `s` from `from` on, as display text.
fn side_lines(s: &SideState, from: usize, encoding: Encoding) -> Vec<String> {
	(from.min(s.line_ends.len())..s.line_ends.len())
		.map(|i| diff::display(s.line(i), encoding))
		.collect()
}

/// Reads worktree file `path` into `side` in chunks: too large past
/// `max_bytes`, stopping early at binary content; a symlink reads as its
/// target path (as git stores it) and a missing file as empty.
pub fn read_file(
	stream: &DiffStream,
	side: Side,
	path: &Path,
	max_bytes: u64,
	cancel: &AtomicBool,
) -> std::io::Result<()> {
	let meta = match std::fs::symlink_metadata(path) {
		Ok(meta) => meta,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
			stream.finish_side(side);
			return Ok(());
		},
		Err(error) => return Err(error),
	};
	if meta.file_type().is_symlink() {
		let target = std::fs::read_link(path)?;
		stream.push(side, target.as_os_str().as_encoded_bytes());
		stream.finish_side(side);
		return Ok(());
	}
	if meta.len() > max_bytes {
		stream.mark_too_large(side);
		return Ok(());
	}
	let file = File::open(path)?;
	read_chunks(stream, side, file, max_bytes, cancel)?;
	stream.finish_side(side);
	Ok(())
}

/// Reads blob `spec` (`HEAD:path`, `:0:path`, `<id>:path`) into `side`
/// through `git cat-file blob`; a missing blob reads as empty.
fn read_blob(
	repo: &Repo,
	stream: &DiffStream,
	side: Side,
	spec: &str,
	max_bytes: u64,
	cancel: &AtomicBool,
) -> std::io::Result<Read> {
	if crate::builtin::selected(&repo.config.program) {
		let args = ["cat-file", "blob", spec];
		let answer = repo
			.command(&args)
			.and_then(|command| crate::output(command, &repo.config.program, &args, None))
			.map_err(std::io::Error::other)?;
		let whole = read_chunks(stream, side, answer.stdout.as_slice(), max_bytes, cancel)?;
		stream.finish_side(side);
		return Ok(match (whole, answer.code == Some(0)) {
			(false, _) => Read::Nothing,
			(true, true) => Read::Blob,
			(true, false) => Read::Missing,
		});
	}
	let started = Instant::now();
	let mut child = repo
		.command(&["cat-file", "blob", spec])
		.map_err(std::io::Error::other)?
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()
		.inspect_err(|error| tracing::warn!(error = %error, "cannot start git cat-file"))?;
	let stdout = child.stdout.take().expect("piped stdout");
	let read = read_chunks(stream, side, stdout, max_bytes, cancel);
	if !matches!(read, Ok(true)) {
		// Stopped early (binary, too large, canceled): the rest is unwanted.
		let _ = child.kill();
	}
	// A failed `cat-file` (no such blob) printed nothing: the side is empty.
	let status = child.wait()?;
	tracing::debug!(
		cmd = "cat-file",
		status = ?status.code(),
		elapsed = ?started.elapsed(),
		"git finished"
	);
	let whole = read?;
	stream.finish_side(side);
	Ok(match (whole, status.success()) {
		(false, _) => Read::Nothing,
		(true, true) => Read::Blob,
		(true, false) => Read::Missing,
	})
}

/// Pushes `reader`'s bytes into `side` until EOF (`true`), or binary
/// content, the size limit (the side becomes too large) or cancellation
/// (`false`).
fn read_chunks(
	stream: &DiffStream,
	side: Side,
	mut reader: impl std::io::Read,
	max_bytes: u64,
	cancel: &AtomicBool,
) -> std::io::Result<bool> {
	let mut buf = vec![0; CHUNK];
	let mut total = 0u64;
	loop {
		if cancel.load(Ordering::Relaxed) {
			return Ok(false);
		}
		let n = match reader.read(&mut buf) {
			Ok(0) => return Ok(true),
			Ok(n) => n,
			Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
			Err(error) => return Err(error),
		};
		total += n as u64;
		if total > max_bytes {
			stream.mark_too_large(side);
			return Ok(false);
		}
		if stream.push(side, &buf[..n]).binary {
			return Ok(false);
		}
	}
}

/// Loads one side from `source`.
fn read_source(
	repo: &Repo,
	stream: &DiffStream,
	side: Side,
	source: &Source,
	cancel: &AtomicBool,
) -> std::io::Result<Read> {
	match source {
		Source::None => {
			stream.finish_side(side);
			Ok(Read::Missing)
		},
		Source::Worktree(path) => {
			match repo.abs(path) {
				Ok(abs) => read_file(stream, side, &abs, MAX_FILE_BYTES, cancel)?,
				Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
					stream.finish_side(side);
				},
				Err(error) => return Err(error),
			}
			Ok(Read::Nothing)
		},
		Source::Blob(spec) => read_blob(repo, stream, side, spec, MAX_FILE_BYTES, cancel),
	}
}

/// Streams both sides of `req`, reporting complete lines through `emit`.
///
/// Reports come about every 16 ms and once more when both sides are in (so
/// every line arrives exactly once, and the last update is [`Progress::done`]),
/// then the aligned diff is returned. `canceled` is polled between chunks;
/// once it returns `true` the stream stops and the result is `None`.
///
/// A working-tree change whose sides are both at most [`STREAM_BYTES`] is not
/// streamed: the doc comes straight from [`diff::diff`], and a text change to
/// an existing file reports both sides whole in a single update just before
/// it, for the unchanged lines around its hunks. With either side over
/// [`MAX_FILE_BYTES`] the doc comes without updates.
///
/// A commit or range diff of two text sides with exact whitespace is
/// aligned in process from the streamed bytes ([`stencil_diff`], git's
/// default hunk function context); working-tree diffs (whose rows must
/// match what line staging applies), whitespace modes, binary, oversized,
/// image and LFS-pointer sides go through [`diff::diff`], handed the sizes
/// and blobs already read.
pub fn diff(
	repo: &Repo,
	req: &DiffRequest,
	canceled: &(dyn Fn() -> bool + Sync),
	emit: &mut dyn FnMut(Update),
) -> Result<Option<DiffDoc>, GitError> {
	let _span = tracing::debug_span!("diff_stream", path = %req.path).entered();
	let mut sides = Sides::of(repo, req)?;
	if matches!(req.scope, Scope::Staged | Scope::Unstaged) {
		sides.probe(repo, req)?;
		let largest = sides.largest();
		if largest <= STREAM_BYTES || largest > MAX_FILE_BYTES {
			if canceled() {
				return Ok(None);
			}
			let doc = diff::diff_sides(repo, req, &mut sides)?;
			if largest <= STREAM_BYTES
				&& sides.both()
				&& doc.assets.is_none()
				&& !doc.rows.is_empty()
				&& let Some(update) = whole(repo, &mut sides)
			{
				emit(update);
			}
			return Ok(Some(doc));
		}
	}
	let (old_source, new_source) = (&sides.old.source, &sides.new.source);
	let stream = DiffStream::new();
	let cancel = AtomicBool::new(false);
	let encoding = repo.config.encoding;
	let (mut sent, mut last) = ([0, 0], None);
	let readers = std::thread::scope(|scope| -> std::io::Result<_> {
		// The sides block on files and `git cat-file` pipes: a thread each.
		let old = Builder::new("git-diff-old", Qos::User)
			.spawn_scoped(scope, || read_source(repo, &stream, Side::Old, old_source, &cancel))?;
		let new = Builder::new("git-diff-new", Qos::User)
			.spawn_scoped(scope, || read_source(repo, &stream, Side::New, new_source, &cancel))
			// Stops the old side's reader, which the scope then waits for.
			.inspect_err(|_| cancel.store(true, Ordering::Relaxed))?;
		let mut next = Instant::now() + TICK;
		while !(old.is_finished() && new.is_finished()) {
			std::thread::sleep(POLL);
			if canceled() {
				cancel.store(true, Ordering::Relaxed);
				break;
			}
			if Instant::now() >= next {
				next = Instant::now() + TICK;
				emit_update(&stream, &mut sent, &mut last, encoding, emit);
			}
		}
		Ok((join(old), join(new)))
	});
	let (old, new) = readers.inspect_err(|error| {
		tracing::warn!(error = %error, "cannot start a diff reader thread");
	})?;
	if cancel.load(Ordering::Relaxed) {
		return Ok(None);
	}
	let (old, new) = (old?, new?);
	stream.finish_side(Side::Old);
	stream.finish_side(Side::New);
	let progress = stream.progress();
	emit_update(&stream, &mut sent, &mut last, encoding, emit);
	if canceled() {
		return Ok(None);
	}
	let committed =
		matches!(req.scope, Scope::Commit(_) | Scope::Range { .. } | Scope::Compare { .. });
	let in_process = committed
		&& req.whitespace == Whitespace::Exact
		&& !progress.binary
		&& !progress.too_large
		&& !asset::path_is_image(&req.path);
	let [old_bytes, new_bytes] = stream.into_bytes();
	for (known, read, bytes) in [(&mut sides.old, old, old_bytes), (&mut sides.new, new, new_bytes)]
	{
		match read {
			Read::Blob => known.read(Some(bytes)),
			Read::Missing => known.read(None),
			Read::Nothing => {},
		}
	}
	if in_process {
		let (old, new) = (sides.old.bytes(), sides.new.bytes());
		let lfs = asset::parse_lfs_pointer(old).is_some() || asset::parse_lfs_pointer(new).is_some();
		if !lfs && let Some(doc) = align(repo, req, sides.parent.as_deref(), old, new) {
			return Ok(Some(doc));
		}
	}
	diff::diff_sides(repo, req, &mut sides).map(Some)
}

/// Every line of both `sides` as one finished update. `None` when a side
/// cannot be read: the diff stands without the lines around its hunks.
fn whole(repo: &Repo, sides: &mut Sides) -> Option<Update> {
	let stream = DiffStream::new();
	let read = sides.read_blobs(repo).and_then(|()| {
		for (side, known) in [(Side::Old, &sides.old), (Side::New, &sides.new)] {
			if let Source::Worktree(_) = known.source {
				read_source(repo, &stream, side, &known.source, &AtomicBool::new(false))?;
			} else {
				stream.push(side, known.bytes());
				stream.finish_side(side);
			}
		}
		Ok(())
	});
	if let Err(error) = read {
		tracing::warn!(error = %error, "cannot read a diff's sides");
		return None;
	}
	stream.update(&mut [0, 0], &mut None, repo.config.encoding)
}

/// Queues the lines completed since the last update, if anything changed.
fn emit_update(
	stream: &DiffStream,
	sent: &mut [usize; 2],
	last: &mut Option<Progress>,
	encoding: Encoding,
	emit: &mut dyn FnMut(Update),
) {
	if let Some(update) = stream.update(sent, last, encoding) {
		emit(update);
	}
}

/// A reader thread's result (its panic re-raised).
fn join<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
	handle
		.join()
		.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// The aligned diff of a commit, range or comparison from both sides'
/// bytes, labeled as [`diff::diff`] labels it (`parent`: the commit's or
/// the range's oldest commit's first parent); `None` past [`MAX_EDIT`]
/// changed lines.
fn align(
	repo: &Repo,
	req: &DiffRequest,
	parent: Option<&str>,
	old: &[u8],
	new: &[u8],
) -> Option<DiffDoc> {
	let empty = || tr!("diff.empty").into_owned();
	let (old_label, newest) = match &req.scope {
		Scope::Commit(id) => (parent.map_or_else(empty, |parent| short(parent).to_owned()), id),
		Scope::Range { oldest, newest } => {
			(parent.map_or_else(empty, |_| format!("{}^", short(oldest))), newest)
		},
		Scope::Compare { base, tip } => (short(base).to_owned(), tip),
		Scope::Staged | Scope::Unstaged => return None,
	};
	let patch = unified(old, new)?;
	let parsed = diff::parse(&patch);
	let (rows, hunks) = diff::align(&parsed.hunks, repo.config.encoding);
	if rows.is_empty() {
		return None;
	}
	let mode_change = match tree_mode_change(repo, req, parent) {
		TreeModes::None => None,
		TreeModes::Changed(mc) => Some(mc),
		TreeModes::Submodule => return None,
	};
	let (adds, dels) = parsed.counts();
	let submodule = diff::parse_submodule_diff(&parsed.header, &rows);
	Some(DiffDoc {
		request: req.clone(),
		old_label,
		new_label: short(newest).to_owned(),
		rows,
		hunks,
		binary: false,
		adds,
		dels,
		patchable: false,
		assets: None,
		mode_change,
		submodule,
	})
}

/// Tree entry mode comparison for a committed diff (`Commit`, `Range`, or
/// `Compare`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum TreeModes {
	/// Same mode or only present on one side.
	None,
	/// Both sides exist with differing non-gitlink modes.
	Changed(ModeChange),
	/// At least one side is a submodule gitlink (`160000`).
	Submodule,
}

/// Checks tree entry mode differences between the two sides of a committed
/// diff (`Commit`, `Range`, or `Compare`).
fn tree_mode_change(repo: &Repo, req: &DiffRequest, parent: Option<&str>) -> TreeModes {
	let (base, tip) = match &req.scope {
		Scope::Commit(id) => (parent.unwrap_or(diff::EMPTY_TREE), id.as_str()),
		Scope::Range { newest, .. } => (parent.unwrap_or(diff::EMPTY_TREE), newest.as_str()),
		Scope::Compare { base, tip } => (base.as_str(), tip.as_str()),
		Scope::Staged | Scope::Unstaged => return TreeModes::None,
	};
	let mut args = vec![
		"--literal-pathspecs",
		"diff",
		"--raw",
		"-z",
		"-M",
		"--no-color",
		"--no-ext-diff",
		base,
		tip,
		"--",
		req.path.as_str(),
	];
	if let Some(old) = req.old_path.as_deref().filter(|old| *old != req.path) {
		args.push(old);
	}
	let Ok(raw) = repo.git_bytes(&args, None) else {
		return TreeModes::None;
	};
	parse_raw_modes(&raw, &req.path)
}

/// Parses `git diff --raw -z` output to extract any file mode change (or
/// submodule gitlink mode `160000`) for `path`.
fn parse_raw_modes(raw: &[u8], path: &str) -> TreeModes {
	let mut tokens = raw.split(|&b| b == 0);
	while let Some(meta) = tokens.next() {
		if meta.is_empty() {
			continue;
		}
		let Some(rest) = meta.strip_prefix(b":") else {
			continue;
		};
		let Ok(header) = std::str::from_utf8(rest) else {
			continue;
		};
		let mut fields = header.split_ascii_whitespace();
		let (Some(old_mode), Some(new_mode), Some(_), Some(_), Some(status)) =
			(fields.next(), fields.next(), fields.next(), fields.next(), fields.next())
		else {
			continue;
		};
		if status.starts_with('R') || status.starts_with('C') {
			let _old = tokens.next();
		}
		let entry_path = tokens.next();
		if entry_path != Some(path.as_bytes()) {
			continue;
		}
		if old_mode == "160000" || new_mode == "160000" {
			return TreeModes::Submodule;
		}
		if old_mode != "000000" && new_mode != "000000" && old_mode != new_mode {
			return TreeModes::Changed(ModeChange {
				old: old_mode.to_owned(),
				new: new_mode.to_owned(),
			});
		}
		return TreeModes::None;
	}
	TreeModes::None
}

/// The hunks of `old` → `new` as `git diff -U3` body text (headers with
/// git's default function context), or `None` past [`MAX_EDIT`] changed
/// lines.
fn unified(old: &[u8], new: &[u8]) -> Option<Vec<u8>> {
	let runs = stencil_diff::line_runs_bytes(old, new, MAX_EDIT)?;
	let old_tokens = stencil_diff::line_tokens_bytes(old);
	let new_tokens = stencil_diff::line_tokens_bytes(new);
	let hunks = stencil_diff::structured_patch_hunks_from_runs(
		Some(CONTEXT),
		&old_tokens,
		&new_tokens,
		&runs,
	);
	let mut out = Vec::new();
	for hunk in hunks {
		let range = |start: u32, lines: u32| match lines {
			0 => format!("{},0", start.saturating_sub(1)),
			1 => start.to_string(),
			_ => format!("{start},{lines}"),
		};
		out.extend_from_slice(
			format!(
				"@@ -{} +{} @@",
				range(hunk.old_start, hunk.old_lines),
				range(hunk.new_start, hunk.new_lines)
			)
			.as_bytes(),
		);
		if let Some(context) = funcname(&old_tokens, hunk.old_start as usize) {
			out.push(b' ');
			out.extend_from_slice(context);
		}
		out.push(b'\n');
		for line in hunk.lines {
			out.extend_from_slice(&line);
			out.push(b'\n');
		}
	}
	Some(out)
}

/// Git's default hunk function context: the nearest line above old line
/// `start` (1-based) that begins with a letter, `_` or `$`, trailing
/// whitespace dropped, at most 80 bytes.
fn funcname<'a>(old: &[&'a [u8]], start: usize) -> Option<&'a [u8]> {
	let above = start.saturating_sub(1).min(old.len());
	old[..above].iter().rev().find_map(|&line| {
		let first = *line.first()?;
		if !(first.is_ascii_alphabetic() || first == b'_' || first == b'$') {
			return None;
		}
		Some(line[..line.len().min(80)].trim_ascii_end())
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::diff::tests::TempRepo;

	/// Feeds `chunks` to `side`, then finishes it.
	fn feed(stream: &DiffStream, side: Side, chunks: &[&str]) {
		for chunk in chunks {
			stream.push(side, chunk.as_bytes());
		}
		stream.finish_side(side);
	}

	#[test]
	fn progress_exposes_only_the_stable_complete_prefix() {
		let stream = DiffStream::new();
		stream.push(Side::Old, b"same\nold");
		let p = stream.push(Side::New, b"same\nnew");
		assert_eq!((p.stable_common_lines, p.old_lines, p.new_lines), (1, 1, 1));
		stream.finish_side(Side::Old);
		let p = stream.finish_side(Side::New);
		assert_eq!((p.stable_common_lines, p.old_lines, p.new_lines), (1, 2, 2));
		assert!(p.done());
	}

	#[test]
	fn a_char_split_across_chunks_decodes_whole() {
		let stream = DiffStream::new();
		let bytes = "a🚀b\tc\r\n".as_bytes();
		for chunk in [&bytes[..3], &bytes[3..5], &bytes[5..]] {
			stream.push(Side::New, chunk);
		}
		stream.finish_side(Side::New);
		assert_eq!(stream.lines(Side::New, 0, Encoding::Utf8), vec!["a🚀b c"]);
	}

	#[test]
	fn binary_is_a_nul_in_the_probe_window() {
		let stream = DiffStream::new();
		let late = [vec![b'x'; BINARY_PROBE], vec![0]].concat();
		assert!(!stream.push(Side::Old, &late).binary);
		assert!(stream.push(Side::New, b"a\0b").binary);
	}

	#[test]
	fn too_large_drops_the_side() {
		let stream = DiffStream::new();
		let cancel = AtomicBool::new(false);
		read_chunks(&stream, Side::New, &b"one\ntwo\nthree\n"[..], 8, &cancel).unwrap();
		let p = stream.progress();
		assert!(p.too_large && p.new_done);
		assert_eq!(p.new_lines, 0);
	}

	#[test]
	fn updates_deliver_every_line_once() {
		let stream = DiffStream::new();
		let (mut sent, mut last) = ([0, 0], None);
		feed(&stream, Side::Old, &["a\nb\n"]);
		stream.push(Side::New, b"a\nx");
		let first = stream.update(&mut sent, &mut last, Encoding::Utf8).unwrap();
		assert_eq!((first.old_lines.len(), first.new_lines), (2, vec![String::from("a")]));
		assert!(
			stream
				.update(&mut sent, &mut last, Encoding::Utf8)
				.is_none()
		);
		stream.finish_side(Side::New);
		let second = stream.update(&mut sent, &mut last, Encoding::Utf8).unwrap();
		assert_eq!((second.new_offset, second.new_lines), (1, vec![String::from("x")]));
		assert!(second.progress.done());
	}

	#[test]
	fn worktree_file_streams_in_chunks() {
		use std::fmt::Write as _;

		let temp = TempRepo::new();
		let mut text = String::new();
		for i in 0..20_000 {
			let _ = writeln!(text, "line {i}");
		}
		temp.write("big.txt", &text);
		let stream = DiffStream::new();
		read_file(
			&stream,
			Side::New,
			&temp.dir.join("big.txt"),
			MAX_FILE_BYTES,
			&AtomicBool::new(false),
		)
		.unwrap();
		let lines = stream.lines(Side::New, 0, Encoding::Utf8);
		assert_eq!(lines.len(), 20_000);
		assert_eq!(lines[19_999], "line 19999");
	}

	/// A request for `path` in `scope`.
	fn request(path: &str, scope: Scope) -> DiffRequest {
		DiffRequest { path: path.to_owned(), old_path: None, scope, whitespace: Whitespace::Exact }
	}

	/// Streams `req`, collecting the updates.
	fn run(temp: &TempRepo, req: &DiffRequest) -> (DiffDoc, Vec<Update>) {
		let mut updates = Vec::new();
		let doc = diff(&temp.repo(), req, &|| false, &mut |u| updates.push(u))
			.unwrap()
			.unwrap();
		(doc, updates)
	}

	/// Replays updates into the sides' full line lists.
	fn replay(updates: &[Update]) -> [Vec<String>; 2] {
		let mut sides = [Vec::new(), Vec::new()];
		for u in updates {
			assert_eq!(u.old_offset, sides[0].len());
			assert_eq!(u.new_offset, sides[1].len());
			sides[0].extend(u.old_lines.iter().cloned());
			sides[1].extend(u.new_lines.iter().cloned());
		}
		sides
	}

	#[test]
	fn a_large_worktree_file_streams_several_updates_before_done() {
		let temp = TempRepo::new();
		let line = |i: usize| format!("fn item_{i}() -> usize {{ {i} }} // {}\n", "x".repeat(40));
		let old: String = (0..20_000).map(line).collect();
		temp.write("big.rs", &old);
		temp.commit("base");
		let new: String = (0..20_000)
			.map(|i| {
				if i == 10_000 {
					String::from("changed\n")
				} else {
					line(i)
				}
			})
			.collect();
		temp.write("big.rs", &new);
		// A slow reader: the new side arrives in small writes, with an update
		// taken after each.
		let stream = DiffStream::new();
		let cancel = AtomicBool::new(false);
		let (mut sent, mut last) = ([0, 0], None);
		let mut updates = Vec::new();
		feed(&stream, Side::Old, &[old.as_str()]);
		for part in new.as_bytes().chunks(64 * 1024) {
			read_chunks(&stream, Side::New, part, MAX_FILE_BYTES, &cancel).unwrap();
			updates.extend(stream.update(&mut sent, &mut last, Encoding::Utf8));
		}
		stream.finish_side(Side::New);
		updates.extend(stream.update(&mut sent, &mut last, Encoding::Utf8));
		let before_done = updates.iter().filter(|u| !u.progress.done()).count();
		assert!(before_done >= 3, "only {before_done} updates before done");
		assert!(updates.last().unwrap().progress.done());
		assert_eq!(updates.last().unwrap().progress.stable_common_lines, 10_000);
		let [o, n] = replay(&updates);
		assert_eq!((o.len(), n.len()), (20_000, 20_000));
		assert_eq!(n[10_000], "changed");

		// The whole job: every line exactly once, a done update, then the doc.
		let (doc, updates) = run(&temp, &request("big.rs", Scope::Unstaged));
		assert!(updates.last().unwrap().progress.done());
		let [o, n] = replay(&updates);
		assert_eq!((o.len(), n.len()), (20_000, 20_000));
		assert_eq!((doc.adds, doc.dels), (1, 1));
	}

	#[test]
	fn in_process_commit_diff_matches_git() {
		let temp = TempRepo::new();
		temp.write(
			"a.rs",
			"fn one() {\n\tlet a = 1;\n\tlet b = 2;\n}\n\nfn two() {\n\tlet c = 3;\n\tlet d = \
			 4;\n\tlet e = 5;\n\tlet f = 6;\n}\n",
		);
		temp.commit("base");
		temp.write(
			"a.rs",
			"fn one() {\n\tlet a = 1;\n\tlet b = 20;\n}\n\nfn two() {\n\tlet c = 3;\n\tlet d = \
			 4;\n\tlet e = 5;\n\tlet f = 60;\n\tlet g = 7;\n}\n",
		);
		let id = temp.commit("change");
		let req = request("a.rs", Scope::Commit(id));
		let (streamed, updates) = run(&temp, &req);
		let git = diff::diff(&temp.repo(), &req).unwrap();
		assert_eq!(streamed.rows, git.rows);
		assert_eq!(streamed.hunks, git.hunks);
		assert_eq!((streamed.old_label, streamed.new_label), (git.old_label, git.new_label));
		assert_eq!((streamed.adds, streamed.dels), (git.adds, git.dels));
		let [o, n] = replay(&updates);
		assert_eq!((o.len(), n.len()), (11, 12));

		// A root commit's file: all added, against the empty tree.
		let temp = TempRepo::new();
		temp.write("n.txt", "x\ny");
		let id = temp.commit("root");
		let req = request("n.txt", Scope::Commit(id));
		let (streamed, _) = run(&temp, &req);
		let git = diff::diff(&temp.repo(), &req).unwrap();
		assert_eq!((streamed.rows, streamed.hunks), (git.rows, git.hunks));
		assert_eq!(streamed.old_label, git.old_label);
	}

	#[test]
	fn binary_and_missing_sides() {
		let temp = TempRepo::new();
		let size = STREAM_BYTES as usize + 1;
		temp.write("b.bin", [b"\0".as_slice(), &vec![b'x'; size]].concat());
		let (doc, updates) = run(&temp, &request("b.bin", Scope::Unstaged));
		assert!(updates.last().unwrap().progress.binary);
		assert!(doc.binary);
		temp.write("t.txt", "one\n".repeat(size / 4 + 1));
		let (_, updates) = run(&temp, &request("t.txt", Scope::Unstaged));
		let [o, n] = replay(&updates);
		assert_eq!((o.len(), n.len()), (0, size / 4 + 1));
	}

	#[test]
	fn small_working_tree_changes_report_both_sides_once() {
		let temp = TempRepo::new();
		let line = |byte: u8| [vec![byte; 63], vec![b'\n']].concat();
		// `bytes` long: a first line of `first`, the rest `x` lines.
		let file =
			|first: u8, bytes: u64| [line(first), line(b'x').repeat(bytes as usize / 64 - 1)].concat();
		temp.write("at.txt", file(b'a', STREAM_BYTES));
		temp.write("over.txt", file(b'a', STREAM_BYTES + 64));
		temp.write("huge.txt", file(b'a', 128));
		temp.commit("base");
		temp.write("at.txt", file(b'b', STREAM_BYTES));
		temp.write("over.txt", file(b'b', STREAM_BYTES + 64));
		temp.write("huge.txt", file(b'b', MAX_FILE_BYTES + 64));

		let lines = STREAM_BYTES as usize / 64;
		let (at, updates) = run(&temp, &request("at.txt", Scope::Unstaged));
		assert!(updates.len() == 1 && updates[0].progress.done());
		let [old, new] = replay(&updates);
		assert_eq!((old.len(), new.len()), (lines, lines));
		assert!(old[0].starts_with('a') && new[0].starts_with('b'));
		assert_eq!((at.adds, at.dels), (1, 1));
		temp.git(&["add", "at.txt"]);
		let (_, updates) = run(&temp, &request("at.txt", Scope::Staged));
		let [old, new] = replay(&updates);
		assert_eq!((old.len(), new.len()), (lines, lines));
		assert!(old[0].starts_with('a') && new[0].starts_with('b'));
		// A new file has nothing around its one hunk.
		temp.write("new.txt", "x\n");
		assert!(
			run(&temp, &request("new.txt", Scope::Unstaged))
				.1
				.is_empty()
		);
		let (over, updates) = run(&temp, &request("over.txt", Scope::Unstaged));
		assert!(updates.last().unwrap().progress.done());
		assert_eq!((over.adds, over.dels), (1, 1));
		// Past the limit: placeholders, neither diffed nor streamed.
		let (huge, updates) = run(&temp, &request("huge.txt", Scope::Unstaged));
		assert!(updates.is_empty() && huge.rows.is_empty());
		let assets = huge.assets.unwrap();
		assert_eq!(assets.old, asset::Side::Text { size: 128, lfs: None });
		assert_eq!(assets.new, asset::Side::TooLarge { size: MAX_FILE_BYTES + 64, lfs: None });
	}

	#[cfg(unix)]
	#[test]
	fn a_streamed_file_behind_a_symlink_is_deleted() {
		let temp = TempRepo::new();
		let target = TempRepo::new();
		let text = "line\n".repeat(STREAM_BYTES as usize / 4);
		temp.write("dir/a.txt", &text);
		temp.commit("base");
		std::fs::remove_dir_all(temp.dir.join("dir")).unwrap();
		target.write("a.txt", format!("{text}outside\n"));
		std::os::unix::fs::symlink(&target.dir, temp.dir.join("dir")).unwrap();

		let (doc, updates) = run(&temp, &request("dir/a.txt", Scope::Unstaged));
		assert!(!updates.is_empty(), "streams");
		assert!(updates.iter().all(|update| update.new_lines.is_empty()));
		assert_eq!((doc.adds, doc.dels), (0, STREAM_BYTES as u32 / 4));
	}

	#[test]
	fn streamed_sides_hand_over_without_changing_the_doc() {
		use std::fmt::Write as _;

		let temp = TempRepo::new();
		let binary = |byte: u8| [byte, 0, 1].repeat(STREAM_BYTES as usize / 2);
		let text = |edit: usize| {
			(0..30_000).fold(String::new(), |mut text, i| {
				let _ = writeln!(text, "line {i}{}", if i == edit { " edited" } else { "" });
				text
			})
		};
		let svg = |w: u32| {
			format!("<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='4'><rect/></svg>\n")
		};
		temp.write("mid.txt", text(usize::MAX));
		temp.write("mid.bin", binary(1));
		temp.write("gone.bin", binary(2));
		temp.write("logo.svg", svg(4));
		temp.commit("base");
		temp.write("logo.svg", svg(8));
		std::fs::remove_file(temp.dir.join("gone.bin")).unwrap();
		let id = temp.commit("edit");
		temp.write("mid.txt", text(15_000));
		temp.write("mid.bin", binary(3));
		temp.git(&["add", "mid.bin"]);

		let mut docs = Vec::new();
		for req in [
			request("mid.txt", Scope::Unstaged),
			request("mid.bin", Scope::Staged),
			request("gone.bin", Scope::Commit(id.clone())),
			request("logo.svg", Scope::Commit(id)),
		] {
			let (doc, updates) = run(&temp, &req);
			assert!(!updates.is_empty(), "{req:?} streams");
			assert_eq!(doc, diff::diff(&temp.repo(), &req).unwrap(), "{req:?}");
			docs.push(doc);
		}
		assert_eq!((docs[0].adds, docs[0].dels), (1, 1));
		let media = |side: &asset::Side| match side {
			asset::Side::Media { bytes, .. } => bytes.to_vec(),
			other => panic!("not media: {other:?}"),
		};
		let staged = docs[1].assets.as_deref().unwrap();
		assert_eq!((media(&staged.old), media(&staged.new)), (binary(1), binary(3)));
		let deleted = docs[2].assets.as_deref().unwrap();
		assert_eq!((media(&deleted.old), &deleted.new), (binary(2), &asset::Side::Empty));
		let drawing = docs[3].assets.as_deref().unwrap();
		assert_eq!(media(&drawing.new), svg(8).into_bytes());
	}

	#[test]
	fn unstaged_paths_diff_as_git_shows_them() {
		let temp = TempRepo::new();
		temp.write("conflict.txt", "a\n");
		temp.commit("base");
		temp.git(&["checkout", "-q", "-b", "side"]);
		temp.write("conflict.txt", "b\n");
		temp.commit("side");
		temp.git(&["checkout", "-q", "main"]);
		temp.write("conflict.txt", "c\n");
		temp.commit("main");
		let merge = std::process::Command::new("git")
			.arg("-C")
			.arg(&temp.dir)
			.args(["merge", "-q", "side"])
			.output()
			.unwrap();
		assert!(!merge.status.success(), "the merge conflicts");
		temp.write("new.txt", "n\n");
		temp.write("added.txt", "i\n");
		temp.git(&["add", "-N", "added.txt"]);
		let repo = temp.repo();
		for path in ["conflict.txt", "new.txt", "added.txt"] {
			let (doc, _) = run(&temp, &request(path, Scope::Unstaged));
			// An unmerged path's combined diff has no rows: it shows against
			// HEAD, its conflict markers among the changes, and offers no
			// line staging. As a new file it would show them all added.
			let conflicted = path == "conflict.txt";
			let patch = if conflicted {
				diff::git_diff(&repo, &["-M", "HEAD"], &[path]).unwrap()
			} else {
				diff::unstaged_patch(&repo, path, &["-M"], &[path]).unwrap()
			};
			let sections = diff::sections(&patch);
			let (rows, hunks) =
				diff::align(&diff::parse(diff::pick(&sections, path)).hunks, Encoding::Utf8);
			assert!(!rows.is_empty(), "{path}");
			assert_eq!((doc.rows, doc.hunks), (rows, hunks), "{path}");
			assert_eq!(doc.old_label, if conflicted { "HEAD" } else { "index" }, "{path}");
			assert_eq!(doc.patchable, !conflicted, "{path}");
		}
	}

	#[test]
	fn odd_paths_size_and_read_their_own_sides() {
		let temp = TempRepo::new();
		temp.write("base", "x\n");
		temp.commit("base");
		// A missing side's batch line ends in `12 missing`; a line break
		// cannot go into a batch at all.
		for path in ["a 12.bin", "line\nbreak.bin"] {
			temp.write(path, b"\0bin");
			temp.git(&["add", "--", path]);
			let (doc, _) = run(&temp, &request(path, Scope::Staged));
			let assets = doc.assets.unwrap();
			assert_eq!(assets.old, asset::Side::Empty, "{path:?}");
			assert!(
				matches!(&assets.new, asset::Side::Media { size: 4, bytes, .. } if **bytes == *b"\0bin"),
				"{path:?}: {:?}",
				assets.new
			);
		}
	}

	#[test]
	fn cancelling_stops_without_a_doc() {
		let temp = TempRepo::new();
		temp.write("c.txt", "c\n".repeat(1000));
		let out =
			diff(&temp.repo(), &request("c.txt", Scope::Unstaged), &|| true, &mut |_| {}).unwrap();
		assert!(out.is_none());
	}

	#[test]
	fn parse_raw_modes_detects_mode_changes_renames_and_submodules() {
		assert_eq!(
			parse_raw_modes(b":100644 100755 abcdef0 1234567 M\0script.sh\0", "script.sh"),
			TreeModes::Changed(ModeChange {
				old: String::from("100644"),
				new: String::from("100755"),
			})
		);
		assert_eq!(
			parse_raw_modes(b":100644 100755 abcdef0 1234567 R095\0old.sh\0new.sh\0", "new.sh"),
			TreeModes::Changed(ModeChange {
				old: String::from("100644"),
				new: String::from("100755"),
			})
		);
		assert_eq!(
			parse_raw_modes(b":000000 100755 0000000 1234567 A\0new.sh\0", "new.sh"),
			TreeModes::None
		);
		assert_eq!(
			parse_raw_modes(b":160000 160000 abcdef0 1234567 M\0vendor/sub\0", "vendor/sub"),
			TreeModes::Submodule
		);
	}
}
