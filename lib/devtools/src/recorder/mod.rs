//! Recorder: Chrome's Recorder for scenarios.
//!
//! While recording, the input reaching the inspected document ([`observe`], fed
//! by [`crate::Inspector::intercept`]) becomes scenario steps
//! ([`record::Recording`]); viewport changes become `size` steps. The
//! steps can be edited, deleted and added to (`shot NAME`, `wait N`),
//! replayed through [`Driver::run`](stencil_window::Driver::run) at a
//! chosen [`Speed`] with the running step highlighted and failures shown on
//! their step, copied as a scenario or saved as a golden.

pub mod record;
pub mod view;

use std::path::PathBuf;

use record::{Change, Recording};
use stencil_i18n::tr;
use stencil_ui::{
	EventKind, InputEvent, NodeId,
	gfx::{Size, Vec2},
};
use stencil_window::Driver;

use crate::{agent::Cx, elements::selector, overlay::Overlay};

/// How often (ms) a step that keeps absorbing input (a drag, typing, a
/// scroll) republishes.
const REWRITE_EVERY: f64 = 100.0;

/// Elements a press means even when it lands on something inside them.
const INTERACTIVE: &str = "a,button,input,textarea,select,label,summary,[role=button],[role=tab],\
                           [role=menuitem],[role=menuitemradio],[role=menuitemcheckbox],\
                           [role=option],[role=checkbox],[role=radio],[role=switch],[role=link],\
                           [role=treeitem],[role=slider]";

/// A click target this large is a surface (a canvas, a list): pressing it
/// away from its center is recorded at the press's point.
const SURFACE: Size = Size::new(320.0, 200.0);
/// How far (px) from a surface's center a press may land and still be
/// recorded by selector.
const NEAR_CENTER: f32 = 16.0;

/// What the Recorder panel shows.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Model {
	/// Bumped on every republish.
	pub version:   u64,
	/// Input is being recorded.
	pub recording: bool,
	/// A replay is under way.
	pub replaying: bool,
	/// The replay's pace.
	pub speed:     Speed,
	/// The steps.
	pub steps:     Vec<Step>,
	/// The script was just copied.
	pub copied:    bool,
	/// The outcome of the last save: the file written, or why not.
	#[serde(with = "crate::native_path::outcome")]
	pub saved:     Option<Result<PathBuf, String>>,
}

impl Model {
	/// The steps as a scenario file.
	pub fn script(&self) -> String {
		script(self.steps.iter().map(|s| s.line.as_str()))
	}
}

/// One scenario line, its replay and its optional camera direction.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Step {
	/// The scenario line.
	pub line:      String,
	/// Its replay.
	pub status:    Status,
	/// How to film this step. Does not change the replay or golden.
	pub direction: Direction,
	/// CSS selector overriding the command's inferred target.
	pub target:    String,
}

/// A direction in the film script's `direct` list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Direction {
	/// Leave the camera to the preset.
	#[default]
	Auto,
	/// Compose around this target.
	Frame,
	/// Track the target as it moves.
	Follow,
	/// Raise the target above its surroundings.
	Lift,
	/// Change shots here.
	Cut,
	/// Hide the target in the rendered film.
	Redact,
}

/// How a step's replay went.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Status {
	/// Not replayed.
	#[default]
	Idle,
	/// Runs next.
	Running,
	/// Ran.
	Done,
	/// Failed with this message (the replay stopped there).
	Failed(String),
}

/// How fast a replay goes (Chrome's replay speeds).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Speed {
	/// One step per frame; recorded waits only.
	#[default]
	Normal,
	/// Half a second between steps.
	Slow,
	/// A second between steps.
	VerySlow,
	/// Two seconds between steps.
	ExtremelySlow,
}

impl Speed {
	/// Every speed, fastest first.
	pub const ALL: [Self; 4] = [Self::Normal, Self::Slow, Self::VerySlow, Self::ExtremelySlow];

	/// Its label.
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Normal => tr!("recorder.speed_normal"),
			Self::Slow => tr!("recorder.speed_slow"),
			Self::VerySlow => tr!("recorder.speed_very_slow"),
			Self::ExtremelySlow => tr!("recorder.speed_extremely_slow"),
		}
	}

	/// The pause between two steps (ms).
	const fn pause(self) -> f64 {
		match self {
			Self::Normal => 0.0,
			Self::Slow => 500.0,
			Self::VerySlow => 1000.0,
			Self::ExtremelySlow => 2000.0,
		}
	}
}

