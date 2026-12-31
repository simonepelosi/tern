//! Command lens behavior on the screen: diverting, native views, abort and
//! unwrap replay, lifetime, snapshots and text.

use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::{
	CaptureFormat, Config, Event, Inbox, Invocation, Kind, Lens, Lenses, OutputLine, Screen,
	Surface, SurfaceClock, SurfaceEnv, SurfaceId, SurfaceMode, Terminal, output_lines,
};

/// Reads `ls` (a text node per output line) and `cat` (never a view);
/// remembers what it was asked and what its lenses saw.
#[derive(Default)]
struct TestLenses {
	/// (line, typed) of every `open`.
	asked:  Mutex<Vec<(String, String)>>,
	/// Every line a lens got.
	seen:   Arc<Mutex<Vec<OutputLine>>>,
	/// `view` calls.
	views:  Arc<AtomicUsize>,
	/// Every block a lens was opened on.
	opened: Arc<Mutex<Vec<SurfaceId>>>,
}

impl Lenses for TestLenses {
	fn open(&self, run: &Invocation<'_>) -> Option<Box<dyn Lens>> {
		self
			.asked
			.lock()
			.push((run.line.to_owned(), run.typed.to_owned()));
		let (reads, keeps) = match run.line.split_whitespace().next()? {
			"ls" => (true, false),
			"cat" => (false, false),
			"keep" => (false, true),
			_ => return None,
		};
		Some(Box::new(Collect {
			reads,
			keeps,
			lines: Vec::new(),
			tail: Vec::new(),
			seen: Arc::clone(&self.seen),
			views: Arc::clone(&self.views),
			opened: Arc::clone(&self.opened),
		}))
	}
}

/// A lens listing its lines and then its tail as text nodes (an empty list
/// too, as an `ls` lens lists an empty directory), or never showing
/// anything.
struct Collect {
	/// Whether it has a view.
	reads:  bool,
	/// Whether its block stays without a view.
	keeps:  bool,
	/// Lines so far.
	lines:  Vec<String>,
	/// The output after them while running.
	tail:   Vec<String>,
	/// Shared with [`TestLenses::seen`].
	seen:   Arc<Mutex<Vec<OutputLine>>>,
	/// Shared with [`TestLenses::views`].
	views:  Arc<AtomicUsize>,
	/// Shared with [`TestLenses::opened`].
	opened: Arc<Mutex<Vec<SurfaceId>>>,
}

impl Lens for Collect {
	fn id(&self) -> &'static str {
		"test.list"
	}

	fn keeps(&self) -> bool {
		self.keeps
	}

	fn opened(&mut self, block: SurfaceId) {
		self.opened.lock().push(block);
	}

	fn line(&mut self, line: &OutputLine) {
		self.lines.push(line.text.clone());
		self.seen.lock().push(line.clone());
	}

	fn tail(&mut self, lines: Vec<OutputLine>) {
		self.tail = lines.into_iter().map(|l| l.text).collect();
	}

	fn finish(&mut self, _status: i32) {
		self.tail.clear();
	}

	fn view(&mut self) -> Option<Value> {
		self.views.fetch_add(1, Ordering::Relaxed);
		let texts: Vec<Value> = self
			.lines
			.iter()
			.chain(&self.tail)
			.map(|t| json!({"k": "text", "p": {"text": t}}))
			.collect();
		self.reads.then(|| json!({"k": "col", "c": texts}))
	}
}

/// A `cols`×`rows` screen with the test lenses on (and surfaces too).
fn lensed(cols: u16, rows: u16, scrollback: usize) -> (Screen, Arc<TestLenses>) {
	let lenses = Arc::new(TestLenses::default());
	let config = Config {
		scrollback_lines: scrollback,
		surfaces: true,
		lenses: Some(Arc::clone(&lenses) as Arc<dyn Lenses>),
		..Config::default()
	};
	let mut s = Screen::with_config(cols, rows, config);
	s.set_surface_env(SurfaceEnv { enabled: true, lenses: true, ..SurfaceEnv::default() });
	(s, lenses)
}

/// The same screen without lenses.
fn plain(cols: u16, rows: u16, scrollback: usize) -> Screen {
	let config = Config { scrollback_lines: scrollback, surfaces: true, ..Config::default() };
	Screen::with_config(cols, rows, config)
}

/// `OSC 133;C` for `line`, `%q`-quoted.
fn run(line: &str) -> String {
	format!("\x1b]133;C;cmdline={}\x07", line.replace(' ', "\\ "))
}

/// The screen's lens block, if any.
fn block(s: &Screen) -> Option<&Surface> {
	s.surfaces().iter().find(|x| x.mode() == SurfaceMode::Block)
}

/// A prop of the block's `b` node.
fn prop(s: &Screen, key: &str) -> Value {
	block(s)
		.and_then(|b| b.doc().get("b"))
		.and_then(|b| b.prop(key))
		.cloned()
		.unwrap_or(Value::Null)
}

/// The texts of the block's native view.
fn native(s: &Screen) -> Vec<String> {
	let mut out = Vec::new();
	if let Some(doc) = block(s).map(Surface::doc)
		&& let Some(native) = doc.get("native")
	{
		doc.walk(native, &mut |node| {
			if node.kind() == Kind::Text {
				out.push(node.text().to_owned());
			}
		});
	}
	out
}

/// Each text node of the block's native view: its id and the stamps it last
/// changed at.
fn stamps(s: &Screen) -> Vec<(String, u64, u64)> {
	let mut out = Vec::new();
	if let Some(doc) = block(s).map(Surface::doc)
		&& let Some(native) = doc.get("native")
	{
		doc.check();
		doc.walk(native, &mut |node| {
			if node.kind() == Kind::Text {
				out.push((node.id().to_owned(), node.version(), node.subtree()));
			}
		});
	}
	out
}

