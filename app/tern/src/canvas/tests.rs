//! The canvas hub and its windows end to end: in-process hubs keeping
//! canvases in a temporary directory, windows as [`Canvases`] with replicas
//! built from what they hear.

use std::{
	fs,
	path::{Path, PathBuf},
	sync::Arc,
	thread,
	time::{Duration, Instant, SystemTime},
};

use bytes::Bytes;
use parking_lot::Mutex;
use stencil_canvas::model::{
	Asset, AssetId, BoldSpans, Change, Ids, Image, Kind, Op, Records, Shape, Text, TextStyle, ZIndex,
};

use super::{
	canvas_name,
	client::{CanvasEvent, Canvases},
	hub::{Access, FlushError, Hub, Sink, Tuning},
	wire::{Assembler, Error, Reply, Request},
};
use crate::{
	daemon::{outbox::Budget, wire::Reply as DaemonReply},
	session::hosts::LOCAL,
};

/// How long a test waits for the hub.
const PATIENCE: Duration = Duration::from_secs(10);

/// Delays for tests that do not wait on them.
const SLOW: Tuning = Tuning {
	autosave:   Duration::from_secs(3600),
	linger:     Duration::from_secs(3600),
	orphan_age: Duration::from_secs(3600),
	flush_wait: PATIENCE,
	piece:      super::hub::PIECE,
};

/// A window: its canvas link and the replica of one document.
struct Window {
	/// The link.
	canvases: Canvases,
	/// The document.
	doc:      u64,
	/// The replica.
	records:  Records,
	/// Everything heard, in order.
	heard:    Vec<CanvasEvent>,
}

impl Window {
	/// A window on `hub` opening `canvas`.
	fn open(hub: &Arc<Hub>, canvas: &str) -> Self {
		let mut canvases = Canvases::new();
		canvases.in_process(LOCAL, hub);
		let doc = canvases.open(LOCAL, canvas);
		let mut window = Self { canvases, doc, records: Records::default(), heard: Vec::new() };
		window.until(|w| w.heard(|e| matches!(e, CanvasEvent::Snapshot { first: true, .. })));
		window
	}

	/// Applies what arrived to the replica, as a canvas block would.
	fn drive(&mut self) {
		let events: Vec<CanvasEvent> = self.canvases.poll().collect();
		for event in events {
			match &event {
				CanvasEvent::Snapshot { snapshot, replay, .. } => {
					self.records = Records::from(snapshot.clone());
					for change in replay {
						self.records.apply(change);
					}
				},
				CanvasEvent::Changed { change, replay, .. } => {
					self.records.apply(change);
					for change in replay {
						self.records.apply(change);
					}
				},
				_ => {},
			}
			self.heard.push(event);
		}
	}

	/// Drives until `done` holds.
	fn until(&mut self, done: impl Fn(&Self) -> bool) {
		let start = Instant::now();
		loop {
			self.drive();
			if done(self) {
				return;
			}
			assert!(start.elapsed() < PATIENCE, "gave up waiting; heard {:?}", self.heard);
			thread::sleep(Duration::from_millis(2));
		}
	}

	/// Makes `change`, as the block would: the replica first.
	fn edit(&mut self, change: Change) -> u64 {
		self.records.apply(&change);
		self.canvases.push(self.doc, &change).expect("open")
	}

	/// Whether it heard an event `matches` accepts.
	fn heard(&self, matches: impl Fn(&CanvasEvent) -> bool) -> bool {
		self.heard.iter().any(matches)
	}

	/// Whether its change `number` was acknowledged.
	fn acked(&self, number: u64) -> bool {
		self.heard(|e| matches!(e, CanvasEvent::Acked { number: n, .. } if *n == number))
	}
}

/// A group shape with a fresh id at `x`.
fn shape(ids: &mut Ids, x: f64) -> Shape {
	let mut shape = Shape::new(ids.mint(), ZIndex::first(), Kind::Group);
	shape.x = x;
	shape
}

/// Puts `shape`.
fn put(shape: &Shape) -> Change {
	Change::from(Op::Put(shape.clone()))
}