/// What the Recorder panel asks of the agent.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum Request {
	/// Starts (a new recording, the viewport's `size` first) or stops
	/// recording.
	Record(bool),
	/// Removes every step.
	Clear,
	/// Replaces step `index`'s line.
	Edit {
		/// The step.
		index: usize,
		/// Its new line.
		line:  String,
	},
	/// Inserts a step before `index` (`steps.len()` appends).
	Insert {
		/// Where.
		index: usize,
		/// The line.
		line:  String,
	},
	/// Removes step `index`.
	Delete(usize),
	/// Changes the film treatment of one line.
	Direct {
		/// The step.
		index:     usize,
		/// Its camera direction.
		direction: Direction,
		/// Its target override.
		target:    String,
	},
	/// Replays the steps from the first (stops recording).
	Replay,
	/// Stops the replay.
	Stop,
	/// Sets the replay's pace.
	Speed(Speed),
	/// Copies the script to the clipboard.
	Copy,
	/// Writes the script to this file (its directories created).
	Save(#[serde(with = "crate::native_path")] PathBuf),
}

/// The agent's Recorder state for one inspected document.
#[derive(Debug, Default)]
pub struct State {
	/// The steps and what the last one still absorbs.
	rec:       Recording,
	/// Each step's replay.
	status:    Vec<Status>,
	/// Recording is on.
	recording: bool,
	/// The replay under way.
	replay:    Option<Replay>,
	/// The replay's pace.
	speed:     Speed,
	/// The viewport size last recorded.
	viewport:  Size,
	/// The model is stale and republishes now.
	dirty:     bool,
	/// The last step absorbed input since the last publish (republished at
	/// most every [`REWRITE_EVERY`] ms).
	held:      bool,
	/// When the steps were last published (ms).
	shown_at:  f64,
	/// The script was just copied.
	copied:    bool,
	/// The last save's outcome.
	saved:     Option<Result<PathBuf, String>>,
	/// The recording's clock.
	clock:     Clock,
}

/// The time recorded steps are stamped with: it advances by wall time or
/// by the inspected document's time, whichever moved more. A window's
/// document clock may stand still between frames, while a headless
/// session's moves by its scenario's waits rather than by wall time.
#[derive(Debug, Default, Clone, Copy)]
struct Clock {
	/// Wall time at the last reading (ms since the inspector opened).
	wall: f64,
	/// Document time then.
	doc:  f64,
	/// The recording's time then.
	at:   f64,
}

impl Clock {
	/// The recording's time now.
	fn read(&mut self, cx: &mut Cx<'_>) -> f64 {
		let (wall, doc) = (cx.now, cx.target.document().now);
		self.at += (wall - self.wall).max(doc - self.doc).max(0.0);
		self.wall = wall;
		self.doc = doc;
		self.at
	}
}

/// A replay under way.
#[derive(Debug, Clone, Copy)]
struct Replay {
	/// The step that runs next.
	next: usize,
	/// When it runs ([`Clock`] ms: a headless session's waits count).
	at:   f64,
}