/// Panics unless the two screens show the same grid, cursor and text.
fn assert_same(lensed: &Screen, plain: &Screen) {
	assert!(block(lensed).is_none(), "the block is gone");
	assert_eq!(lensed.grid, plain.grid);
	assert_eq!(lensed.scroll.main_stash, plain.scroll.main_stash);
	assert_eq!(
		(lensed.cursor.row, lensed.cursor.col, lensed.cursor.wrap_pending),
		(plain.cursor.row, plain.cursor.col, plain.cursor.wrap_pending)
	);
	assert_eq!(
		lensed.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false },),
		plain.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false },)
	);
}

#[test]
fn output_is_diverted_into_a_block_with_a_native_view() {
	let (mut s, lenses) = lensed(20, 6, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls -la").as_bytes());
	s.feed(b"a.txt\r\n\x1b[1mb.txt\x1b[m\r\n");
	assert_eq!(prop(&s, "state"), "running");
	assert_eq!(prop(&s, "cmd"), "ls -la");
	assert_eq!(block(&s).and_then(Surface::role), Some("lens.test.list"));
	assert_eq!(block(&s).and_then(Surface::block_raw), Some("a.txt\r\n\x1b[1mb.txt\x1b[m\r\n"));
	assert!(
		(0..s.rows()).all(|row| !s.runs(row).iter().any(|r| r.text.contains("a.txt"))),
		"the grid never sees the output"
	);
	// Queries are still answered by the screen, and the capture goes on.
	s.feed(b"\x1b[c");
	assert!(!s.take_replies().is_empty());
	assert!(s.shell.lens.is_some());
	// Blocks are no program's: nothing listens, nothing owns the pane.
	assert!(!s.surfaces().listening());
	assert!(s.owning_anchor().is_none());
	s.feed(b"\x1b]133;D;3\x07");
	assert_eq!(prop(&s, "state"), "done");
	assert_eq!(prop(&s, "exit"), 3);
	assert_eq!(native(&s), ["a.txt", "b.txt"]);
	let seen = lenses.seen.lock();
	assert_eq!(seen[1].styles.len(), 1, "bold is a style: {:?}", seen[1].styles);
	assert_eq!(seen[1].styles[0].0, 0..5);
	assert!(!s.surfaces().listening());
	assert_eq!(s.anchors().len(), 1);
}

#[test]
fn selection_includes_the_lens_from_either_edge_of_its_anchor() {
	let (mut s, _) = lensed(20, 6, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"a.txt\r\n\x1b[1mb.txt\x1b[m\r\n\x1b]133;D;0\x07");
	let row = u16::try_from(s.anchors()[0].0).unwrap();
	s.select((row, 0), (0, 2));
	assert_eq!(s.selection_text().as_deref(), Some("ls\na.txt\nb.txt"));
	s.select((row, 19), (row + 1, 0));
	assert_eq!(s.selection_text().as_deref(), Some("a.txt\nb.txt"));
}

#[test]
fn lines_join_wraps_resolve_overwrites_and_keep_links() {
	let (mut s, lenses) = lensed(10, 4, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"abcdefghijklmno\r\n50%\r100%\r\n\x1b[31mred\x1b[m \x1b]8;;http://x\x07link\x1b]8;;\x07   \r\n");
	s.feed(b"\x1b]133;D;0\x07");
	let seen = lenses.seen.lock();
	let texts: Vec<&str> = seen.iter().map(|l| l.text.as_str()).collect();
	assert_eq!(texts, ["abcdefghijklmno", "100%", "red link"]);
	assert_eq!(seen[2].styles.len(), 1);
	assert_eq!(seen[2].styles[0].0, 0..3);
	assert_eq!(seen[2].links, [(4..8, "http://x".to_owned())]);
}

#[test]
fn views_are_throttled_while_running() {
	let (mut s, lenses) = lensed(20, 4, 100);
	s.set_surface_clock(1000);
	s.feed(run("ls").as_bytes());
	// Lines reach the lens once they scroll off the scratch screen.
	s.feed("x\r\n".repeat(12).as_bytes());
	assert_eq!(lenses.views.load(Ordering::Relaxed), 1);
	s.set_surface_clock(1100);
	s.feed(b"y\r\n");
	assert_eq!(lenses.views.load(Ordering::Relaxed), 1, "within the tick");
	s.set_surface_clock(1300);
	s.feed(b"z\r\n");
	assert_eq!(lenses.views.load(Ordering::Relaxed), 2);
	s.set_surface_clock(2000);
	s.feed(b"");
	assert_eq!(lenses.views.load(Ordering::Relaxed), 2, "no new output, no view");
	s.feed(b"\x1b]133;D;0\x07");
	assert_eq!(lenses.views.load(Ordering::Relaxed), 3, "always at the finish");
	assert_eq!(native(&s).len(), 14);
}

#[test]
fn a_view_that_grew_changes_only_what_it_gained() {
	let (mut s, _) = lensed(20, 4, 100);
	s.set_surface_clock(1000);
	s.feed(run("ls").as_bytes());
	s.feed("x\r\n".repeat(12).as_bytes());
	let before = stamps(&s);
	assert_eq!(before.len(), 12);
	s.set_surface_clock(1300);
	s.feed(b"y\r\nz\r\n");
	let after = stamps(&s);
	assert_eq!(native(&s)[12..], ["y", "z"]);
	assert_eq!(after[..12], before, "the lines it had keep their nodes, untouched");
	s.feed(b"\x1b]133;D;0\x07");
	assert_eq!(stamps(&s)[..14], after);
}

#[test]
fn a_prompt_waiting_for_input_shows_once_the_tick_allows() {
	let (mut screen, _) = lensed(20, 4, 100);
	screen.set_surface_clock(1000);
	let inbox = Inbox::new();
	let mut term = Terminal::remote(screen, crate::pty::Silent, &inbox);
	inbox.push(format!("{}==> Upgrading\r\n", run("ls")).as_bytes());
	term.pump();
	assert_eq!(native(term.screen()), ["==> Upgrading"], "the live tail shows");
	assert_eq!(term.sync_deadline(), None, "nothing held back");
	// The prompt comes within the tick, with no newline, and output stops.
	term.set_surface_clock(SurfaceClock::Fixed(1100));
	inbox.push(b"Proceed? [y/N] ");
	term.pump();
	assert_eq!(native(term.screen()), ["==> Upgrading"]);
	assert!(term.sync_deadline().is_some(), "the host wakes for it");
	term.set_surface_clock(SurfaceClock::Fixed(1350));
	assert!(term.pump(), "the block changed with no output");
	assert_eq!(native(term.screen()), ["==> Upgrading", "Proceed? [y/N]"]);
	assert_eq!(term.sync_deadline(), None);
	// Answered and finished, the tail's lines are delivered once.
	inbox.push(b"y\r\ndone\r\n\x1b]133;D;0\x07");
	term.pump();
	assert_eq!(native(term.screen()), ["==> Upgrading", "Proceed? [y/N] y", "done"]);
}

#[test]
fn a_prompt_in_a_block_is_the_one_the_program_rests_at() {
	let (mut s, _) = lensed(20, 6, 100);
	s.set_surface_clock(1000);
	s.feed(run("ls").as_bytes());
	assert!(block(&s).is_some());
	s.feed(b"==> Installing\r\n");
	assert!(!s.after_prompt());
	s.set_surface_clock(1300);
	s.feed(b"[sudo] password for me: ");
	assert!(s.after_prompt());
	// The next one reads the same.
	let printed = s.printed();
	s.feed(b"\r\n[sudo] password for me: ");
	assert!(s.after_prompt());
	assert_ne!(s.printed(), printed);
	// Going back to the grid, it is still that prompt.
	let printed = s.printed();
	s.feed(b"\x1b[6n");
	assert!(block(&s).is_none());
	assert!(s.after_prompt());
	assert_eq!(s.printed(), printed);
}

#[test]
fn interactive_output_aborts_and_replays_into_an_identical_grid() {
	let triggers: [&[u8]; 6] = [
		b"\x1b[?1049hfull\x1b[?1049l",
		b"\x1b[?2004h",
		b"\x1b[6n",
		b"\x1bP$qm\x1b\\",
		b"\x1b[>1u",
		b"\x1b=",
	];
	// Where the anchor goes. At the bottom row, so that anchoring scrolls:
	// after a prompt ending its line, after one leaving the cursor on it
	// (ending it scrolls once more), and with a wide character ending the
	// row that scrolls off. Mid-screen, scrolling nothing: below a prompt,
	// on the cursor's row, and over text below the cursor.
	let prompts = [
		"1\r\n2\r\n3\r\n\x1b]133;A\x07$ ls\r\n",
		"1\r\n2\r\n3\r\n\x1b]133;A\x07$ ls",
		"0123456789\u{4e16}\r\n2\r\n\x1b]133;A\x07$ ls\r\n",
		"\x1b]133;A\x07$ ls\r\n",
		"\x1b]133;A\x07$ ls",
		"1\r\n2\r\n3\r\n\x1b[H\x1b]133;A\x07$ ls",
	];
	// Output before the trigger, or none: the grid it replays into is the
	// one before anchoring, row for row.
	let outputs: [&[u8]; 2] = [b"one\r\n\x1b[32mtwo", b""];
	for trigger in triggers {
		for prompt in prompts {
			for output in outputs {
				let (mut s, _) = lensed(12, 4, 100);
				let mut p = plain(12, 4, 100);
				let mut bytes = prompt.as_bytes().to_vec();
				bytes.extend_from_slice(run("ls").as_bytes());
				let chunks: [&[u8]; 4] = [&bytes, output, trigger, b" after\r\n"];
				for (i, chunk) in chunks.into_iter().enumerate() {
					s.feed(chunk);
					p.feed(chunk);
					if i == 1 {
						assert!(block(&s).is_some(), "diverting before the trigger");
					}
					if i >= 2 {
						assert_same(&s, &p);
					}
				}
				assert_eq!(s.take_replies(), p.take_replies());
				s.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07$ ");
				p.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07$ ");
				assert_same(&s, &p);
			}
		}
	}
}

#[test]
fn output_no_lens_reads_unwraps_into_an_identical_grid() {
	let (mut s, lenses) = lensed(12, 5, 100);
	let mut p = plain(12, 5, 100);
	let bytes = [
		"\x1b]133;A\x07$ cat f\r\n".to_owned(),
		run("cat f"),
		"line one is long\r\n\x1b[31mtwo\x1b[m\r\n".to_owned(),
		"\x1b]133;D;1\x07\x1b]133;A\x07$ ".to_owned(),
	];
	for chunk in &bytes {
		s.feed(chunk.as_bytes());
		p.feed(chunk.as_bytes());
	}
	assert_eq!(lenses.seen.lock().len(), 2, "the lens read it");
	assert_same(&s, &p);
	assert_eq!(s.prompt_mark(4), p.prompt_mark(4));
}

#[test]
fn a_command_that_printed_nothing_unwraps_into_an_identical_grid() {
	// `ls` in an empty directory: the lens has a view, an empty listing, but
	// the cursor goes back where the shell left it (a `ConPTY` draws the
	// prompt and its echo from its own screen, which has no anchor row).
	for output in ["", "\r\n", "  \r\n\r\n"] {
		let (mut s, lenses) = lensed(12, 5, 100);
		let mut p = plain(12, 5, 100);
		let bytes = [
			"\x1b]133;A\x07$ ls\r\n".to_owned(),
			run("ls"),
			output.to_owned(),
			"\x1b]133;D;0\x07\x1b]133;A\x07$ ".to_owned(),
		];
		for chunk in &bytes {
			s.feed(chunk.as_bytes());
			p.feed(chunk.as_bytes());
		}
		assert!(lenses.seen.lock().iter().all(|l| l.text.is_empty()), "{output:?}");
		assert_same(&s, &p);
	}
}

#[test]
fn a_keeping_lens_without_a_view_ends_done() {
	let (mut s, lenses) = lensed(20, 6, 100);
	s.set_surface_clock(1000);
	s.feed(run("keep f").as_bytes());
	s.feed(b"one\r\ntwo\r\n");
	s.set_surface_clock(1500);
	s.feed(b"\x1b]133;D;2\x07");
	assert_eq!(lenses.seen.lock().len(), 2);
	assert_eq!(prop(&s, "state"), "done");
	assert_eq!(prop(&s, "exit"), 2);
	assert!(prop(&s, "took").is_u64(), "took: {}", prop(&s, "took"));
	assert!(native(&s).is_empty());
	assert_eq!(block(&s).and_then(Surface::block_raw), Some("one\r\ntwo\r\n"));
}

#[test]
fn opened_gets_the_block_and_set_lens_view_drives_native() {
	let (mut s, lenses) = lensed(20, 6, 100);
	s.feed(run("keep f").as_bytes());
	let key = block(&s).map(Surface::key).expect("block");
	assert_eq!(*lenses.opened.lock(), [key]);
	s.feed(b"x\r\n");
	assert!(s.set_lens_view(key, Some(json!({"k": "text", "p": {"text": "first"}}))));
	assert_eq!(native(&s), ["first"]);
	s.feed(b"\x1b]133;D;0\x07");
	assert!(s.set_lens_view(key, Some(json!({"k": "text", "p": {"text": "second"}}))));
	assert_eq!(native(&s), ["second"]);
	assert!(s.set_lens_view(key, None));
	assert!(native(&s).is_empty());
	assert!(block(&s).and_then(|b| b.doc().get("native")).is_none());
	assert_eq!(prop(&s, "state"), "done");

	let missing = SurfaceId::new(key.get() + 100).expect("nonzero");
	assert!(!s.set_lens_view(missing, None));
	s.feed(b"\x1b_tsp;o;{\"id\":\"p1\"}\x1b\\");
	let inline = s
		.surfaces()
		.iter()
		.find(|x| x.mode() == SurfaceMode::Inline)
		.map(Surface::key)
		.expect("inline surface");
	assert!(!s.set_lens_view(inline, Some(json!({"k": "text"}))));
}

#[test]
fn a_view_replaces_the_nodes_it_cannot_patch() {
	let (mut s, _) = lensed(20, 6, 100);
	s.feed(run("keep f").as_bytes());
	let key = block(&s).map(Surface::key).expect("block");
	let col = |texts: &[Value]| json!({"k": "col", "c": texts});
	let text = |t: &str| json!({"k": "text", "p": {"text": t}});
	let prop_of = |s: &Screen, id: &str, key: &str| {
		block(s)
			.and_then(|b| b.doc().get(id))
			.and_then(|n| n.prop(key))
			.cloned()
	};

	let muted = json!({"k": "text", "p": {"text": "b", "s": "muted"}});
	s.set_lens_view(key, Some(col(&[text("a"), muted])));
	let first = stamps(&s);
	s.set_lens_view(key, Some(col(&[text("a"), text("b"), text("c")])));
	assert_eq!(native(&s), ["a", "b", "c"]);
	assert_eq!(stamps(&s)[0], first[0], "the same node stays");
	assert_ne!(stamps(&s)[1], first[1]);
	assert_eq!(prop_of(&s, &first[1].0, "s"), None, "a dropped prop goes");

	s.set_lens_view(key, Some(col(&[text("a")])));
	assert_eq!(native(&s), ["a"]);
	assert_eq!(stamps(&s), first[..1], "what it lost goes");

	// The root changing kind, a node's kind changing in its place, and ids
	// of the lens's own.
	s.set_lens_view(key, Some(text("t")));
	assert_eq!(native(&s), ["t"]);
	s.set_lens_view(key, Some(col(&[json!({"k": "md", "p": {"text": "m"}}), text("u")])));
	s.set_lens_view(key, Some(col(&[text("v"), text("u")])));
	assert_eq!(native(&s), ["v", "u"]);
	s.set_lens_view(key, Some(col(&[json!({"id": "mine", "k": "text", "p": {"text": "w"}})])));
	assert_eq!(native(&s), ["w"]);
	s.set_lens_view(key, Some(col(&[text("a")])));
	assert_eq!(native(&s), ["a"]);
	assert_eq!(stamps(&s).len(), 1, "the lens's own node went");
	assert_eq!(prop_of(&s, "mine", "text"), None);
}

#[test]
fn output_lines_match_what_a_lens_reads() {
	for bytes in [
		&b"abcdefghijklmnopqrstuvwxyz\r\nshort\r\n"[..],
		b"50%\r100%\r\nab\rX\r\n\x1b[1mbold\x1b[m tail",
	] {
		let (mut s, lenses) = lensed(10, 4, 100);
		s.feed(run("ls").as_bytes());
		s.feed(bytes);
		s.feed(b"\x1b]133;D;0\x07");
		let raw = block(&s)
			.and_then(Surface::block_raw)
			.expect("raw")
			.to_owned();
		assert_eq!(output_lines(&raw, 10), *lenses.seen.lock());
	}
}

#[test]
fn a_block_survives_the_prompt_that_discards_program_surfaces() {
	let (mut s, _) = lensed(20, 8, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"a\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ prog\r\n");
	s.feed(run("prog").as_bytes());
	s.feed(b"\x1b_tsp;o;{\"id\":\"p1\"}\x1b\\");
	assert!(s.surfaces().listening(), "the program's surface listens");
	s.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07$ ");
	let modes: Vec<SurfaceMode> = s.surfaces().iter().map(Surface::mode).collect();
	assert_eq!(modes, [SurfaceMode::Block]);
	assert!(!s.surfaces().listening());
	assert_eq!(prop(&s, "state"), "done");
}

#[test]
fn a_program_surface_opening_aborts_the_capture() {
	let (mut s, _) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"half\r\n");
	s.feed(b"\x1b_tsp;o;{\"id\":\"p1\"}\x1b\\");
	assert!(s.shell.lens.is_none());
	let modes: Vec<SurfaceMode> = s.surfaces().iter().map(Surface::mode).collect();
	assert_eq!(modes, [SurfaceMode::Inline]);
	assert!(
		s.capture(CaptureFormat::Text, crate::Capture::default())
			.starts_with("half\n")
	);
}

