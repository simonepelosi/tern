//! Common lens adapters: [`collect`] for live whole-output parsers,
//! [`collect_done`] for finish-only parsers that skip live ticks completely,
//! and [`stream`] for incremental line-by-line streaming parsers.

use std::path::PathBuf;

use stencil_term::{Lens, OutputLine};

use crate::{build::Node, command::Command};

/// What a view function knows about the command besides its output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ctx {
	/// The shell's working directory, when known.
	pub cwd:     Option<PathBuf>,
	/// The command's arguments.
	pub args:    Vec<String>,
	/// The program (basename).
	pub program: String,
	/// Indices of glob patterns in `args` before shell expansion.
	pub globs:   Vec<usize>,
}

impl Ctx {
	/// The context of `cmd`.
	#[must_use]
	pub fn of(cmd: &Command<'_>) -> Self {
		Self {
			cwd:     cmd.cwd.map(PathBuf::from),
			args:    cmd.args.clone(),
			program: cmd.program.clone(),
			globs:   cmd.globs.clone(),
		}
	}
}

/// A view built from every line so far and the exit status once known.
type View = fn(&[OutputLine], Option<i32>, &Ctx) -> Option<Node>;

/// Lens that collects every line and builds its view with `f(lines, status)`.
///
/// Tracks an input revision so repeated `view` calls with no new lines,
/// unchanged tail, and unchanged exit status reuse the cached view without
/// re-running `f`. When `live` is `false`, live ticks are skipped in O(1)
/// until `finish`.
struct Collect {
	/// Lens id.
	id:     &'static str,
	/// View builder.
	f:      View,
	/// The command's context.
	ctx:    Ctx,
	/// Whether the lens produces views while running (`status.is_none()`).
	live:   bool,
	/// Every line delivered.
	lines:  Vec<OutputLine>,
	/// The output after them while running ([`Lens::tail`]).
	tail:   Vec<OutputLine>,
	/// Exit status once finished.
	status: Option<i32>,
	/// Monotonic revision bumped on every line, changed tail, or finish.
	rev:    u64,
	/// Revision `cached` was built from (`None` before the first view).
	viewed: Option<u64>,
	/// Cached view from the last evaluation at `viewed`.
	cached: Option<Node>,
}

impl Lens for Collect {
	fn id(&self) -> &'static str {
		self.id
	}

	fn live(&self) -> bool {
		self.live
	}

	fn dirty(&self) -> bool {
		(self.live || self.status.is_some()) && self.viewed != Some(self.rev)
	}

	fn line(&mut self, line: &OutputLine) {
		self.lines.push(line.clone());
		self.rev += 1;
	}

	fn tail(&mut self, lines: Vec<OutputLine>) {
		if self.live && self.tail != lines {
			self.tail = lines;
			self.rev += 1;
		}
	}

	fn finish(&mut self, status: i32) {
		self.status = Some(status);
		self.tail.clear();
		self.rev += 1;
	}

	fn view(&mut self) -> Option<Node> {
		if !self.live && self.status.is_none() {
			return None;
		}
		if self.viewed == Some(self.rev) {
			return self.cached.clone();
		}
		let _span =
			tracing::trace_span!("lens_parse", lens = self.id, lines = self.lines.len()).entered();
		let delivered = self.lines.len();
		self.lines.append(&mut self.tail);
		let view = (self.f)(&self.lines, self.status, &self.ctx);
		self.tail.extend(self.lines.drain(delivered..));
		self.viewed = Some(self.rev);
		if view.is_none() && self.status.is_some() {
			let reason = if self.lines.is_empty() {
				"no output"
			} else {
				"output not recognized"
			};
			tracing::debug!(lens = self.id, program = self.ctx.program, reason, "lens fell back");
		}
		self.cached.clone_from(&view);
		view
	}
}

/// Lens that collects every line and builds its view with `f(lines, status,
/// ctx)`.
///
/// While running `status` is `None` and `f` may return a live view, its
/// `lines` ending with the output's live tail, such as a prompt waiting for
/// input.
#[must_use]
pub fn collect(
	id: &'static str,
	f: fn(&[OutputLine], Option<i32>, &Ctx) -> Option<Node>,
	ctx: Ctx,
) -> Box<dyn Lens> {
	Box::new(Collect {
		id,
		f,
		ctx,
		live: true,
		lines: Vec::new(),
		tail: Vec::new(),
		status: None,
		rev: 0,
		viewed: None,
		cached: None,
	})
}