/// An asset holding `bytes`.
fn asset(bytes: &[u8]) -> Asset {
	Asset {
		id:     AssetId::of(bytes),
		mime:   String::from("image/png"),
		width:  2,
		height: 3,
		bytes:  Arc::from(bytes),
	}
}

/// An image shape showing `asset`.
fn image(ids: &mut Ids, asset: AssetId) -> Shape {
	Shape::new(
		ids.mint(),
		ZIndex::first(),
		Kind::Image(Image { asset, w: 20.0, h: 30.0, crop: None }),
	)
}

/// A hub keeping its canvases in `dir/canvases`.
fn hub_in(dir: &Path, tuning: Tuning) -> Arc<Hub> {
	Arc::new(Hub::start_with(Some(dir.join("buffers")), tuning).expect("hub"))
}

/// Canvas `n`'s name.
fn canvas(n: u128) -> String {
	canvas_name(n)
}

/// Where `hub_in(dir)` keeps canvas `name`.
fn canvas_dir(dir: &Path, name: &str) -> PathBuf {
	dir.join("canvases")
		.join(super::canvas_id(name).expect("name"))
}

/// The records in `dir`'s `canvas.json` (assets without bytes).
fn stored(dir: &Path) -> serde_json::Value {
	serde_json::from_slice(&fs::read(dir.join("canvas.json")).expect("canvas.json")).expect("json")
}

/// Waits until `done` holds.
fn wait_for(what: &str, done: impl Fn() -> bool) {
	let start = Instant::now();
	while !done() {
		assert!(start.elapsed() < PATIENCE, "gave up waiting for {what}");
		thread::sleep(Duration::from_millis(5));
	}
}

/// A raw connection to a hub: what it hears.
fn raw(hub: &Hub, access: Access) -> (u64, Arc<Mutex<Vec<Reply>>>) {
	let heard = Arc::new(Mutex::new(Vec::new()));
	let sink = Arc::clone(&heard);
	let conn = hub.attach(access, Sink::Values(Arc::new(move |reply| sink.lock().push(reply))));
	(conn, heard)
}

/// Waits until `heard` holds `n` replies, and takes them.
fn take(heard: &Mutex<Vec<Reply>>, n: usize) -> Vec<Reply> {
	wait_for("replies", || heard.lock().len() >= n);
	std::mem::take(&mut *heard.lock())
}

#[test]
fn opening_creates_an_empty_canvas_on_disk() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(1);
	let w = Window::open(&hub, &name);
	assert_eq!(w.records, Records::default());
	assert!(
		w.heard(|e| matches!(e, CanvasEvent::Snapshot { seq: 0, replay, .. } if replay.is_empty()))
	);
	assert!(w.canvases.synced(w.doc));
	let stored = stored(&canvas_dir(dir.path(), &name));
	assert_eq!(stored["shapes"], serde_json::json!([]));
}

#[test]
fn a_bad_name_fails_without_touching_the_disk() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let mut canvases = Canvases::new();
	canvases.in_process(LOCAL, &hub);
	let doc = canvases.open(LOCAL, "canvas:../../etc");
	let events: Vec<CanvasEvent> = canvases.poll().collect();
	assert_eq!(events, [CanvasEvent::Failed { doc, error: Error::BadName }]);
	// The hub refuses one too.
	let (conn, heard) = raw(&hub, Access::Edit);
	hub.request(conn, Request::Open { id: 7, canvas: String::from("canvas:X"), client: 1 });
	assert_eq!(take(&heard, 1), [Reply::Failed {
		id:     7,
		canvas: String::from("canvas:X"),
		error:  Error::BadName,
	}]);
	assert!(!dir.path().join("canvases").exists());
}