#[test]
fn a_shell_timer_writing_back_above_the_prompt_keeps_the_block() {
	for (rows, hooks) in [(3, 0), (8, 0), (8, 1), (3, 2)] {
		let (mut s, _) = lensed(20, rows, 100);
		s.feed(b"\x1b]133;A\x07$ ls\r\n");
		s.feed(run("ls").as_bytes());
		s.feed(b"a.txt\r\nb.txt\r\n\x1b]133;D;0\x07");
		// Earlier hooks can write and clear the row below the block.
		for _ in 0..hooks {
			s.feed(b"X\r\x1b[K");
		}
		// Oh My Zsh's timer runs after the command end, before PS1.
		s.feed(b"\x1b[A\x1b[14C");
		s.feed(b" /0.0s\r\n\x1b]133;A\x07$ ");
		assert_eq!(native(&s), ["a.txt", "b.txt"]);
		assert_eq!(block(&s).and_then(Surface::block_raw), Some("a.txt\r\nb.txt\r\n"));
		assert_eq!(s.scrollback_text(), "$ ls\na.txt\nb.txt\n               /0.0s\n$\n");
	}
}

#[test]
fn restoring_the_cursor_reclaims_the_saved_output_row() {
	for (save, restore) in [("\x1b7", "\x1b8"), ("\x1b[s", "\x1b[u"), ("\x1b[?1048h", "\x1b[?1048l")]
	{
		let (mut s, _) = lensed(20, 6, 100);
		s.feed(b"$ ls\r\n");
		s.feed(save.as_bytes());
		s.feed(run("ls").as_bytes());
		s.feed(b"a.txt\r\n\x1b]133;D;0\x07");
		assert_eq!(native(&s), ["a.txt"]);
		s.feed(restore.as_bytes());
		s.feed(b"replacement");
		assert!(block(&s).is_none());
		assert_eq!(s.scrollback_text(), "$ ls\nreplacement\n");
	}
}