/// Lens that collects every line and builds its view with `f(lines, status,
/// ctx)` only once the command finishes (`status.is_some()`).
///
/// Reports [`Lens::live`] as `false` and returns `None` in O(1) while running
/// so neither the screen nor `f` does per-tick work before `finish`.
#[must_use]
pub fn collect_done(
	id: &'static str,
	f: fn(&[OutputLine], Option<i32>, &Ctx) -> Option<Node>,
	ctx: Ctx,
) -> Box<dyn Lens> {
	Box::new(Collect {
		id,
		f,
		ctx,
		live: false,
		lines: Vec::new(),
		tail: Vec::new(),
		status: None,
		rev: 0,
		viewed: None,
		cached: None,
	})
}

/// Incremental state for a streaming command lens driven by [`stream`].
///
/// Committed lines update the state once in [`Self::push`] (O(1) amortized)
/// instead of re-parsing every prior line on each live tick. [`Self::view`]
/// renders the committed state plus any uncommitted live `tail` lines.
pub trait Incremental: Send + 'static {
	/// Incorporates one finished logical output line into committed state.
	fn push(&mut self, line: &OutputLine);

	/// Renders the current view from committed state, any uncommitted live
	/// `tail` lines (empty once finished), and the exit `status` once known.
	fn view(&mut self, tail: &[OutputLine], status: Option<i32>) -> Option<Node>;

	/// Whether the block stays (done, raw kept) when [`Self::view`] returns
	/// `None` at finish, instead of unwinding into the grid.
	fn keeps(&self) -> bool {
		false
	}
}

/// Lens that feeds committed lines into an [`Incremental`] state once each
/// and tracks input revisions so unchanged ticks skip rebuilding the view.
struct Stream<S> {
	/// Lens id.
	id:     &'static str,
	/// Incremental parser state.
	state:  S,
	/// Number of committed lines delivered.
	lines:  usize,
	/// Uncommitted live tail lines while running.
	tail:   Vec<OutputLine>,
	/// Exit status once finished.
	status: Option<i32>,
	/// Monotonic revision bumped on every line, changed tail, or finish.
	rev:    u64,
	/// Revision `cached` was built from (`None` before the first view).
	viewed: Option<u64>,
	/// Cached view from the last evaluation at `viewed`.
	cached: Option<Node>,
}

impl<S: Incremental> Lens for Stream<S> {
	fn id(&self) -> &'static str {
		self.id
	}

	fn keeps(&self) -> bool {
		self.state.keeps()
	}

	fn live(&self) -> bool {
		true
	}

	fn dirty(&self) -> bool {
		self.viewed != Some(self.rev)
	}

	fn line(&mut self, line: &OutputLine) {
		self.lines += 1;
		self.state.push(line);
		self.rev += 1;
	}

	fn tail(&mut self, lines: Vec<OutputLine>) {
		if self.tail != lines {
			self.tail = lines;
			self.rev += 1;
		}
	}

	fn finish(&mut self, status: i32) {
		self.status = Some(status);
		self.tail.clear();
		self.rev += 1;
	}

	fn view(&mut self) -> Option<Node> {
		if self.viewed == Some(self.rev) {
			return self.cached.clone();
		}
		let _span = tracing::trace_span!("lens_parse", lens = self.id, lines = self.lines).entered();
		let view = self.state.view(&self.tail, self.status);
		self.viewed = Some(self.rev);
		if view.is_none() && self.status.is_some() {
			let reason = if self.lines == 0 {
				"no output"
			} else {
				"output not recognized"
			};
			tracing::debug!(lens = self.id, lines = self.lines, reason, "lens fell back");
		}
		self.cached.clone_from(&view);
		view
	}
}

/// Lens that updates incremental state `state` one line at a time and renders
/// live views from that state plus the uncommitted tail.
#[must_use]
pub fn stream<S: Incremental>(id: &'static str, state: S) -> Box<dyn Lens> {
	Box::new(Stream {
		id,
		state,
		lines: 0,
		tail: Vec::new(),
		status: None,
		rev: 0,
		viewed: None,
		cached: None,
	})
}