#[test]
fn changes_are_sequenced_relayed_and_acknowledged() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(2);
	let (mut a, mut b) = (Window::open(&hub, &name), Window::open(&hub, &name));
	let mut ids = Ids::new(1);
	let (s1, s2, s3) = (shape(&mut ids, 1.0), shape(&mut ids, 2.0), shape(&mut ids, 3.0));
	let n1 = a.edit(put(&s1));
	let n2 = a.edit(put(&s2));
	// B moves s1 before hearing of it: whatever the hub sequences last wins.
	let mut moved = s1;
	moved.x = 50.0;
	let n3 = b.edit(Change { ops: vec![Op::Put(moved), Op::Put(s3)] });
	assert!(n1 < n2, "numbers count up per client");
	a.until(|w| w.acked(n1) && w.acked(n2) && w.heard(|e| matches!(e, CanvasEvent::Changed { .. })));
	b.until(|w| w.acked(n3) && w.records.shapes().len() == 3);
	a.until(|w| w.records == b.records);
	assert_eq!(a.records, b.records, "replicas converge");
	// Every window saw seq 1, 2, 3 once, as an ack or a change.
	let seqs = |w: &Window| {
		let mut seqs: Vec<u64> = w
			.heard
			.iter()
			.filter_map(|e| match e {
				CanvasEvent::Acked { seq, .. } | CanvasEvent::Changed { seq, .. } => Some(*seq),
				_ => None,
			})
			.collect();
		seqs.sort_unstable();
		seqs
	};
	assert_eq!(seqs(&a), [1, 2, 3]);
	assert_eq!(seqs(&b), [1, 2, 3]);
	// A window opening now gets the same records at seq 3.
	let c = Window::open(&hub, &name);
	assert_eq!(c.records, a.records);
	assert!(c.heard(|e| matches!(e, CanvasEvent::Snapshot { seq: 3, .. })));
}

#[test]
fn a_malformed_change_is_refused_and_changes_nothing() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(3);
	let mut w = Window::open(&hub, &name);
	let (conn, heard) = raw(&hub, Access::Edit);
	hub.request(conn, Request::Open { id: 1, canvas: name.clone(), client: 9 });
	assert!(matches!(&take(&heard, 1)[..], [Reply::Snapshot { seq: 0, .. }]));
	let garbage = Bytes::from_static(br#"{"ops":[{"put":{"id":"zz"}}]}"#);
	hub.request(conn, Request::Push { canvas: name.clone(), client: 9, number: 1, change: garbage });
	let replies = take(&heard, 1);
	assert!(
		matches!(&replies[..], [Reply::Refused { number: 1, error: Error::Malformed(_), .. }]),
		"{replies:?}"
	);
	// A viewer's change and one to a canvas it does not hold are refused
	// too.
	let (viewer, seen) = raw(&hub, Access::View);
	let good = Bytes::from(put(&shape(&mut Ids::new(2), 0.0)).to_json());
	hub.request(viewer, Request::Push { canvas: name, client: 8, number: 1, change: good.clone() });
	assert!(matches!(&take(&seen, 1)[..], [Reply::Refused { error: Error::ReadOnly, .. }]));
	hub.request(conn, Request::Push { canvas: canvas(99), client: 9, number: 2, change: good });
	assert!(matches!(&take(&heard, 1)[..], [Reply::Refused { error: Error::NotOpen, .. }]));
	// Nothing changed: the next change is seq 1.
	let n = w.edit(put(&shape(&mut Ids::new(3), 1.0)));
	w.until(|w| w.acked(n));
	assert!(w.heard(|e| matches!(e, CanvasEvent::Acked { seq: 1, .. })));
	assert!(!w.heard(|e| matches!(e, CanvasEvent::Changed { .. })));
}

#[test]
fn a_change_the_hub_cannot_read_notifies_once_until_it_takes_one() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let mut w = Window::open(&hub, &canvas(20));
	let mut ids = Ids::new(1);
	// A record the hub cannot read, as a newer build's shape is to an older
	// daemon's (it wrote a bracket, which that one knows no form for): a
	// coordinate JSON writes as null.
	let mut unreadable = shape(&mut ids, 0.0);
	unreadable.x = f64::NAN;
	let notices = |w: &Window| -> Vec<bool> {
		w.heard
			.iter()
			.filter_map(|e| match e {
				CanvasEvent::Refused { error: Error::Malformed(_), notify, .. } => Some(*notify),
				_ => None,
			})
			.collect()
	};
	w.edit(put(&unreadable));
	w.until(|w| notices(w).len() == 1 && w.canvases.synced(w.doc));
	assert_eq!(notices(&w), [true], "the first refusal tells the user");
	assert_eq!(w.records.shapes().len(), 0, "the resync drops the refused shape");
	// Placing it again on the same canvas: refused, but not told twice.
	w.edit(put(&unreadable));
	w.until(|w| notices(w).len() == 2 && w.canvases.synced(w.doc));
	assert_eq!(notices(&w), [true, false]);
	// Once the hub takes one of the canvas's changes, a refusal tells anew.
	let n = w.edit(put(&shape(&mut ids, 1.0)));
	w.until(|w| w.acked(n));
	w.edit(put(&unreadable));
	w.until(|w| notices(w).len() == 3 && w.canvases.synced(w.doc));
	assert_eq!(notices(&w), [true, false, true]);
	assert_eq!(w.records.shapes().len(), 1, "only the shape the hub took stays");
}