#[test]
fn a_write_back_does_not_overwrite_text_below_the_block() {
	let (mut s, _) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"a.txt\r\n\x1b]133;D;0\x07kept\r\x1b[Anew");
	assert_eq!(s.scrollback_text(), "new\nkept\n");
}

#[test]
fn a_cursor_move_alone_does_not_add_a_row_after_a_lens() {
	let (mut s, _) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"a\r\n\x1b]133;D;0\x07\x1b[A\r\n\x1b]133;A\x07$ ");
	assert_eq!(s.scrollback_text(), "a\n$\n");
	// Once the prompt starts, a relative redraw can reclaim the row too.
	s.feed(b"\x1b[A\rnew");
	assert!(block(&s).is_none());
	assert_eq!(s.scrollback_text(), "new\n$\n");
}

#[test]
fn blocks_go_with_their_anchor_row() {
	let (mut s, _) = lensed(20, 3, 3);
	s.feed(run("ls").as_bytes());
	s.feed(b"a\r\n\x1b]133;D;0\x07");
	assert!(block(&s).is_some());
	s.feed("x\r\n".repeat(8).as_bytes());
	assert!(block(&s).is_none(), "evicted with its row from the scrollback");

	let (mut s, _) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"a\r\n\x1b]133;D;0\x07");
	s.feed(b"\x1b[H\x1b[2J\x1b[3J");
	assert!(block(&s).is_none(), "clear");

	// A full-screen program redrawing the main screen in place, as `top`
	// does: it homes the cursor and rewrites every row without clearing.
	let (mut s, _) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"a\r\n\x1b]133;D;0\x07");
	assert!(block(&s).is_some());
	s.feed(b"\x1b[Hload 0.42\x1b[K\r\nPID USER\x1b[K\r\n1 root\x1b[K");
	assert!(block(&s).is_none(), "written over");
	assert!(s.anchors().is_empty());

	let (mut s, _) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"a\r\n\x1b]133;D;0\x07\x1bc");
	assert!(block(&s).is_none(), "RIS");
}