/// Applies `request`.
pub(crate) fn serve(state: &mut State, cx: &mut Cx<'_>, model: &mut Model, request: Request) {
	state.dirty = true;
	state.copied = false;
	// Closing flushes a held key press into a new step: do it before the
	// status and published slots are sized to the steps.
	if matches!(
		request,
		Request::Record(false)
			| Request::Edit { .. }
			| Request::Insert { .. }
			| Request::Delete(_)
			| Request::Replay
	) {
		state.rec.close();
	}
	state.status.resize(state.rec.steps.len(), Status::Idle);
	// Film marks live on the published steps. Keep their slots aligned even
	// when several edits arrive together or identical commands repeat.
	model
		.steps
		.resize_with(state.rec.steps.len(), Step::default);
	match request {
		Request::Record(on) => {
			if on {
				let (size, _) = cx.target.viewport();
				state.viewport = size;
				state
					.rec
					.start(format!("size {} {}", record::num(size.w), record::num(size.h)));
				state.status.clear();
				model.steps.clear();
				state.replay = None;
				state.saved = None;
				state.clock.read(cx);
			}
			state.recording = on;
		},
		Request::Clear => {
			state.rec = Recording::default();
			state.status.clear();
			model.steps.clear();
			state.replay = None;
			state.recording = false;
			state.saved = None;
		},
		Request::Edit { index, line } => {
			if let Some(step) = state.rec.steps.get_mut(index) {
				line.trim().clone_into(step);
				state.status[index] = Status::Idle;
			}
		},
		Request::Insert { index, line } => {
			let index = index.min(state.rec.steps.len());
			state.rec.steps.insert(index, line.trim().to_owned());
			state.status.insert(index, Status::Idle);
			model.steps.insert(index, Step::default());
		},
		Request::Delete(index) => {
			if index < state.rec.steps.len() {
				state.rec.steps.remove(index);
				state.status.remove(index);
				model.steps.remove(index);
			}
		},
		Request::Direct { index, direction, target } => {
			if let Some(step) = model.steps.get_mut(index) {
				step.direction = direction;
				step.target = target;
			}
		},
		Request::Replay => {
			state.recording = false;
			state.status.iter_mut().for_each(|s| *s = Status::Idle);
			if let Some(first) = state.status.first_mut() {
				*first = Status::Running;
				let at = state.clock.read(cx);
				state.replay = Some(Replay { next: 0, at });
			}
		},
		Request::Stop => stop(state),
		Request::Speed(speed) => state.speed = speed,
		Request::Copy => {
			let text = script(state.rec.steps.iter().map(String::as_str));
			cx.target.copy(&text);
			state.copied = true;
		},
		Request::Save(path) => {
			let text = script(state.rec.steps.iter().map(String::as_str));
			state.saved = Some(save(&path, &text).map(|()| path));
		},
	}
}

/// Brings `model` up to date: records viewport changes, runs the replay's
/// next step when it is due.
pub(crate) fn publish(state: &mut State, cx: &mut Cx<'_>, model: &mut Model) {
	if state.recording {
		let (size, _) = cx.target.viewport();
		if state.viewport != size {
			state.viewport = size;
			let at = state.clock.read(cx);
			state.rec.size(at, size.w, size.h);
		}
	}
	replay(state, cx);
	match state.rec.take_change() {
		Change::Pushed => state.dirty = true,
		Change::Rewritten => state.held = true,
		Change::None => {},
	}
	state.status.resize(state.rec.steps.len(), Status::Idle);
	let due = state.dirty || (state.held && cx.due(&mut state.shown_at, REWRITE_EVERY));
	if !due {
		return;
	}
	state.dirty = false;
	state.held = false;
	state.shown_at = cx.now;
	model.recording = state.recording;
	model.replaying = state.replay.is_some();
	model.speed = state.speed;
	model.copied = state.copied;
	model.saved.clone_from(&state.saved);
	model
		.steps
		.resize_with(state.rec.steps.len(), Step::default);
	for ((step, line), status) in model
		.steps
		.iter_mut()
		.zip(&state.rec.steps)
		.zip(&state.status)
	{
		if step.line != *line {
			step.line.clone_from(line);
		}
		if step.status != *status {
			step.status = status.clone();
		}
	}
	cx.bump(&mut model.version);
}

/// Sees input about to reach the inspected document: recorded while
/// recording.
pub(crate) fn observe(state: &mut State, cx: &mut Cx<'_>, event: &InputEvent) {
	if !state.recording || state.replay.is_some() {
		return;
	}
	let now = state.clock.read(cx);
	let target = &mut *cx.target;
	let overlay = &cx.core.overlay;
	state
		.rec
		.feed(now, event, &mut |p| press_target(target, overlay, p.x, p.y));
}