#[test]
fn a_change_sent_twice_applies_once() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(4);
	let (conn, heard) = raw(&hub, Access::Edit);
	hub.request(conn, Request::Open { id: 1, canvas: name.clone(), client: 5 });
	take(&heard, 1);
	let change = Bytes::from(put(&shape(&mut Ids::new(2), 0.0)).to_json());
	for _ in 0..2 {
		hub.request(conn, Request::Push {
			canvas: name.clone(),
			client: 5,
			number: 1,
			change: change.clone(),
		});
	}
	// Opening again under the same id answers with the client's progress.
	hub.request(conn, Request::Open { id: 1, canvas: name, client: 5 });
	let replies = take(&heard, 2);
	assert!(
		matches!(&replies[..], [Reply::Changed { seq: 1, number: 1, .. }, Reply::Snapshot {
			seq: 1,
			applied: 1,
			..
		},]),
		"{replies:?}"
	);
}

#[test]
fn canvases_persist_with_their_assets_and_drop_unshown_ones_on_load() {
	let dir = tempfile::tempdir().expect("temp dir");
	let name = canvas(5);
	let bytes: &[u8] = b"\x89PNG not really";
	let (shown, unshown) = (asset(bytes), asset(b"left behind"));
	let mut ids = Ids::new(3);
	let pic = image(&mut ids, shown.id);
	let records = {
		let hub = hub_in(dir.path(), SLOW);
		let mut w = Window::open(&hub, &name);
		let n = w.edit(Change {
			ops: vec![
				Op::PutAsset(shown.clone()),
				Op::PutAsset(unshown.clone()),
				Op::Put(pic),
				Op::Put(shape(&mut ids, 4.0)),
			],
		});
		w.until(|w| w.acked(n));
		w.records.clone()
		// The hub stops here and saves.
	};
	let at = canvas_dir(dir.path(), &name);
	let json = fs::read_to_string(at.join("canvas.json")).expect("canvas.json");
	assert!(!json.contains("bytes"), "no asset bytes in the records: {json}");
	let stored = stored(&at);
	assert_eq!(stored["shapes"].as_array().map(Vec::len), Some(2));
	assert_eq!(stored["assets"].as_array().map(Vec::len), Some(2));
	assert!(stored["assets"][0]["size"].as_u64().is_some(), "sizes listed");
	assert_eq!(stored["seq"], 1);
	let shown_file = at.join("assets").join(shown.id.to_string());
	let unshown_file = at.join("assets").join(unshown.id.to_string());
	assert_eq!(fs::read(&shown_file).expect("asset"), bytes);
	assert!(unshown_file.exists(), "assets go only when a canvas loads");
	// A stray file from a save that never finished.
	let stray = at.join("assets").join("0123");
	fs::write(&stray, b"x").expect("stray");

	let hub = hub_in(dir.path(), SLOW);
	let w = Window::open(&hub, &name);
	let mut expected = records;
	expected.apply(&Change::from(Op::RemoveAsset(unshown.id)));
	assert_eq!(w.records, expected);
	assert_eq!(w.records.asset(shown.id).map(|a| &a.bytes[..]), Some(bytes));
	assert!(w.heard(|e| matches!(e, CanvasEvent::Snapshot { seq: 1, .. })));
	assert!(!unshown_file.exists() && !stray.exists());
	assert!(shown_file.exists());
}