#[cfg(test)]
mod tests {
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};

	use super::*;
	use crate::build;

	fn line(text: &str) -> OutputLine {
		OutputLine { text: text.to_owned(), ..OutputLine::default() }
	}

	#[test]
	fn collect_done_skips_live_ticks_and_renders_on_finish() {
		static CALLS: AtomicUsize = AtomicUsize::new(0);
		fn parse(lines: &[OutputLine], status: Option<i32>, _: &Ctx) -> Option<Node> {
			CALLS.fetch_add(1, Ordering::Relaxed);
			status?;
			let joined = lines
				.iter()
				.map(|l| l.text.as_str())
				.collect::<Vec<_>>()
				.join("\n");
			Some(build::text(vec![build::span(joined, "")]))
		}

		CALLS.store(0, Ordering::Relaxed);
		let mut done = collect_done("test.done", parse, Ctx::default());
		let mut live = collect("test.done", parse, Ctx::default());
		assert!(!done.live());
		assert!(!done.dirty());

		for text in ["alpha", "beta", "gamma"] {
			let l = line(text);
			done.line(&l);
			live.line(&l);
			done.tail(vec![line("pending")]);
			live.tail(vec![line("pending")]);
			assert!(!done.dirty(), "non-live lens stays clean while running");
			assert!(done.view().is_none(), "non-live lens returns None while running");
		}
		assert_eq!(CALLS.load(Ordering::Relaxed), 0, "parser never invoked before finish");

		done.finish(0);
		live.finish(0);
		assert!(done.dirty());
		let done_view = done.view();
		assert_eq!(CALLS.load(Ordering::Relaxed), 1, "parser invoked once on finish");
		assert!(!done.dirty());
		// Calling view() again at the same revision reuses the cached view.
		assert_eq!(done.view(), done_view);
		assert_eq!(CALLS.load(Ordering::Relaxed), 1);

		let live_view = live.view();
		assert_eq!(done_view, live_view);
	}

	#[test]
	fn collect_reuses_view_when_revision_is_unchanged() {
		static CALLS: AtomicUsize = AtomicUsize::new(0);
		#[expect(clippy::unnecessary_wraps, reason = "matches Collect parser signature")]
		fn parse(lines: &[OutputLine], _: Option<i32>, _: &Ctx) -> Option<Node> {
			CALLS.fetch_add(1, Ordering::Relaxed);
			Some(build::text(vec![build::span(lines.len().to_string(), "")]))
		}

		CALLS.store(0, Ordering::Relaxed);
		let mut lens = collect("test.live", parse, Ctx::default());
		assert!(lens.live());
		assert!(lens.dirty());
		lens.line(&line("a"));
		let first = lens.view();
		assert_eq!(CALLS.load(Ordering::Relaxed), 1);
		assert!(!lens.dirty());

		// Same tail does not mark dirty or re-invoke parse.
		lens.tail(Vec::new());
		assert!(!lens.dirty());
		assert_eq!(lens.view(), first);
		assert_eq!(CALLS.load(Ordering::Relaxed), 1);

		// A new tail bumps revision; repeating the same tail does not.
		lens.tail(vec![line("prompt> ")]);
		assert!(lens.dirty());
		let with_tail = lens.view();
		assert_eq!(CALLS.load(Ordering::Relaxed), 2);
		assert_ne!(with_tail, first);

		lens.tail(vec![line("prompt> ")]);
		assert!(!lens.dirty());
		assert_eq!(lens.view(), with_tail);
		assert_eq!(CALLS.load(Ordering::Relaxed), 2);
	}

	#[test]
	fn stream_pushes_each_committed_line_once_across_live_ticks() {
		struct Counter {
			pushed: Arc<AtomicUsize>,
			items:  Vec<String>,
		}
		impl Incremental for Counter {
			fn push(&mut self, line: &OutputLine) {
				self.pushed.fetch_add(1, Ordering::Relaxed);
				self.items.push(line.text.clone());
			}

			fn view(&mut self, tail: &[OutputLine], _: Option<i32>) -> Option<Node> {
				let all: Vec<String> = self
					.items
					.iter()
					.cloned()
					.chain(tail.iter().map(|l| l.text.clone()))
					.collect();
				Some(build::text(vec![build::span(all.join(","), "")]))
			}
		}

		let pushed = Arc::new(AtomicUsize::new(0));
		let mut lens =
			stream("test.stream", Counter { pushed: Arc::clone(&pushed), items: Vec::new() });
		for i in 0..50 {
			lens.line(&line(&format!("row-{i}")));
			lens.tail(vec![line("live-tail")]);
			let _ = lens.view();
		}
		assert_eq!(pushed.load(Ordering::Relaxed), 50, "each line parsed exactly once");
		lens.finish(0);
		let final_view = lens.view().expect("final view");
		let text = final_view["p"]["spans"][0]["t"].as_str().expect("text");
		assert!(!text.contains("live-tail"));
		assert!(text.starts_with("row-0,row-1,"));
		assert!(text.ends_with(",row-49"));
	}
}