/// Runs the replay's next step when it is due.
fn replay(state: &mut State, cx: &mut Cx<'_>) {
	let Some(mut run) = state.replay else {
		return;
	};
	let now = state.clock.read(cx);
	if now < run.at {
		cx.again(run.at - now);
		return;
	}
	let index = run.next;
	let Some(line) = state.rec.steps.get(index).cloned() else {
		stop(state);
		return;
	};
	let mut pause = state.speed.pause();
	state.status[index] = if line.is_empty() || line.starts_with('#') {
		Status::Done
	} else if let Some(ms) = wait_ms(&line) {
		// The replay itself waits, so the panel stays live meanwhile.
		pause = pause.max(ms);
		Status::Done
	} else {
		match cx.target.run(&line) {
			Ok(_) => Status::Done,
			Err(message) => Status::Failed(message),
		}
	};
	state.dirty = true;
	if matches!(state.status[index], Status::Failed(_)) || index + 1 >= state.rec.steps.len() {
		state.replay = None;
		return;
	}
	state.status[index + 1] = Status::Running;
	run.next = index + 1;
	run.at = now + pause;
	state.replay = Some(run);
	cx.again(pause);
}

/// Ends the replay; the step that was to run next goes back to idle.
fn stop(state: &mut State) {
	if let Some(run) = state.replay.take()
		&& let Some(status) = state.status.get_mut(run.next)
		&& *status == Status::Running
	{
		*status = Status::Idle;
	}
}

/// The ms of a `wait N` line.
fn wait_ms(line: &str) -> Option<f64> {
	let mut words = line.split_whitespace();
	(words.next() == Some("wait"))
		.then(|| words.next()?.parse::<f64>().ok())
		.flatten()
		.filter(|_| words.next().is_none())
}

/// `lines` as a scenario file.
fn script<'a>(lines: impl Iterator<Item = &'a str>) -> String {
	let mut out = String::from("# Recorded with Stencil DevTools.\n");
	for line in lines {
		out.push_str(line);
		out.push('\n');
	}
	out
}

/// Writes `text` to `path`, creating its directories.
fn save(path: &std::path::Path, text: &str) -> Result<(), String> {
	if path.is_empty() {
		return Err(tr!("recorder.missing_file").into_owned());
	}
	if let Some(dir) = path.parent()
		&& !dir.is_empty()
	{
		std::fs::create_dir_all(dir).map_err(|e| {
			tr!("recorder.file_error", path = dir.display().to_string(), error = e.to_string())
		})?;
	}
	std::fs::write(path, text).map_err(|e| {
		tr!("recorder.file_error", path = path.display().to_string(), error = e.to_string())
	})
}

/// The scenario target of a press at `(x, y)`: a unique selector of the
/// element it means (the nearest interactive ancestor or one with a click
/// handler, else the element under it), or the point itself when there is
/// none, a replay's click at the selector's center would land elsewhere,
/// or the element is a large surface pressed away from its center.
fn press_target(target: &mut dyn Driver, overlay: &Overlay, x: f32, y: f32) -> String {
	let point = || format!("{} {}", record::num(x), record::num(y));
	let doc = target.document();
	let Some(hit) = doc.hit_test(x, y).filter(|n| !overlay.contains(doc, *n)) else {
		return point();
	};
	let (html, body) = (doc.root(), doc.body());
	let chain: Vec<NodeId> = doc
		.inclusive_ancestors(hit)
		.filter(|n| doc.node(*n).tag().is_some() && *n != html && *n != body)
		.collect();
	let Some(&leaf) = chain.first() else {
		return point();
	};
	let node = chain
		.iter()
		.copied()
		.find(|&n| {
			target.document().closest(n, INTERACTIVE) == Some(n)
				|| target.listeners(n).iter().any(|(kind, _)| {
					matches!(
						kind,
						EventKind::Click
							| EventKind::DblClick
							| EventKind::PointerDown
							| EventKind::PointerUp
					)
				})
		})
		.unwrap_or(leaf);
	let doc = target.document();
	let r = doc.rect(node).raw();
	let center = r.center();
	let lands = doc
		.hit_test(center.x, center.y)
		.is_some_and(|h| h == node || doc.ancestors(h).any(|a| a == node));
	let surface = r.w > SURFACE.w || r.h > SURFACE.h;
	let far = Vec2::new(x, y).distance(center) > NEAR_CENTER;
	if !lands || (surface && far) {
		return point();
	}
	record::target(&selector::unique(doc, node))
}