#[test]
fn a_bold_word_of_a_text_box_is_there_when_its_canvas_opens_again() {
	let dir = tempfile::tempdir().expect("temp dir");
	let name = canvas(6);
	let text = Text {
		text:     String::from("Submit the report by Friday"),
		w:        240.0,
		h:        24.0,
		style:    TextStyle::default(),
		bold:     BoldSpans::from(vec![[21, 27]]),
		autosize: true,
	};
	let boxed = Shape::new(Ids::new(4).mint(), ZIndex::first(), Kind::Text(text));
	{
		let hub = hub_in(dir.path(), SLOW);
		let mut w = Window::open(&hub, &name);
		let n = w.edit(put(&boxed));
		w.until(|w| w.acked(n));
		// The hub stops here and saves.
	}
	let hub = hub_in(dir.path(), SLOW);
	let w = Window::open(&hub, &name);
	assert_eq!(w.records.shape(boxed.id), Some(&boxed));
}

#[test]
fn a_canvas_saves_after_its_last_change_and_when_its_last_window_closes() {
	let dir = tempfile::tempdir().expect("temp dir");
	let autosave = Duration::from_millis(400);
	let hub = hub_in(dir.path(), Tuning { autosave, ..SLOW });
	let name = canvas(6);
	let at = canvas_dir(dir.path(), &name);
	let mut w = Window::open(&hub, &name);
	let mut ids = Ids::new(4);
	let n = w.edit(put(&shape(&mut ids, 1.0)));
	w.until(|w| w.acked(n));
	wait_for("the autosave", || stored(&at)["seq"] == 1);

	// A canvas whose window closes saves at once, whatever the delay.
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(7);
	let at = canvas_dir(dir.path(), &name);
	let mut w = Window::open(&hub, &name);
	let n = w.edit(put(&shape(&mut ids, 2.0)));
	w.until(|w| w.acked(n));
	assert_eq!(stored(&at)["seq"], 0);
	w.canvases.close(w.doc);
	wait_for("the save on close", || stored(&at)["seq"] == 1);

	// A flush saves what changed and returns once it is on disk.
	let name = canvas(8);
	let at = canvas_dir(dir.path(), &name);
	let mut w = Window::open(&hub, &name);
	let n = w.edit(put(&shape(&mut ids, 3.0)));
	w.until(|w| w.acked(n));
	w.canvases.flush();
	assert_eq!(stored(&at)["seq"], 1);
}

#[test]
fn a_flush_says_when_changes_did_not_reach_the_disk() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(13);
	let at = canvas_dir(dir.path(), &name);
	let mut w = Window::open(&hub, &name);
	let mut ids = Ids::new(8);
	let n = w.edit(put(&shape(&mut ids, 1.0)));
	w.until(|w| w.acked(n));
	// The canvas's directory cannot take its assets any more (a file where
	// the directory was: unwritable whoever runs the test).
	fs::remove_dir_all(at.join("assets")).expect("assets dir");
	fs::write(at.join("assets"), b"in the way").expect("blocker");
	assert_eq!(hub.flush(), Err(FlushError::Failed(vec![name.clone()])));
	assert_eq!(stored(&at)["seq"], 0, "nothing saved");
	// Writable again: the next flush saves it and says so.
	fs::remove_file(at.join("assets")).expect("blocker");
	assert_eq!(hub.flush(), Ok(()));
	assert_eq!(stored(&at)["seq"], 1);
	assert_eq!(hub.flush(), Ok(()), "nothing to save");
	drop(w);
	drop(hub);

	// A flush the disk does not finish in time says so too.
	let flush_wait = Duration::from_millis(100);
	let hub = hub_in(dir.path(), Tuning { flush_wait, ..SLOW });
	let mut w = Window::open(&hub, &name);
	let n = w.edit(put(&shape(&mut ids, 2.0)));
	w.until(|w| w.acked(n));
	let (release, held) = hub.hold_disk();
	held.recv().expect("held");
	assert_eq!(hub.flush(), Err(FlushError::Timeout(flush_wait)));
	drop(release);
	// The saves go on: once the disk caught up, a flush says so (each try
	// gets the short wait; a loaded machine may need several).
	wait_for("a flush within the wait", || hub.flush() == Ok(()));
	assert_eq!(stored(&at)["seq"], 2);
}