#[test]
fn a_done_block_survives_a_snapshot() {
	let (mut s, lenses) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"a\r\nb\r\n\x1b]133;D;0\x07");
	let saved = s.save();
	let config =
		Config { lenses: Some(Arc::clone(&lenses) as Arc<dyn Lenses>), ..Config::default() };
	let copy = Screen::restore(&saved, config).expect("restores");
	assert_eq!(block(&copy).map(Surface::key), block(&s).map(Surface::key));
	assert_eq!(block(&copy).and_then(Surface::block_raw), Some("a\r\nb\r\n"));
	assert_eq!(prop(&copy, "state"), "done");
	assert_eq!(native(&copy), ["a", "b"]);
	assert!(copy.shell.lens.is_none());
	assert!(!copy.surfaces().listening());
	assert_eq!(copy.anchors(), s.anchors());
	assert_eq!(copy.save(), saved);
}

#[test]
fn a_frozen_running_block_is_history_not_a_new_capture() {
	let (mut s, lenses) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"output\r\n");
	let config = Config { lenses: Some(lenses), ..Config::default() };
	let copy = Screen::restore(&s.save_hibernated(None), config).unwrap();
	assert_eq!(prop(&copy, "state"), "done");
	assert!(copy.shell.lens.is_none());
	assert_eq!(block(&copy).and_then(Surface::block_raw), Some("output\r\n"));
	assert_eq!(prop(&s, "state"), "running", "the original may still abort hibernation");
}