#[cfg(test)]
mod tests {
	use stencil_ui::{
		Document, EventKind, InputEvent, Key, Modifiers, Physical, Pointer, PointerButton, Tag,
	};
	use stencil_window::Driver as _;

	use super::{Request as R, Status};
	use crate::{Request, testing::Pair};

	/// A pair whose app has a button `#save` (with a click handler) holding
	/// a label, and a field `.name`.
	fn app() -> Pair {
		let mut p = Pair::default();
		let doc = p.target.document();
		let body = doc.body();
		let save = doc.create(Tag::Button);
		doc.set_attr(save, "id", "save");
		doc.set_style(save, "position:absolute;left:10px;top:10px;width:100px;height:30px");
		let label = doc.create(Tag::Span);
		doc.append_text(label, "Save");
		doc.append(save, label);
		doc.append(body, save);
		let card = doc.create(Tag::Div);
		doc.add_class(card, "card");
		doc.set_style(card, "position:absolute;left:10px;top:60px;width:80px;height:40px");
		doc.append(body, card);
		let other = doc.create(Tag::Div);
		doc.add_class(other, "card");
		doc.append(body, other);
		p.target
			.app
			.ui
			.on(card, EventKind::Click, |_: &mut Document, _| {});
		p.settle();
		p
	}

	fn input(p: &mut Pair, event: InputEvent) {
		assert!(!p.inspector.intercept(&mut p.target, &event));
	}

	fn click(p: &mut Pair, x: f32, y: f32, button: PointerButton, clicks: u32, mods: Modifiers) {
		let pointer = Pointer::MOUSE;
		input(p, InputEvent::PointerDown { x, y, button, clicks, pointer, mods });
		input(p, InputEvent::PointerUp { x, y, button, pointer, mods });
	}

	fn press(p: &mut Pair, key: Key, mods: Modifiers, text: Option<&str>) {
		let physical = Physical::default();
		input(p, InputEvent::KeyDown { key, mods, repeat: false, physical });
		if let Some(text) = text {
			input(p, InputEvent::Text(text.to_owned()));
		}
		input(p, InputEvent::KeyUp { key, mods, physical });
	}

	fn lines(p: &Pair) -> Vec<String> {
		p.front
			.model()
			.recorder
			.steps
			.iter()
			.map(|s| s.line.clone())
			.collect()
	}

	fn recording() -> Pair {
		let mut p = app();
		p.send(Request::Recorder(R::Record(true)));
		p.settle();
		p
	}

	#[test]
	fn clicks_record_the_element_they_mean_by_a_unique_selector() {
		let mut p = recording();
		let none = Modifiers::default();
		// On the button's label: the button is what the press means.
		click(&mut p, 20.0, 20.0, PointerButton::Primary, 1, none);
		click(&mut p, 30.0, 70.0, PointerButton::Primary, 1, none);
		click(&mut p, 30.0, 70.0, PointerButton::Primary, 2, none);
		let shift = Modifiers { shift: true, primary: true, ..none };
		click(&mut p, 20.0, 20.0, PointerButton::Secondary, 1, shift);
		// Nothing there: the point itself.
		click(&mut p, 600.0, 500.0, PointerButton::Primary, 1, none);
		p.settle();
		assert_eq!(lines(&p), [
			"size 1024 768",
			"click \"#save\"",
			"dblclick div.card:nth-child(2)",
			"click \"#save\" right meta shift",
			"click 600 500",
		]);
		let doc = p.target.document();
		assert_eq!(
			doc.query_all("div.card:nth-child(2)").unwrap().len(),
			1,
			"selectors resolve uniquely"
		);
	}

	#[test]
	fn typing_coalesces_and_other_keys_are_combos() {
		let mut p = recording();
		let none = Modifiers::default();
		let shift = Modifiers { shift: true, ..none };
		press(&mut p, Key::Char('h'), shift, Some("H"));
		press(&mut p, Key::Char('i'), none, Some("i"));
		press(&mut p, Key::Space, none, Some(" "));
		press(&mut p, Key::Char('"'), shift, Some("\""));
		press(&mut p, Key::Enter, none, None);
		press(&mut p, Key::Char('k'), Modifiers { primary: true, ..none }, None);
		press(&mut p, Key::Char('z'), Modifiers { primary: true, shift: true, ..none }, None);
		press(&mut p, Key::Down, Modifiers { alt: true, ..none }, None);
		press(&mut p, Key::Char('j'), none, None);
		p.settle();
		assert_eq!(lines(&p), [
			"size 1024 768",
			"type \"Hi \\\"\"",
			"key Enter",
			"key Meta+k",
			"key Meta+Shift+z",
			"key Alt+ArrowDown",
			"key j",
		]);
	}