#[test]
fn closing_right_after_a_change_keeps_it() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(9);
	let mut w = Window::open(&hub, &name);
	w.edit(put(&shape(&mut Ids::new(5), 1.0)));
	w.canvases.close(w.doc);
	let doc = w.canvases.open(LOCAL, &name);
	w.doc = doc;
	w.until(|w| w.heard(|e| matches!(e, CanvasEvent::Snapshot { doc: d, .. } if *d == doc)));
	assert_eq!(w.records.shapes().len(), 1);
	assert!(!w.heard(|e| matches!(e, CanvasEvent::Acked { .. })), "a closed document tells nothing");
}

#[test]
fn a_window_back_from_a_dropped_link_resyncs_and_replays_its_changes() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(10);
	let (mut a, mut b) = (Window::open(&hub, &name), Window::open(&hub, &name));
	let mut ids = Ids::new(6);
	let s1 = shape(&mut ids, 1.0);
	a.canvases.disconnect(LOCAL);
	let offline = a.edit(put(&s1));
	assert_eq!(a.canvases.unacked(a.doc).count(), 1);
	// Meanwhile B changes the canvas.
	let s2 = shape(&mut ids, 2.0);
	let nb = b.edit(put(&s2));
	b.until(|w| w.acked(nb));
	a.canvases.in_process(LOCAL, &hub);
	a.until(|w| w.acked(offline));
	let resync = a
		.heard
		.iter()
		.find_map(|e| match e {
			CanvasEvent::Snapshot { first: false, replay, seq, .. } => Some((replay.clone(), *seq)),
			_ => None,
		})
		.expect("a resync");
	assert_eq!(resync, (vec![put(&s1)], 1), "the hub's records, then the offline change");
	b.until(|w| w.records.shape(s1.id).is_some());
	assert_eq!(a.records, b.records);
	assert!(a.canvases.synced(a.doc));
}

#[test]
fn deleting_a_canvas_removes_it_and_fails_its_other_windows() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(11);
	let (mut a, mut b) = (Window::open(&hub, &name), Window::open(&hub, &name));
	let n = a.edit(put(&shape(&mut Ids::new(7), 1.0)));
	a.until(|w| w.acked(n));
	let at = canvas_dir(dir.path(), &name);
	assert!(at.exists());
	a.canvases.delete(LOCAL, &name);
	let doc = b.doc;
	b.until(|w| w.heard(|e| *e == CanvasEvent::Failed { doc, error: Error::Deleted }));
	assert_eq!(b.canvases.push(doc, &Change::default()), None, "the document is gone");
	wait_for("the canvas's directory to go", || !at.exists());
	// Opening it again makes a new, empty canvas.
	let c = Window::open(&hub, &name);
	assert_eq!(c.records, Records::default());

	// A deletion made while the link is down goes when it is back.
	let name = canvas(12);
	let mut w = Window::open(&hub, &name);
	w.canvases.close(w.doc);
	let at = canvas_dir(dir.path(), &name);
	w.canvases.disconnect(LOCAL);
	w.canvases.delete(LOCAL, &name);
	thread::sleep(Duration::from_millis(50));
	assert!(at.exists(), "nothing reached the hub while away");
	w.canvases.in_process(LOCAL, &hub);
	wait_for("the deferred deletion", || !at.exists());
}

#[test]
fn two_documents_of_a_window_on_one_canvas_replay_every_change() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), SLOW);
	let name = canvas(14);
	let mut w = Window::open(&hub, &name);
	let (a, b) = (w.doc, w.canvases.open(LOCAL, &name));
	w.until(|w| w.heard(|e| matches!(e, CanvasEvent::Snapshot { doc, .. } if *doc == b)));
	// Offline, the documents take turns: A's changes come either side of
	// B's.
	w.canvases.disconnect(LOCAL);
	let mut ids = Ids::new(9);
	let shapes = [shape(&mut ids, 1.0), shape(&mut ids, 2.0), shape(&mut ids, 3.0)];
	for (doc, s) in [a, b, a].into_iter().zip(&shapes) {
		w.canvases.push(doc, &put(s)).expect("open");
	}
	w.canvases.in_process(LOCAL, &hub);
	w.until(|w| w.canvases.synced(a) && w.canvases.synced(b));
	let fresh = Window::open(&hub, &name);
	for s in &shapes {
		assert!(fresh.records.shape(s.id).is_some(), "the hub holds {:?}", s.id);
	}
}