#[test]
fn a_running_block_resumes_after_a_snapshot() {
	let (mut s, lenses) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed("line\r\n".repeat(10).as_bytes());
	let saved = s.save();
	let config =
		Config { lenses: Some(Arc::clone(&lenses) as Arc<dyn Lenses>), ..Config::default() };
	let mut copy = Screen::restore(&saved, config).expect("restores");
	assert_eq!(prop(&copy, "state"), "running");
	assert!(copy.shell.lens.is_some(), "captures again");
	let key = block(&copy).map(Surface::key).expect("block");
	assert_eq!(*lenses.opened.lock(), [key, key], "opened on resume");
	for screen in [&mut s, &mut copy] {
		screen.feed(b"last\r\n\x1b]133;D;0\x07");
	}
	assert_eq!(prop(&copy, "state"), "done");
	assert_eq!(native(&copy), native(&s));
	assert_eq!(native(&copy).len(), 11);
	assert_eq!(block(&copy).and_then(Surface::block_raw), block(&s).and_then(Surface::block_raw));

	// Without lenses the running block is simply done.
	let copy = Screen::restore(&saved, Config::default()).expect("restores");
	assert_eq!(prop(&copy, "state"), "done");
	assert!(copy.shell.lens.is_none());
}

#[test]
fn the_expanded_command_line_is_recognized() {
	let (mut s, lenses) = lensed(20, 6, 100);
	s.feed(b"\x1b]133;C;cmdline=ll;cmdline_expanded=ls\\ -la\x07");
	assert_eq!(lenses.asked.lock()[0], ("ls -la".to_owned(), "ll".to_owned()));
	assert!(block(&s).is_some());
	assert!(
		s.take_events()
			.contains(&Event::CommandStarted { cmdline: "ll".to_owned(), cwd: None })
	);
	assert_eq!(prop(&s, "line"), "ls -la");
	assert_eq!(prop(&s, "cmd"), "ll");
	s.feed(b"\x1b]133;D;0\x07\x1b]133;C;cmdline=echo\\;ls\x07");
	assert_eq!(lenses.asked.lock()[1], ("echo;ls".to_owned(), "echo;ls".to_owned()));
}

#[test]
fn captures_and_copies_read_a_block_as_its_output() {
	let (mut s, _) = lensed(20, 8, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"\x1b[1ma\x1b[m\r\nb\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ");
	assert_eq!(
		s.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false },),
		"$ ls\na\nb\n$\n"
	);
	assert_eq!(s.scrollback_text(), "$ ls\na\nb\n$\n");
	let ansi =
		s.capture(CaptureFormat::Ansi, crate::Capture { scrollback: true, surfaces: false });
	assert!(ansi.contains("\x1b[1ma\x1b[m\r\nb\r\n"), "{ansi:?}");
	let html =
		s.capture(CaptureFormat::Html, crate::Capture { scrollback: true, surfaces: false });
	assert!(html.contains(">a</span>\nb\n$"), "{html}");
	assert_eq!(block(&s).and_then(Surface::block_text).as_deref(), Some("a\nb"));
}

/// `conpty_lensed` starts a screen behind a Windows `ConPTY` (`?9001h`).
fn conpty_lensed(cols: u16, rows: u16, scrollback: usize) -> (Screen, Arc<TestLenses>) {
	let (mut s, lenses) = lensed(cols, rows, scrollback);
	s.feed(b"\x1b[?9001h\x1b[?1004h");
	assert!(s.behind_conpty());
	(s, lenses)
}

#[test]
fn behind_conpty_opens_lens_and_syncs_cup_row_numbers() {
	let (mut s, lenses) = conpty_lensed(24, 8, 100);
	let mut p = plain(24, 8, 100);
	p.feed(b"\x1b[?9001h\x1b[?1004h");
	let seqs = [
		"\x1b]133;A\x07$ ls\r\n".to_owned(),
		run("ls"),
		"a.txt\r\nb.txt\r\nc.txt\r\n".to_owned(),
		"\x1b]133;D;0\x07\x1b]133;A;redraw=0\x07\x1b[6;5H".to_owned(),
	];
	for chunk in &seqs {
		s.feed(chunk.as_bytes());
		p.feed(chunk.as_bytes());
	}
	assert_eq!(lenses.asked.lock().len(), 1);
	let b = block(&s).expect("lens block opened behind ConPTY");
	assert_eq!(prop(&s, "state"), "done");
	assert_eq!(prop(&s, "exit"), 0);
	assert_eq!(b.covered_rows(), 3);
	assert_eq!(native(&s), ["a.txt", "b.txt", "c.txt"]);
	// Underlying grid rows keep output so PSReadLine CUP lands identically.
	assert_eq!(s.cursor_cell(), Some((5, 4)));
	assert_eq!(s.cursor_cell(), p.cursor_cell());
	// A reset keeps `behind_conpty()`.
	s.feed(b"\x1bc");
	assert!(block(&s).is_none());
	assert!(s.behind_conpty());
}