	#[test]
	fn viewport_changes_are_size_steps_and_stopping_ends_recording() {
		let mut p = recording();
		p.target.set_viewport(800.0, 600.0, None);
		p.settle();
		press(&mut p, Key::Escape, Modifiers::default(), None);
		p.target.set_viewport(700.0, 500.0, None);
		p.settle();
		p.send(Request::Recorder(R::Record(false)));
		p.settle();
		press(&mut p, Key::Tab, Modifiers::default(), None);
		p.settle();
		assert_eq!(lines(&p), ["size 800 600", "key Escape", "size 700 500"]);
		assert!(!p.front.model().recorder.recording);
	}

	#[test]
	fn steps_edit_and_replay_through_the_target() {
		let mut p = recording();
		click(&mut p, 20.0, 20.0, PointerButton::Primary, 1, Modifiers::default());
		p.send(Request::Recorder(R::Record(false)));
		p.send(Request::Recorder(R::Insert { index: 2, line: "shot after-save".to_owned() }));
		p.send(Request::Recorder(R::Insert { index: 0, line: "# setup".to_owned() }));
		p.send(Request::Recorder(R::Edit { index: 1, line: " size 1440 900 ".to_owned() }));
		p.send(Request::Recorder(R::Delete(0)));
		p.settle();
		assert_eq!(lines(&p), ["size 1440 900", "click \"#save\"", "shot after-save"]);

		p.send(Request::Recorder(R::Replay));
		for _ in 0..10 {
			p.settle();
		}
		assert_eq!(p.target.ran, ["size 1440 900", "click \"#save\"", "shot after-save"]);
		let model = p.front.model();
		assert!(!model.recorder.replaying);
		assert!(
			model
				.recorder
				.steps
				.iter()
				.all(|s| s.status == Status::Done)
		);
	}

	#[test]
	fn a_held_key_press_becomes_a_step_before_an_edit_applies() {
		let requests = [
			(R::Record(false), &["size 1024 768", "key a"][..]),
			(R::Insert { index: usize::MAX, line: "wait 1".to_owned() }, &[
				"size 1024 768",
				"key a",
				"wait 1",
			]),
			(R::Edit { index: 1, line: "key b".to_owned() }, &["size 1024 768", "key b"]),
			(R::Delete(1), &["size 1024 768"]),
			(R::Replay, &["size 1024 768", "key a"]),
		];
		for (request, expected) in requests {
			let mut p = recording();
			// No text or key-up yet: the press is still held by the recording.
			let (key, mods) = (Key::Char('a'), Modifiers::default());
			let physical = Physical::default();
			input(&mut p, InputEvent::KeyDown { key, mods, repeat: false, physical });
			p.send(Request::Recorder(request));
			p.settle();
			assert_eq!(lines(&p), expected);
		}
	}

	#[test]
	fn copy_and_save_export_the_script() {
		let mut p = recording();
		press(&mut p, Key::Escape, Modifiers::default(), None);
		p.send(Request::Recorder(R::Copy));
		let dir = std::env::temp_dir().join(format!("dt-recorder-{}", std::process::id()));
		let path = dir.join("goldens").join("flow.txt");
		p.send(Request::Recorder(R::Save(path.clone())));
		p.settle();
		let script = "# Recorded with Stencil DevTools.\nsize 1024 768\nkey Escape\n";
		assert_eq!(p.target.copied.as_deref(), Some(script));
		assert_eq!(std::fs::read_to_string(&path).unwrap(), script);
		assert_eq!(p.front.model().recorder.saved, Some(Ok(path)));
		std::fs::remove_dir_all(dir).unwrap();

		p.send(Request::Recorder(R::Save(std::path::PathBuf::new())));
		p.settle();
		assert!(matches!(p.front.model().recorder.saved, Some(Err(_))));
	}
}