#[test]
fn an_orphan_opened_before_its_deletion_runs_survives() {
	let dir = tempfile::tempdir().expect("temp dir");
	let (early, late) = (canvas(24), canvas(25));
	let mut ids = Ids::new(10);
	let s = shape(&mut ids, 1.0);
	{
		let hub = hub_in(dir.path(), SLOW);
		for name in [&early, &late] {
			let mut w = Window::open(&hub, name);
			let n = w.edit(put(&s));
			w.until(|w| w.acked(n));
		}
	}
	for name in [&early, &late] {
		fs::File::options()
			.write(true)
			.open(canvas_dir(dir.path(), name).join("canvas.json"))
			.expect("canvas.json")
			.set_modified(SystemTime::now() - Duration::from_secs(7200))
			.expect("set mtime");
	}
	// Opens the canvas on a raw connection: the shapes it loaded.
	let open = |hub: &Hub, name: &str| {
		let (conn, heard) = raw(hub, Access::Edit);
		hub.request(conn, Request::Open { id: 1, canvas: name.to_owned(), client: 1 });
		match &take(&heard, 1)[..] {
			[Reply::Snapshot { snapshot, .. }] => {
				Records::from(stencil_canvas::model::Snapshot::from_json(snapshot).expect("json"))
					.shapes()
					.len()
			},
			other => panic!("a snapshot: {other:?}"),
		}
	};

	// Opened after the reconcile was asked for, before the worker looked.
	let hub = hub_in(dir.path(), SLOW);
	let (release, _) = hub.hold_disk();
	hub.reconcile(vec![super::canvas_id(&late).expect("id").to_owned()]);
	let (conn, heard) = raw(&hub, Access::Edit);
	hub.request(conn, Request::Open { id: 1, canvas: early.clone(), client: 1 });
	drop(release);
	let replies = take(&heard, 1);
	assert!(matches!(&replies[..], [Reply::Snapshot { seq: 1, .. }]), "{replies:?}");
	drop(hub);
	assert!(canvas_dir(dir.path(), &early).exists());

	// Opened after the worker found it, before it deleted it.
	let hub = hub_in(dir.path(), SLOW);
	let (first, _) = hub.hold_disk();
	hub.reconcile(vec![super::canvas_id(&early).expect("id").to_owned()]);
	let (second, held) = hub.hold_disk();
	drop(first);
	// The worker is past the search: the hub has its finding.
	held.recv().expect("held");
	let (conn, heard) = raw(&hub, Access::Edit);
	hub.request(conn, Request::Open { id: 1, canvas: late.clone(), client: 1 });
	// The hub answers a bad name at once: it has taken the open too.
	hub.request(conn, Request::Open { id: 2, canvas: String::from("canvas:"), client: 1 });
	assert!(matches!(&take(&heard, 1)[..], [Reply::Failed { error: Error::BadName, .. }]));
	drop(second);
	let replies = take(&heard, 1);
	assert!(matches!(&replies[..], [Reply::Snapshot { seq: 1, .. }]), "{replies:?}");
	drop(hub);
	assert!(canvas_dir(dir.path(), &late).exists());
	let hub = hub_in(dir.path(), SLOW);
	assert_eq!(open(&hub, &late), 1, "its records are still there");
}