#[test]
fn behind_conpty_capture_selection_and_search_never_duplicate() {
	let (mut s, _) = conpty_lensed(24, 8, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"\x1b[1malpha\x1b[m\r\nbeta\r\ngamma\r\n\x1b]133;D;0\x07");
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"single\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ");

	assert_eq!(
		s.capture(CaptureFormat::Text, crate::Capture::default()),
		"$ ls\nalpha\nbeta\ngamma\n$ ls\nsingle\n$\n"
	);
	assert_eq!(s.scrollback_text(), "$ ls\nalpha\nbeta\ngamma\n$ ls\nsingle\n$\n");
	let ansi = s.capture(CaptureFormat::Ansi, crate::Capture::default());
	assert_eq!(ansi.matches("alpha").count(), 1, "{ansi:?}");
	assert_eq!(ansi.matches("single").count(), 1, "{ansi:?}");
	let html = s.capture(CaptureFormat::Html, crate::Capture::default());
	assert_eq!(html.matches("beta").count(), 1, "{html}");

	// Selecting across both anchor rows and trailing covered rows yields block
	// text once.
	let anchors = s.anchors();
	assert_eq!(anchors.len(), 2);
	s.select_range((0, 0), (anchors[1].0, 23));
	assert_eq!(s.selection_text().as_deref(), Some("$ ls\nalpha\nbeta\ngamma\n$ ls\nsingle"));

	// Both multi-row (anchor + covered tail) and single-row ConPTY blocks are
	// excluded from raw grid cell search so surface search matches are not
	// duplicated.
	for needle in ["alpha", "beta", "gamma", "single"] {
		s.set_marker(Some(crate::Marker::itext(needle, 1).unwrap()));
		assert_eq!(s.marker_matches(), 0, "unexpected grid match for {needle}");
		assert!(s.marker_hits().is_empty(), "unexpected grid hit for {needle}");
		let snap = s.search_snapshot();
		let hits = snap.find_hits(&crate::Marker::itext(needle, 1).unwrap(), &AtomicBool::new(false));
		assert_eq!(hits.as_deref(), Some(&[][..]), "unexpected snapshot hit for {needle}");
	}

	// Clearing blocks (via CSI 2 J) restores visibility of surviving lines or
	// drops cleanly; verify an aborted in-flight capture exposes grid matches
	// again.
	s.feed(b"\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"reclaimed\r\n");
	s.set_marker(Some(crate::Marker::itext("reclaimed", 1).unwrap()));
	assert_eq!(s.marker_matches(), 0);
	s.feed(b"\x1b[?1000h");
	assert!(
		block(&s)
			.iter()
			.all(|b| b.block_text().as_deref() != Some("reclaimed"))
	);
	assert_eq!(s.marker_matches(), 1);
	assert_eq!(s.marker_hits().len(), 1);
}