#[test]
fn a_snapshot_too_large_for_a_frame_comes_in_pieces() {
	let dir = tempfile::tempdir().expect("temp dir");
	let hub = hub_in(dir.path(), Tuning { piece: 256, ..SLOW });
	let name = canvas(15);
	let mut w = Window::open(&hub, &name);
	let mut ids = Ids::new(11);
	let pixels: Vec<u8> = (0..2000u32).map(|n| n as u8).collect();
	let pic = asset(&pixels);
	let n =
		w.edit(Change { ops: vec![Op::PutAsset(pic.clone()), Op::Put(image(&mut ids, pic.id))] });
	w.until(|w| w.acked(n));
	// A daemon connection opens it.
	let (tx, frames) = Budget::default().channel();
	hub.join(1, Access::Edit, Sink::Frames(tx));
	hub.request(1, Request::Open { id: 7, canvas: name.clone(), client: 2 });
	let mut assembler = Assembler::default();
	let mut pieces = 0;
	let reply = loop {
		let frame = frames.recv_timeout(PATIENCE).expect("a frame").into_bytes();
		assert!(frame.len() <= 256 + 128, "a frame of {} bytes", frame.len());
		let Ok(DaemonReply::Canvas(reply)) = DaemonReply::decode(frame.slice(4..)) else {
			panic!("a canvas reply");
		};
		pieces += 1;
		if let Some(reply) = assembler.take(reply) {
			break reply;
		}
	};
	assert!(pieces > 1, "in pieces");
	let Reply::Snapshot { id: 7, seq: 1, snapshot, .. } = &reply else {
		panic!("the snapshot: {reply:?}");
	};
	let records = Records::from(stencil_canvas::model::Snapshot::from_json(snapshot).expect("json"));
	assert_eq!(records, w.records);
	assert_eq!(records.asset(pic.id).map(|a| &a.bytes[..]), Some(&pixels[..]));
	// An in-process window gets it whole.
	let c = Window::open(&hub, &name);
	assert_eq!(c.records, w.records);
	hub.leave(1);
}

#[test]
fn orphaned_canvases_go_once_when_old_enough() {
	let dir = tempfile::tempdir().expect("temp dir");
	let (named, orphan, young, open) = (canvas(20), canvas(21), canvas(22), canvas(23));
	{
		let hub = hub_in(dir.path(), SLOW);
		for name in [&named, &orphan, &young] {
			let mut w = Window::open(&hub, name);
			w.canvases.close(w.doc);
		}
	}
	let age = |name: &str, ago: u64| {
		let file = fs::File::options()
			.write(true)
			.open(canvas_dir(dir.path(), name).join("canvas.json"))
			.expect("canvas.json");
		file
			.set_modified(SystemTime::now() - Duration::from_secs(ago))
			.expect("set mtime");
	};
	age(&named, 7200);
	age(&orphan, 7200);
	let hub = hub_in(dir.path(), SLOW);
	// Open, and old, but shown.
	let w = Window::open(&hub, &open);
	age(&open, 7200);
	let structure = format!(r#"{{"panes":[{{"canvas":"{named}"}}]}}"#);
	hub.reconcile(super::canvas_ids_in(&structure));
	wait_for("the orphan to go", || !canvas_dir(dir.path(), &orphan).exists());
	for kept in [&named, &young, &open] {
		assert!(canvas_dir(dir.path(), kept).exists(), "{kept} stays");
	}
	// Only the first structure counts.
	age(&young, 7200);
	hub.reconcile(Vec::new());
	thread::sleep(Duration::from_millis(100));
	assert!(canvas_dir(dir.path(), &young).exists());
	drop(w);
}

#[test]
fn an_unreadable_canvas_fails_and_is_left_alone() {
	let dir = tempfile::tempdir().expect("temp dir");
	let name = canvas(30);
	let at = canvas_dir(dir.path(), &name);
	fs::create_dir_all(&at).expect("dir");
	let newer = br#"{"format": 999, "shapes": []}"#;
	fs::write(at.join("canvas.json"), newer).expect("write");
	let hub = hub_in(dir.path(), SLOW);
	let mut canvases = Canvases::new();
	canvases.in_process(LOCAL, &hub);
	let doc = canvases.open(LOCAL, &name);
	let start = Instant::now();
	let event = loop {
		if let Some(event) = canvases.poll().next() {
			break event;
		}
		assert!(start.elapsed() < PATIENCE);
		thread::sleep(Duration::from_millis(2));
	};
	assert!(
		matches!(event, CanvasEvent::Failed { doc: d, error: Error::Unreadable(_) } if d == doc)
	);
	drop(canvases);
	drop(hub);
	assert_eq!(fs::read(at.join("canvas.json")).expect("still there"), newer);
}