#[test]
fn behind_conpty_unwinds_and_aborts_without_duplicating_grid() {
	// Empty output drops block cleanly.
	let (mut s, _) = conpty_lensed(20, 6, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ");
	assert!(block(&s).is_none());

	// Lens returning `view == None` (`cat`) unwinds without replaying duplicate
	// rows.
	let (mut s, _) = conpty_lensed(20, 6, 100);
	s.feed(b"\x1b]133;A\x07$ cat f\r\n");
	s.feed(run("cat f").as_bytes());
	s.feed(b"row1\r\nrow2\r\n\x1b]133;D;0\x07");
	assert!(block(&s).is_none());
	assert_eq!(s.capture(CaptureFormat::Text, crate::Capture::default()), "$ cat f\nrow1\nrow2\n");

	// Entering alt screen (`?1049h`) aborts and leaves no duplicate output on
	// return.
	let (mut s, _) = conpty_lensed(20, 6, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"before\r\n\x1b[?1049halt\x1b[?1049l");
	assert!(block(&s).is_none());
	assert_eq!(s.capture(CaptureFormat::Text, crate::Capture::default()), "$ ls\nbefore\n");

	// Mouse mode (`?1000h`) and moving cursor above anchor both abort cleanly.
	let (mut s, _) = conpty_lensed(20, 6, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"m1\r\n\x1b[?1000h");
	assert!(block(&s).is_none());

	let (mut s, _) = conpty_lensed(20, 6, 100);
	s.feed(b"\x1b]133;A\x07row0\r\n$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"below\r\n\x1b[1;1H");
	assert!(block(&s).is_none(), "cursor moved above shadow anchor");

	// `CSI 2 J` erases screen rows and clips any scrollback block covering them.
	let (mut s, _) = conpty_lensed(20, 4, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"l1\r\nl2\r\nl3\r\nl4\r\nl5\r\n\x1b]133;D;0\x07");
	assert_eq!(block(&s).expect("scrollback block").covered_rows(), 5);
	s.feed(b"\x1b[2J\x1b[Hfresh\r\n");
	let pushed_before_grid = s.lines_pushed() as i64;
	let anchor = s.anchors()[0].0;
	let max_scrollback = usize::try_from(-anchor).unwrap_or(0);
	let b = block(&s).expect("anchor stayed in scrollback");
	assert!(
		b.covered_rows() <= max_scrollback,
		"clipped at grid boundary: {} vs {}",
		b.covered_rows(),
		max_scrollback
	);
	let _ = pushed_before_grid;
}

#[test]
fn behind_conpty_output_without_trailing_newline_leaves_prompt_visible() {
	// Single line without trailing newline: next `133;A` on same row drops
	// block.
	let (mut s, _) = conpty_lensed(20, 6, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"foo\x1b]133;D;0\x07\x1b]133;A\x07 $ ");
	assert!(block(&s).is_none(), "single-row block on prompt row is dropped");
	assert!(
		s.capture(CaptureFormat::Text, crate::Capture::default())
			.contains("foo $")
	);

	// Multi-row ending without trailing newline: `133;A` shrinks covered_rows
	// so the last row hosting the new prompt stays visible.
	let (mut s, _) = conpty_lensed(20, 6, 100);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	s.feed(b"foo\r\nbar\x1b]133;D;0\x07\x1b]133;A\x07 $ ");
	let b = block(&s).expect("first row stays lensed");
	assert_eq!(b.covered_rows(), 1);
	let text = s.capture(CaptureFormat::Text, crate::Capture::default());
	assert!(text.contains("bar $"), "new prompt row must remain visible: {text:?}");
}

#[test]
fn behind_conpty_scrolls_reflows_resizes_live_and_roundtrips_snapshot() {
	let (mut s, lenses) = conpty_lensed(20, 8, 200);
	s.feed(b"\x1b]133;A\x07$ ls\r\n");
	s.feed(run("ls").as_bytes());
	// Mid-capture resize shifting scrollback must NOT abort shadow capture.
	s.feed(b"first_long_token_12\r\n");
	s.resize(12, 8);
	assert!(s.shell.lens.is_some(), "mid-capture resize must keep ConPTY shadow capture active");
	for i in 2..=40 {
		s.feed(format!("line_{i:02}_abcdef\r\n").as_bytes());
	}
	s.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07PS> ");
	let b = block(&s).expect("tall ConPTY block");
	let rows_at_12 = b.covered_rows();
	assert!(rows_at_12 >= 40, "expected >= 40 physical rows, got {rows_at_12}");

	// Narrower reflow wraps long lines and expands `covered_rows` accordingly,
	// keeping the new prompt `PS>` uncovered.
	s.resize(8, 8);
	let rows_at_8 = block(&s).expect("block after reflow").covered_rows();
	assert!(
		rows_at_8 > rows_at_12,
		"wrapping at width 8 should increase covered_rows: {rows_at_8} <= {rows_at_12}"
	);
	let text = s.capture(CaptureFormat::Text, crate::Capture::default());
	assert!(text.ends_with("PS>\n"), "prompt should stay intact after reflow: {text:?}");

	// Snapshot save & restore preserves `covered_rows` via `;span=N`.
	let saved = s.save();
	let config =
		Config { lenses: Some(Arc::clone(&lenses) as Arc<dyn Lenses>), ..Config::default() };
	let copy = Screen::restore(&saved, config).expect("restores");
	assert_eq!(
		block(&copy).map(Surface::covered_rows),
		Some(rows_at_8),
		"restored covered_rows must match original"
	);
}

#[test]
fn behind_conpty_skips_non_blank_cursor_row_on_133c() {
	let (mut s, lenses) = conpty_lensed(24, 8, 100);
	s.feed(b"\x1b]133;A\x07$ ls");
	s.feed(run("ls").as_bytes());
	assert!(block(&s).is_none(), "non-blank prompt line must not be clobbered");
	assert!(lenses.asked.lock().is_empty());
}

#[cfg(all(windows, native))]
#[test]
fn real_conpty_opens_and_closes_lens_block() {
	use std::time::{Duration, Instant};

	if !crate::pty::conpty::uses_shipped_conpty() {
		return;
	}

	let lenses = Arc::new(TestLenses::default());
	let config = Config {
		scrollback_lines: 200,
		surfaces: true,
		lenses: Some(Arc::clone(&lenses) as Arc<dyn Lenses>),
		..Config::default()
	};
	let script = r#"
[Console]::Write("READY`r`n")
[void][Console]::ReadLine()
$e = [char]27
$a = [char]7
[Console]::Write("${e}]133;A${a}$ ls`r`n")
[Console]::Write("${e}]133;C;cmdline=ls${a}")
[Console]::Write("alpha`r`nbeta`r`ngamma`r`n")
[Console]::Write("${e}]133;D;0${a}${e}]133;A${a}AFTER`r`n")
"#;
	let mut term = Terminal::spawn_with(
		crate::SpawnOptions {
			program: "powershell.exe",
			args: &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script],
			launcher: &[],
			cwd: &std::env::temp_dir(),
			cols: 80,
			rows: 24,
			config,
			shell_integration: crate::ShellIntegration::Disabled,
			base_env: None,
			env: &[],
			resume: false,
		},
		stencil_thread::Wake::Noop,
	)
	.expect("spawn powershell.exe behind ConPTY");
	term.screen_mut().set_surface_env(SurfaceEnv {
		enabled: true,
		lenses: true,
		..SurfaceEnv::default()
	});

	let screen_text = |term: &Terminal| -> String {
		term
			.screen()
			.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false })
	};
	let deadline = Instant::now() + Duration::from_secs(20);
	while Instant::now() < deadline {
		term.pump();
		if term.screen().behind_conpty() && screen_text(&term).contains("READY") {
			break;
		}
		std::thread::sleep(Duration::from_millis(20));
	}
	assert!(term.screen().behind_conpty(), "expected ConPTY win32-input-mode");
	assert!(
		screen_text(&term).contains("READY"),
		"child never printed READY: {}",
		screen_text(&term)
	);

	term.write(b"\r\n");

	let deadline = Instant::now() + Duration::from_secs(20);
	while Instant::now() < deadline {
		term.pump();
		if block(term.screen()).is_some_and(|_b| prop(term.screen(), "state") == "done")
			&& screen_text(&term).contains("AFTER")
		{
			break;
		}
		std::thread::sleep(Duration::from_millis(20));
	}
	let s = term.screen();
	let b = block(s).expect("expected lens block through real ConPTY");
	assert_eq!(prop(s, "state"), "done");
	assert!(b.covered_rows() >= 3, "expected covered_rows >= 3, got {}", b.covered_rows());
	assert_eq!(native(s), ["alpha", "beta", "gamma"]);
}

/// A lost command's block shows what it had printed, an unfinished line too,
/// and stops running.
#[test]
fn a_lost_commands_block_keeps_its_output() {
	let (mut s, _) = lensed(20, 6, 100);
	s.feed(run("ls").as_bytes());
	s.feed(b"a.txt\r\nhalf");
	s.program_lost();
	assert!(s.shell.lens.is_none());
	assert_eq!(native(&s), ["a.txt", "half"]);
	assert_eq!((prop(&s, "state"), prop(&s, "exit")), (json!("done"), Value::Null));
}

/// Without a view a lost command's output replays into the grid: a
/// synchronized update it left open must not hold there, hiding that output.
#[test]
fn a_lost_commands_replayed_update_ends() {
	let (mut s, _) = lensed(20, 3, 100);
	s.feed(run("cat log").as_bytes());
	s.feed(b"start\r\n\x1b[?2026hprogress 40%");
	assert!(!s.synchronized(), "the block holds the update, not the screen");
	s.program_lost();
	assert!(block(&s).is_none());
	assert!(!s.synchronized());
	let shown = [0, 1].map(|row| {
		let runs = s.shown().runs(row).into_iter();
		runs.map(|run| run.text).collect::<String>()
	});
	assert_eq!(shown.each_ref().map(|text| text.trim_end()), ["start", "progress 40%"]);
}
