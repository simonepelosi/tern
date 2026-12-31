//! The hub and its windows end to end: in-process hubs, windows as
//! [`Files`] with replicas built from what they hear, real files in a
//! temporary directory.

use std::{
	path::{Path, PathBuf},
	sync::Arc,
	thread,
	time::{Duration, Instant},
};

use stencil_textbuf::{Bias, ChangeSet, Rope};

use super::{
	client::{FileEvent, Files, Origin},
	hub::{Access, Hub, Sink, WATCH_SETTLE},
	wire::{DiskChange, Error, Reply, Request},
};
use crate::session::{
	file::FileRef,
	hosts::{HostId, LOCAL},
};

/// How long a test waits for the hub.
const PATIENCE: Duration = Duration::from_secs(10);

/// A window: its files link and the replica of one document.
struct Window {
	/// The link.
	files:  Files,
	/// The document.
	doc:    u64,
	/// The replica.
	rope:   Rope,
	/// Its text is complete.
	loaded: bool,
	/// Everything heard, in order.
	heard:  Vec<FileEvent>,
	/// Unsaved text to put back over a file read again.
	mine:   Option<Rope>,
}

impl Window {
	/// A window on `hub` opening `path`.
	fn open(hub: &Arc<Hub>, path: &Path) -> Self {
		let mut files = Files::new();
		files.in_process(LOCAL, hub);
		let doc = files.open(&FileRef::local(path), true);
		let mut window =
			Self { files, doc, rope: Rope::new(), loaded: false, heard: Vec::new(), mine: None };
		window.until(|w| w.loaded);
		window
	}

	/// Applies what arrived to the replica.
	fn drive(&mut self) {
		let events: Vec<FileEvent> = self.files.poll().collect();
		for event in events {
			match &event {
				FileEvent::Chunk { offset, text, .. } => {
					let _ = self.rope.split_off(*offset);
					self.rope.append(text.clone());
				},
				FileEvent::Reopened { doc, dirty, .. } => {
					self.files.keep(*doc, self.rope.snapshot());
					if *dirty && !self.files.keeps(*doc) {
						self.mine = Some(self.rope.snapshot());
					}
				},
				FileEvent::Loaded { doc } => {
					self.loaded = true;
					if let Some(mine) = self.mine.take() {
						let changes = super::diff::line_changes(&self.rope, &mine);
						changes.apply(&mut self.rope);
						self.files.edit(*doc, &changes);
					}
					self.files.settled(*doc, true);
				},
				FileEvent::Edited { changes, ack: false, .. } => changes.apply(&mut self.rope),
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

	/// Types `text` at `at`, as the view would: the replica first.
	fn type_at(&mut self, at: usize, text: &str) {
		let changes = ChangeSet::insert(self.rope.len(), at, text);
		changes.apply(&mut self.rope);
		self.files.edit(self.doc, &changes);
	}

	/// The replica's text.
	fn text(&self) -> String {
		self.rope.chunks().collect()
	}

	/// Whether it heard an event `matches` accepts.
	fn heard(&self, matches: impl Fn(&FileEvent) -> bool) -> bool {
		self.heard.iter().any(matches)
	}
}

/// A file named `name` holding `text` in a new temporary directory.
fn fixture(name: &str, text: &str) -> (tempfile::TempDir, PathBuf) {
	let dir = tempfile::tempdir().expect("temp dir");
	let path = dir.path().join(name);
	std::fs::write(&path, text).expect("write fixture");
	let path = path.canonicalize().expect("canonical");
	(dir, path)
}

/// A hub without journals.
fn hub() -> Arc<Hub> {
	Arc::new(Hub::start(None).expect("hub"))
}

#[test]
fn concurrent_edits_from_two_windows_converge() {
	let (_dir, path) = fixture("a.txt", "hello\nworld\n");
	let hub = hub();
	let (mut a, mut b) = (Window::open(&hub, &path), Window::open(&hub, &path));
	// Both type before hearing of the other's change.
	for i in 0..20 {
		a.type_at(0, &format!("a{i} "));
		b.type_at(b.rope.len(), &format!("b{i}\n"));
		let middle = a.rope.floor_char(a.rope.len() / 2);
		a.type_at(middle, "·");
	}
	let start = Instant::now();
	while (a.text(), a.files.dirty(a.doc)) != (b.text(), b.files.dirty(b.doc)) {
		a.drive();
		b.drive();
		assert!(start.elapsed() < PATIENCE, "diverged:\n{}\n---\n{}", a.text(), b.text());
		thread::sleep(Duration::from_millis(2));
	}
	assert!(a.text().starts_with("a19 "), "{}", a.text());
	assert!(a.text().ends_with("b19\n"), "{}", a.text());
	assert_eq!(a.text().matches('·').count(), 20);
	// The hub holds the same text: a third window opening now sees it.
	let c = Window::open(&hub, &path);
	assert_eq!(c.text(), a.text());
}

#[test]
fn save_writes_the_acknowledged_text_and_every_window_turns_clean() {
	let (_dir, path) = fixture("s.txt", "one\ntwo\n");
	let hub = hub();
	let (mut a, mut b) = (Window::open(&hub, &path), Window::open(&hub, &path));
	a.type_at(4, "one and a half\n");
	a.files.save(a.doc, None, None);
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { clean: true, .. })));
	assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\none and a half\ntwo\n");
	b.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	assert_eq!(b.text(), a.text());
	assert!(!a.files.dirty(a.doc) && !b.files.dirty(b.doc));
	// The save's own write is not taken for an outside change.
	thread::sleep(WATCH_SETTLE + Duration::from_millis(300));
	a.drive();
	assert!(!a.heard(|e| matches!(e, FileEvent::Changed { .. })), "{:?}", a.heard);
}

#[test]
fn a_clean_buffer_follows_the_disk_as_an_edit_that_keeps_carets_on_their_text() {
	let (_dir, path) = fixture("r.txt", "alpha\nbeta\ngamma\ndelta\n");
	let hub = hub();
	let mut a = Window::open(&hub, &path);
	// A caret at the start of "gamma".
	let caret = a.text().find("gamma").unwrap();
	std::fs::write(&path, "alpha\nBETA, longer\nbeta\ngamma\ndelta\nepsilon\n").unwrap();
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Changed { kind: DiskChange::Reloaded, .. })));
	let changes = a
		.heard
		.iter()
		.find_map(|e| match e {
			FileEvent::Edited { changes, origin: Origin::Disk, .. } => Some(changes.clone()),
			_ => None,
		})
		.expect("a reload edit");
	assert_eq!(a.text(), "alpha\nBETA, longer\nbeta\ngamma\ndelta\nepsilon\n");
	let moved = changes.map(caret, Bias::After);
	assert_eq!(&a.text()[moved..moved + 5], "gamma");
	assert!(!a.files.dirty(a.doc));
}

/// How many times `window` heard its file changed on disk as `kind`.
fn disk_changes(window: &Window, kind: DiskChange) -> usize {
	window
		.heard
		.iter()
		.filter(|e| matches!(e, FileEvent::Changed { kind: k, .. } if *k == kind))
		.count()
}

#[test]
fn a_dirty_buffer_hears_of_a_file_written_in_steps_once() {
	let (_dir, path) = fixture("steps.txt", "x\n");
	let hub = hub();
	let mut a = Window::open(&hub, &path);
	a.type_at(0, "mine ");
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	for step in 1..=5 {
		std::fs::write(&path, format!("theirs {step}\n")).unwrap();
		thread::sleep(Duration::from_millis(100));
	}
	a.until(|w| disk_changes(w, DiskChange::Modified) == 1);
	thread::sleep(WATCH_SETTLE + Duration::from_millis(300));
	a.drive();
	assert_eq!(disk_changes(&a, DiskChange::Modified), 1, "{:?}", a.heard);
	assert_eq!(a.text(), "mine x\n");
}

#[test]
fn a_dirty_buffer_reports_the_outside_change_instead_of_following_it() {
	let (_dir, path) = fixture("c.txt", "x\n");
	let hub = hub();
	let mut a = Window::open(&hub, &path);
	a.type_at(0, "mine ");
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	std::fs::write(&path, "theirs\n").unwrap();
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Changed { kind: DiskChange::Modified, .. })));
	assert_eq!(a.text(), "mine x\n");
	// Saving now asks first; with the user's word it overwrites.
	a.files.save(a.doc, None, None);
	a.until(|w| w.heard(|e| matches!(e, FileEvent::SaveFailed { .. })));
	let over = a.heard.iter().find_map(|e| match e {
		FileEvent::SaveFailed { failure: super::wire::SaveFailure::Changed(disk), .. } => {
			Some(disk.hash)
		},
		_ => None,
	});
	a.files.save(a.doc, None, over);
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine x\n");
}

/// How many acknowledgements of its own changes `window` heard.
fn acks(window: &Window) -> usize {
	window
		.heard
		.iter()
		.filter(|e| matches!(e, FileEvent::Edited { ack: true, .. }))
		.count()
}

#[test]
fn a_file_written_with_the_dirty_buffers_own_text_is_no_conflict() {
	let (_dir, path) = fixture("same.txt", "x\n");
	let hub = hub();
	let mut a = Window::open(&hub, &path);
	a.type_at(0, "mine ");
	a.until(|w| acks(w) == 1);
	std::fs::write(&path, "mine x\n").unwrap();
	a.until(|w| !w.files.dirty(w.doc));
	assert_eq!(disk_changes(&a, DiskChange::Modified), 0, "{:?}", a.heard);
	// A save running into the same is no conflict either.
	a.type_at(0, "more ");
	a.until(|w| acks(w) == 2);
	std::fs::write(&path, "more mine x\n").unwrap();
	a.files.save(a.doc, None, None);
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	assert!(!a.heard(|e| matches!(e, FileEvent::SaveFailed { .. })), "{:?}", a.heard);
	assert_eq!(std::fs::read_to_string(&path).unwrap(), "more mine x\n");
}

#[test]
fn a_buffer_whose_edits_were_undone_follows_the_disk() {
	let (_dir, path) = fixture("undone.txt", "x\n");
	let hub = hub();
	let (mut a, mut b) = (Window::open(&hub, &path), Window::open(&hub, &path));
	a.type_at(0, "mine ");
	a.files.save(a.doc, None, None);
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	b.until(|w| w.text() == "mine x\n" && !w.files.dirty(w.doc));

	for (text, dirty) in [("y", true), ("x", false)] {
		let edit = ChangeSet::replace(a.rope.len(), 5..6, text);
		edit.apply(&mut a.rope);
		a.files.edit(a.doc, &edit);
		a.until(|w| w.files.dirty(w.doc) == dirty);
		b.until(|w| w.rope == a.rope && w.files.dirty(w.doc) == dirty);
	}
	std::fs::write(&path, "theirs\n").unwrap();
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Changed { kind: DiskChange::Reloaded, .. })));
	assert_eq!(disk_changes(&a, DiskChange::Modified), 0, "{:?}", a.heard);
	assert_eq!(a.text(), "theirs\n");
	assert!(!a.files.dirty(a.doc));
}

#[test]
fn a_window_that_was_away_catches_up_and_resends_what_it_typed() {
	let (_dir, path) = fixture("w.txt", "base\n");
	let hub = hub();
	let (mut a, mut b) = (Window::open(&hub, &path), Window::open(&hub, &path));
	a.files.disconnect(LOCAL);
	a.type_at(0, "offline ");
	b.type_at(5, "online ");
	b.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	a.files.in_process(LOCAL, &hub);
	let start = Instant::now();
	while (a.text(), a.files.dirty(a.doc)) != (b.text(), b.files.dirty(b.doc)) {
		a.drive();
		b.drive();
		assert!(start.elapsed() < PATIENCE, "diverged:\n{}\n---\n{}", a.text(), b.text());
		thread::sleep(Duration::from_millis(2));
	}
	assert_eq!(a.text(), "offline base\nonline ");
	assert!(!a.heard(|e| matches!(e, FileEvent::Reopened { .. })));
}

/// Unsaved text discarded while a restarted hub is still asked for the file:
/// it does not come back with the journal.
#[test]
fn text_discarded_as_its_hub_restarts_stays_discarded() {
	let (dir, path) = fixture("w.txt", "saved\n");
	let old = hub_in(dir.path());
	let mut w = Window::open(&old, &path);
	w.type_at(0, "typed ");
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	w.files.disconnect(LOCAL);
	drop(old);
	let hub = hub_in(dir.path());
	w.files.in_process(LOCAL, &hub);
	w.files.revert(w.doc);
	w.files.close(w.doc);
	w.heard.clear();
	// Once the hub answered, it has heard of the discard and the close.
	let start = Instant::now();
	while !w.heard(|e| matches!(e, FileEvent::Loaded { .. })) && start.elapsed() < PATIENCE {
		w.drive();
		thread::sleep(Duration::from_millis(2));
	}
	assert_eq!(Window::open(&hub, &path).text(), "saved\n");
}

/// The path `w` was last told its file has.
fn told(w: &Window) -> Option<&Path> {
	w.heard.iter().rev().find_map(|e| match e {
		FileEvent::Moved { to, .. } => Some(Path::new(to)),
		_ => None,
	})
}

/// Whether `w` was told its file is named `name` now.
fn is_named(w: &Window, name: &str) -> bool {
	told(w).is_some_and(|path| path.file_name() == Some(name.as_ref()))
}

/// Renames `from` to `to` on disk and has `w`, the window that did it, say so.
fn rename(w: &mut Window, from: &Path, to: &Path) {
	std::fs::rename(from, to).expect("rename");
	w.files.moved(&FileRef::local(from), &FileRef::local(to));
}

/// Saves `w`'s text and waits for it.
fn save(w: &mut Window) {
	w.heard.clear();
	w.files.save(w.doc, None, None);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
}

#[test]
fn a_renamed_files_unsaved_text_saves_at_its_new_path_in_every_window() {
	let (dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub_in(dir.path());
	let (mut a, mut b) = (Window::open(&hub, &old), Window::open(&hub, &old));
	// A window that renames a file need not show it.
	let mut other = Window::open(&hub, Path::new("note:0a1b2c"));
	a.type_at(0, "unsaved ");
	until_all_show(&mut [&mut a, &mut b], "unsaved text\n");
	hub.flush().unwrap();
	rename(&mut other, &old, &new);
	for w in [&mut a, &mut b] {
		w.until(|w| is_named(w, "new.txt"));
		assert!(!w.heard(|e| matches!(e, FileEvent::Reopened { .. })), "the same buffer");
		assert!(w.files.dirty(w.doc));
	}
	hub.flush().unwrap();
	// What a hub started now would find is the new path's journal.
	let restarted = hub_in(dir.path());
	assert_eq!(Window::open(&restarted, &new).text(), "unsaved text\n");
	save(&mut b);
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "unsaved text\n");
	assert!(!old.exists(), "the old name came back");
}

/// A save that ran across the rename wrote the old name again: its text goes
/// to the new one, and the old one goes.
#[test]
fn a_save_that_ran_across_a_rename_lands_at_the_new_path() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	w.type_at(0, "saved ");
	std::fs::rename(&old, &new).unwrap();
	save(&mut w);
	assert!(old.exists(), "the save wrote the name it knew");
	w.files.moved(&FileRef::local(&old), &FileRef::local(&new));
	w.until(|w| is_named(w, "new.txt"));
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "saved text\n");
	assert!(!old.exists(), "the old name stayed");
	assert!(!w.files.dirty(w.doc));
	w.type_at(0, "again ");
	save(&mut w);
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "again saved text\n");
	assert!(!old.exists());
}

/// Another program wrote the renamed file before a crossing save could reach
/// it: both texts stay where they are, and the window is told.
#[test]
fn a_crossing_save_leaves_a_file_changed_since_alone() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	w.type_at(0, "saved ");
	std::fs::rename(&old, &new).unwrap();
	std::fs::write(&new, "someone else's\n").unwrap();
	save(&mut w);
	w.files.moved(&FileRef::local(&old), &FileRef::local(&new));
	w.until(|w| w.heard(in_conflict));
	assert!(w.heard(|e| matches!(e, FileEvent::SaveFailed { .. })));
	assert!(w.files.dirty(w.doc));
	assert_eq!(w.text(), "saved text\n");
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "someone else's\n");
	assert_eq!(std::fs::read_to_string(&old).unwrap(), "saved text\n");
}

/// A rename told again, to the hub that took it or to another, touches no
/// file that has the old name since; nor does opening one by that name open
/// the renamed file.
#[test]
fn a_rename_told_again_leaves_a_new_file_by_the_old_name_alone() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	rename(&mut w, &old, &new);
	w.until(|w| is_named(w, "new.txt"));
	let mut fresh = Window::open(&hub, &old);
	assert_eq!(fresh.text(), "", "a new file");
	fresh.type_at(0, "text\n");
	save(&mut fresh);
	fresh.type_at(0, "other ");
	save(&mut fresh);
	let (tx, rx) = flume::unbounded();
	let sink = Sink::Values(Arc::new(move |reply| {
		let _ = tx.send(reply);
	}));
	let conn = hub.attach(Access::Edit, sink);
	for (id, key) in [(1, 7), (2, 7), (3, 8)] {
		hub.request(conn, Request::Moved {
			id,
			key,
			fresh: false,
			from: old.to_string_lossy().into_owned(),
			to: new.to_string_lossy().into_owned(),
		});
		assert_eq!(rx.recv_timeout(PATIENCE), Ok(Reply::Moved { id }));
	}
	save(&mut fresh);
	assert_eq!(std::fs::read_to_string(&old).unwrap(), "other text\n");
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "text\n");
}

/// A save asked behind a rename under way, then the last close: it is still
/// written.
#[test]
fn a_save_behind_a_rename_outlives_the_close() {
	let (_dir, path) = fixture("a.txt", "text\n");
	let beside = path.with_file_name("beside.txt");
	std::fs::write(&beside, "").unwrap();
	let hub = hub();
	let mut w = Window::open(&hub, &path);
	w.type_at(0, "saved ");
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	rename(&mut w, &beside, &path.with_file_name("moved.txt"));
	w.files.save(w.doc, None, None);
	w.files.close(w.doc);
	let start = Instant::now();
	while std::fs::read_to_string(&path).unwrap() != "saved text\n" {
		assert!(start.elapsed() < PATIENCE, "the save was dropped");
		thread::sleep(Duration::from_millis(2));
	}
}

/// A rename while the first open is under way: the window ends up with the
/// renamed file, not a new one by the old name.
#[test]
fn a_rename_during_the_first_open_opens_the_renamed_file() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	let doc = files.open(&FileRef::local(&old), true);
	let mut w =
		Window { files, doc, rope: Rope::new(), loaded: false, heard: Vec::new(), mine: None };
	rename(&mut w, &old, &new);
	w.until(|w| w.loaded && w.text() == "text\n");
	w.type_at(0, "typed ");
	save(&mut w);
	let start = Instant::now();
	while old.exists() || std::fs::read_to_string(&new).unwrap() != "typed text\n" {
		w.drive();
		assert!(start.elapsed() < PATIENCE, "saved elsewhere");
		thread::sleep(Duration::from_millis(2));
	}
}

/// A key pressed in a buffer that gives way, on its way as the hub decides:
/// told first, the hub has that text go on beside the renamed file, else the
/// window learns that only it has it. A buffer of the copy's name stays.
#[test]
fn a_key_pressed_as_a_buffer_gives_way_is_kept() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	w.type_at(0, "unsaved ");
	let taken = old.with_file_name("new copy.txt");
	let mut copy = Window::open(&hub, &taken);
	copy.type_at(0, "not saved");
	copy.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	std::fs::rename(&old, &new).unwrap();
	let mut early = Window::open(&hub, &new);
	w.files.moved(&FileRef::local(&old), &FileRef::local(&new));
	early.type_at(0, "typed ");
	early.until(|w| {
		is_named(w, "new copy 2.txt")
			|| w.heard(|e| {
				matches!(e, FileEvent::Changed { kind: DiskChange::Binary, clean: false, .. })
			})
	});
	assert_eq!(early.text(), "typed text\n");
	assert_eq!(Window::open(&hub, &taken).text(), "not saved");
	assert_eq!(Window::open(&hub, &new).text(), "unsaved text\n");
}

/// Told late, with another file at the old name by then: the buffer is known
/// by its own file, and saves never go to the other one.
#[cfg(unix)]
#[test]
fn a_rename_told_late_leaves_the_file_at_the_old_name_alone() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	w.type_at(0, "unsaved ");
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	w.files.disconnect(LOCAL);
	rename(&mut w, &old, &new);
	std::fs::write(&old, "text\n").unwrap();
	w.files.in_process(LOCAL, &hub);
	w.until(|w| is_named(w, "new.txt"));
	save(&mut w);
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "unsaved text\n");
	assert_eq!(std::fs::read_to_string(&old).unwrap(), "text\n");
}

/// Told late, the hub having followed the file that came to the old name: a
/// clean buffer goes back to its own file, a dirty one keeps its text, in
/// conflict there, and neither is written to the other file.
#[test]
fn a_buffer_that_followed_a_replacement_goes_back_to_its_file() {
	for typed in ["", "typed "] {
		let (_dir, old) = fixture("old.txt", "text\n");
		let new = old.with_file_name("new.txt");
		let hub = hub();
		let mut w = Window::open(&hub, &old);
		let mut b = Window::open(&hub, &old);
		w.files.disconnect(LOCAL);
		rename(&mut w, &old, &new);
		std::fs::write(&old, "a replacement\n").unwrap();
		b.until(|b| b.text() == "a replacement\n");
		if !typed.is_empty() {
			b.type_at(0, typed);
			b.until(|b| b.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
		}
		w.files.in_process(LOCAL, &hub);
		b.until(|b| is_named(b, "new.txt"));
		if typed.is_empty() {
			b.until(|b| b.text() == "text\n");
			assert!(!b.files.dirty(b.doc));
		} else {
			b.until(|b| b.heard(in_conflict));
			assert_eq!(b.text(), "typed a replacement\n");
			assert!(b.files.dirty(b.doc));
		}
		assert_eq!(std::fs::read_to_string(&new).unwrap(), "text\n");
		assert_eq!(std::fs::read_to_string(&old).unwrap(), "a replacement\n");
	}
}

/// The replacement holds just what the buffer has unsaved: clean by that,
/// it still knows its own file, and is written to neither unasked.
#[test]
fn a_replacement_with_the_unsaved_text_is_not_taken_for_the_file() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	let mut b = Window::open(&hub, &old);
	b.type_at(0, "typed ");
	b.until(|b| b.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	w.files.disconnect(LOCAL);
	rename(&mut w, &old, &new);
	std::fs::write(&old, "typed text\n").unwrap();
	b.until(|b| !b.files.dirty(b.doc));
	w.files.in_process(LOCAL, &hub);
	b.until(|b| is_named(b, "new.txt") && b.heard(in_conflict));
	assert_eq!(b.text(), "typed text\n");
	assert!(b.files.dirty(b.doc));
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "text\n");
	assert_eq!(std::fs::read_to_string(&old).unwrap(), "typed text\n");
}

/// The same crossing save, the renamed file changed since: it stays where it
/// is, and the window that renamed the file is told.
#[test]
fn a_crossing_save_of_a_closed_file_that_cannot_land_is_told() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	let mut other = Window::open(&hub, Path::new("note:0a1b2c"));
	w.type_at(0, "saved ");
	std::fs::rename(&old, &new).unwrap();
	std::fs::write(&new, "someone else's\n").unwrap();
	save(&mut w);
	w.files.close(w.doc);
	other
		.files
		.moved(&FileRef::local(&old), &FileRef::local(&new));
	other.until(|w| w.heard(|e| matches!(e, FileEvent::Uncarried { .. })));
	assert_eq!(std::fs::read_to_string(&old).unwrap(), "saved text\n");
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "someone else's\n");
}

/// Saved and closed before anyone said the file was renamed: the save still
/// reaches the renamed file.
#[test]
fn a_crossing_save_reaches_the_file_after_its_window_closed() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	let mut other = Window::open(&hub, Path::new("note:0a1b2c"));
	w.type_at(0, "saved ");
	std::fs::rename(&old, &new).unwrap();
	save(&mut w);
	w.files.close(w.doc);
	other
		.files
		.moved(&FileRef::local(&old), &FileRef::local(&new));
	let start = Instant::now();
	while old.exists() {
		assert!(start.elapsed() < PATIENCE, "the save stayed at the old name");
		thread::sleep(Duration::from_millis(2));
	}
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "saved text\n");
}

/// Renamed with the link down: told once it is back, before the window
/// resumes, and a window away meanwhile finds its buffer by its handle.
#[test]
fn a_rename_while_reconnecting_is_told_once_back() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let (mut a, mut b) = (Window::open(&hub, &old), Window::open(&hub, &old));
	a.files.disconnect(LOCAL);
	b.files.disconnect(LOCAL);
	a.type_at(0, "offline ");
	rename(&mut a, &old, &new);
	a.files.in_process(LOCAL, &hub);
	a.until(|w| is_named(w, "new.txt"));
	b.files.in_process(LOCAL, &hub);
	b.until(|w| is_named(w, "new.txt"));
	for w in [&a, &b] {
		assert!(!w.heard(|e| matches!(e, FileEvent::Reopened { .. })), "{:?}", w.heard);
	}
	save(&mut a);
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "offline text\n");
	assert!(!old.exists());
}

#[test]
fn undoing_a_rename_takes_the_buffer_back() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	w.type_at(0, "unsaved ");
	rename(&mut w, &old, &new);
	w.until(|w| is_named(w, "new.txt"));
	rename(&mut w, &new, &old);
	w.until(|w| is_named(w, "old.txt"));
	// Undone before the hub looked at it.
	rename(&mut w, &old, &new);
	rename(&mut w, &new, &old);
	save(&mut w);
	assert_eq!(std::fs::read_to_string(&old).unwrap(), "unsaved text\n");
	assert!(!new.exists());
}

/// A file renamed to the name of one deleted while open with unsaved text:
/// each keeps its text, the other beside it as a new file.
#[test]
fn a_rename_onto_an_open_path_keeps_both_buffers() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	std::fs::write(&new, "other\n").unwrap();
	let hub = hub();
	let (mut w, mut other) = (Window::open(&hub, &old), Window::open(&hub, &new));
	w.type_at(0, "unsaved ");
	other.type_at(0, "unsaved ");
	other.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	std::fs::remove_file(&new).unwrap();
	rename(&mut w, &old, &new);
	w.until(|w| is_named(w, "new.txt"));
	other.until(|w| is_named(w, "new copy.txt"));
	save(&mut w);
	save(&mut other);
	assert_eq!(std::fs::read_to_string(&new).unwrap(), "unsaved text\n");
	let copy = old.with_file_name("new copy.txt");
	assert_eq!(std::fs::read_to_string(copy).unwrap(), "unsaved other\n");
	assert!(!old.exists());
}

/// A window that opened the renamed file by its new name before the hub heard
/// of the rename opens it again, onto the buffer with the unsaved text.
#[test]
fn a_clean_buffer_at_the_new_path_gives_way() {
	let (_dir, old) = fixture("old.txt", "text\n");
	let new = old.with_file_name("new.txt");
	let hub = hub();
	let mut w = Window::open(&hub, &old);
	w.type_at(0, "unsaved ");
	std::fs::rename(&old, &new).unwrap();
	let mut early = Window::open(&hub, &new);
	assert_eq!(early.text(), "text\n");
	w.files.moved(&FileRef::local(&old), &FileRef::local(&new));
	early.until(|w| w.heard(|e| matches!(e, FileEvent::Changed { kind: DiskChange::Binary, .. })));
	assert_eq!(Window::open(&hub, &new).text(), "unsaved text\n");
}

#[test]
fn a_renamed_folders_open_files_all_follow() {
	let (dir, _) = fixture("beside.txt", "");
	let dir = dir.path().canonicalize().unwrap();
	let (old, new) = (dir.join("old"), dir.join("new"));
	std::fs::create_dir_all(old.join("deep")).unwrap();
	let names = ["a.txt", "deep/b.txt"];
	let hub = hub();
	let mut windows: Vec<Window> = names
		.iter()
		.map(|name| {
			std::fs::write(old.join(name), "text\n").unwrap();
			let mut w = Window::open(&hub, &old.join(name));
			w.type_at(0, "unsaved ");
			w
		})
		.collect();
	rename(&mut windows[0], &old, &new);
	for (w, name) in windows.iter_mut().zip(names) {
		w.until(|w| told(w).is_some_and(|path| path.ends_with(Path::new("new").join(name))));
		save(w);
		assert_eq!(std::fs::read_to_string(new.join(name)).unwrap(), "unsaved text\n");
	}
	assert!(!old.exists(), "the old folder came back");
}

/// A stat the link dropped fails rather than staying asked forever (a
/// terminal link hovered during an outage would never be checked again); once
/// the link is back, asking again is answered.
#[test]
fn a_stat_the_link_dropped_fails_and_is_answered_once_back() {
	let (_dir, path) = fixture("s.txt", "x\n");
	let hub = hub();
	let mut w = Window::open(&hub, &path);
	let file = FileRef::local(&path);
	let failed = |ticket: u64| {
		move |w: &Window| {
			w.heard(|e| matches!(e, FileEvent::Failed { ticket: t, .. } if *t == ticket))
		}
	};
	let dropped = w.files.stat(&file);
	w.files.disconnect(LOCAL);
	w.until(failed(dropped));
	let away = w.files.stat(&file);
	w.until(failed(away));
	w.files.in_process(LOCAL, &hub);
	let back = w.files.stat(&file);
	w.until(|w| {
		w.heard(|e| matches!(e, FileEvent::Stat { ticket, stat: Ok(_), .. } if *ticket == back))
	});
	assert!(
		!w.heard(|e| matches!(e, FileEvent::Stat { ticket, .. } if *ticket == dropped)),
		"a failed stat is not answered as well"
	);
}

#[test]
fn unsaved_text_survives_a_crash_through_its_journal() {
	let (dir, path) = fixture("j.txt", "saved\n");
	let journals = dir.path().join("buffers");
	let crashed = Arc::new(Hub::start(Some(journals.clone())).expect("hub"));
	let mut a = Window::open(&crashed, &path);
	a.type_at(0, "unsaved ");
	let start = Instant::now();
	while std::fs::read_dir(&journals).map_or_default(|d| {
		d.filter_map(Result::ok)
			.filter(|e| e.path().extension().is_some_and(|x| x == "journal"))
			.count()
	}) == 0
	{
		a.drive();
		assert!(start.elapsed() < PATIENCE, "no journal written");
		thread::sleep(Duration::from_millis(10));
	}
	// A crash: the hub never stops (nothing flushes, nothing cleans up).
	std::mem::forget(a);
	std::mem::forget(crashed);
	let restarted = Arc::new(Hub::start(Some(journals.clone())).expect("hub"));
	let b = Window::open(&restarted, &path);
	assert_eq!(b.text(), "unsaved saved\n");
	let meta = b.heard.iter().find_map(|e| match e {
		FileEvent::Meta { meta, first: true, .. } => Some(meta.clone()),
		_ => None,
	});
	let meta = meta.expect("meta");
	assert!(meta.restored && !meta.clean, "{meta:?}");
	assert!(b.files.dirty(b.doc));
	// Saving it removes the journal.
	let mut b = b;
	b.files.save(b.doc, None, None);
	b.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	assert_eq!(std::fs::read_to_string(&path).unwrap(), "unsaved saved\n");
	let left = std::fs::read_dir(&journals)
		.unwrap()
		.filter_map(Result::ok)
		.filter(|e| e.path().extension().is_some_and(|x| x == "journal"))
		.count();
	assert_eq!(left, 0);
}

#[test]
fn binary_content_is_refused_as_text_and_read_by_range() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("blob.bin");
	let bytes: Vec<u8> = (0..=255u8).cycle().take(3 << 20).collect();
	std::fs::write(&path, &bytes).unwrap();
	let hub = hub();
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	let file = FileRef::local(&path);
	let doc = files.open(&file, false);
	let mut heard = Vec::new();
	wait(
		&mut files,
		&mut heard,
		|e| matches!(e, FileEvent::Failed { ticket, .. } if *ticket == doc),
	);
	let size = bytes.len() as u64;
	assert!(
		matches!(heard[..], [FileEvent::Failed { error: Error::Binary(n), .. }] if n == size),
		"{heard:?}"
	);
	let ticket = files.bytes(&file, 1000..(2 << 20) + 5);
	heard.clear();
	wait(&mut files, &mut heard, |e| matches!(e, FileEvent::Bytes { last: true, .. }));
	let mut got = Vec::new();
	for event in heard {
		let FileEvent::Bytes { ticket: t, offset, bytes: piece, .. } = event else {
			panic!("unexpected {event:?}");
		};
		assert_eq!((t, offset), (ticket, 1000 + got.len() as u64));
		assert!(piece.len() <= super::wire::CHUNK);
		got.extend_from_slice(&piece);
	}
	assert_eq!(got, bytes[1000..(2 << 20) + 5]);
}

/// A read past one window ([`super::client::READ_WINDOW`]) to the end of
/// the file comes whole, in order and under its one ticket, with only its
/// very last piece marked last.
#[test]
fn a_read_larger_than_a_window_comes_whole_and_ends_once() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("video.mp4");
	let size = super::client::READ_WINDOW * 2 + 12_345;
	let bytes: Vec<u8> = (0..=250u8).cycle().take(size as usize).collect();
	std::fs::write(&path, &bytes).unwrap();
	let hub = hub();
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	let file = FileRef::local(&path);
	let ticket = files.bytes(&file, 7..u64::MAX);
	let mut heard = Vec::new();
	wait(&mut files, &mut heard, |e| matches!(e, FileEvent::Bytes { last: true, .. }));
	let mut got = Vec::new();
	let pieces = heard.len();
	for (at, event) in heard.into_iter().enumerate() {
		let FileEvent::Bytes { ticket: t, offset, bytes: piece, size: told, last } = event else {
			panic!("unexpected {event:?}");
		};
		assert_eq!((t, offset, told), (ticket, 7 + got.len() as u64, size));
		assert_eq!(last, at + 1 == pieces, "only the final piece is last");
		got.extend_from_slice(&piece);
	}
	assert_eq!(got, bytes[7..]);
}

/// An empty file still yields a terminal byte event for the browser's
/// zero-length download; it must not wait for a piece containing data.
#[test]
fn an_empty_file_read_completes_at_zero() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("empty");
	std::fs::write(&path, []).unwrap();
	let hub = hub();
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	let ticket = files.bytes(&FileRef::local(path), 0..0);
	let mut heard = Vec::new();
	wait(
		&mut files,
		&mut heard,
		|e| matches!(e, FileEvent::Bytes { ticket: t, last: true, .. } if *t == ticket),
	);
	assert!(matches!(
		heard.as_slice(),
		[FileEvent::Bytes { ticket: t, offset: 0, bytes, size: 0, last: true }]
			if *t == ticket && bytes.is_empty()
	));
}

#[test]
fn thumbnail_reads_reject_oversized_or_overlapping_replies() {
	use crate::daemon::{client::Client, wire as daemon};

	let client = Client::replaying(daemon::THUMBNAIL_LEVEL);
	let mut files = Files::new();
	files.connect(LOCAL, &client);
	let file = FileRef::local("movie.mp4");
	for invalid in [(1, super::wire::MAX_THUMBNAIL_BYTES + 1, false), (0, 2, true)] {
		let ticket = files.thumbnail(&file);
		for (offset, size, last) in [(0, 2, false), invalid] {
			client.replay(daemon::Reply::File(super::wire::Reply::Bytes {
				id: ticket,
				offset,
				bytes: bytes::Bytes::from_static(b"x"),
				size,
				last,
			}));
		}
		let events: Vec<_> = files.poll().collect();
		assert!(matches!(&events[..], [
			FileEvent::Bytes { ticket: first, last: false, .. },
			FileEvent::Failed { ticket: failed, .. },
		] if *first == ticket && *failed == ticket));
	}
}

#[test]
fn an_older_daemon_fails_a_thumbnail_without_waiting_for_a_reply() {
	use crate::daemon::{client::Client, wire as daemon};

	let mut files = Files::new();
	files.connect(LOCAL, &Client::replaying(daemon::THUMBNAIL_LEVEL - 1));
	let ticket = files.thumbnail(&FileRef::local("picture.png"));
	assert!(
		files
			.poll()
			.any(|e| matches!(e, FileEvent::Failed { ticket: id, .. } if id == ticket))
	);
}

#[test]
fn a_pdf_with_no_nul_up_front_is_refused_as_text() {
	// Its first stream is a long, readable XMP packet (tern-sdk#59).
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("paper.pdf");
	let mut bytes = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n1 0 obj\n<</Type/Metadata>>stream\n".to_vec();
	bytes.extend(b"<x:xmpmeta xmlns:x='adobe:ns:meta/'></x:xmpmeta>\n".repeat(400));
	bytes.extend(b"endstream\nendobj\n\0\x01\x02%%EOF\n");
	std::fs::write(&path, &bytes).unwrap();
	let hub = hub();
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	let doc = files.open(&FileRef::local(&path), false);
	let mut heard = Vec::new();
	wait(
		&mut files,
		&mut heard,
		|e| matches!(e, FileEvent::Failed { ticket, .. } if *ticket == doc),
	);
	let size = bytes.len() as u64;
	assert!(
		matches!(heard[..], [FileEvent::Failed { error: Error::Binary(n), .. }] if n == size),
		"{heard:?}"
	);
}

#[test]
fn a_clean_buffer_whose_file_turns_binary_is_let_go_not_decoded() {
	// Opened empty (a tool about to write it), then written as a PNG.
	let (_dir, path) = fixture("shot.png", "");
	let hub = hub();
	let mut a = Window::open(&hub, &path);
	let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0";
	std::fs::write(&path, png).unwrap();
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Changed { kind: DiskChange::Binary, .. })));
	assert!(
		!a.heard(|e| matches!(e, FileEvent::Edited { origin: Origin::Disk, .. })),
		"{:?}",
		a.heard
	);
	// The buffer is gone: opening the file again reads it as a binary.
	let doc = a.files.open(&FileRef::local(&path), false);
	let mut heard = Vec::new();
	wait(
		&mut a.files,
		&mut heard,
		|e| matches!(e, FileEvent::Failed { ticket, .. } if *ticket == doc),
	);
	let size = png.len() as u64;
	assert!(
		matches!(heard[..], [FileEvent::Failed { error: Error::Binary(n), .. }] if n == size),
		"{heard:?}"
	);
}

#[test]
fn a_watched_binary_hears_every_rewrite_until_it_closes() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("out.pdf");
	let pdf = |pages: usize| {
		let mut bytes = b"%PDF-1.4\n\0\x01\x02\n".to_vec();
		bytes.extend(b"1 0 obj <</Type/Page>> endobj\n".repeat(pages));
		bytes.extend(b"%%EOF\n");
		bytes
	};
	std::fs::write(&path, pdf(1)).unwrap();
	let file = FileRef::local(&path);
	let hub = hub();
	// Two windows show it; each follows it on disk.
	let mut windows: Vec<(Files, u64, Vec<FileEvent>)> = (0..2)
		.map(|_| {
			let mut files = Files::new();
			files.in_process(LOCAL, &hub);
			let doc = files.open(&file, false);
			let mut heard = Vec::new();
			wait(
				&mut files,
				&mut heard,
				|e| matches!(e, FileEvent::Failed { ticket, error: Error::Binary(_), .. } if *ticket == doc),
			);
			files.watch(doc, &file);
			(files, doc, Vec::new())
		})
		.collect();
	let told = |doc: u64, size: Option<usize>| {
		move |e: &FileEvent| match e {
			FileEvent::Watched { doc: d, stat } if *d == doc => {
				stat.as_ref().ok().map(|s| s.size) == size.map(|n| n as u64)
			},
			_ => false,
		}
	};
	for (files, doc, heard) in &mut windows {
		wait(files, heard, told(*doc, Some(pdf(1).len())));
	}

	// A build writes it again; then cleans it away and writes it anew.
	std::fs::write(&path, pdf(3)).unwrap();
	for (files, doc, heard) in &mut windows {
		wait(files, heard, told(*doc, Some(pdf(3).len())));
	}
	std::fs::remove_file(&path).unwrap();
	for (files, doc, heard) in &mut windows {
		let doc = *doc;
		wait(
			files,
			heard,
			|e| matches!(e, FileEvent::Watched { doc: d, stat: Err(Error::NotFound) } if *d == doc),
		);
	}
	std::fs::write(&path, pdf(2)).unwrap();
	for (files, doc, heard) in &mut windows {
		wait(files, heard, told(*doc, Some(pdf(2).len())));
	}

	// The first window closes it: the second still hears, the first no more.
	let (first, rest) = windows.split_first_mut().unwrap();
	first.0.close(first.1);
	std::fs::write(&path, pdf(5)).unwrap();
	let (files, doc, heard) = &mut rest[0];
	wait(files, heard, told(*doc, Some(pdf(5).len())));
	thread::sleep(Duration::from_millis(100));
	let after: Vec<FileEvent> = first.0.poll().collect();
	assert!(after.is_empty(), "{after:?}");
}

/// Polls `files` into `heard` until an event `done` accepts arrives.
fn wait(files: &mut Files, heard: &mut Vec<FileEvent>, done: impl Fn(&FileEvent) -> bool) {
	let start = Instant::now();
	loop {
		heard.extend(files.poll());
		if heard.iter().any(&done) {
			return;
		}
		assert!(start.elapsed() < PATIENCE, "gave up waiting; heard {heard:?}");
		thread::sleep(Duration::from_millis(2));
	}
}

#[test]
fn a_file_that_turns_out_not_to_be_utf8_loads_again_as_windows_1252() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("latin1.txt");
	// Valid UTF-8 for more than one chunk, then a lone Latin-1 byte.
	let mut bytes = "naïve line\n".repeat(200_000).into_bytes();
	bytes.extend_from_slice(b"caf\xe9\n");
	std::fs::write(&path, &bytes).unwrap();
	let hub = hub();
	let w = Window::open(&hub, &path);
	let expected: String = bytes.iter().map(|&b| char::from(b)).collect();
	assert_eq!(w.text(), expected);
	let last_meta = w.heard.iter().rev().find_map(|e| match e {
		FileEvent::Meta { meta, .. } => Some(meta.clone()),
		_ => None,
	});
	let meta = last_meta.unwrap();
	assert_eq!(meta.text.encoding, stencil_textbuf::encoding::WINDOWS_1252);
	assert!(w.heard(|e| matches!(e, FileEvent::Chunk { offset: 0, done, .. } if *done > 0)));
}

/// A hub keeping journals (and so notes) under `dir`.
fn hub_in(dir: &Path) -> Arc<Hub> {
	Arc::new(Hub::start(Some(dir.join("buffers"))).expect("hub"))
}

/// Note `id`'s file under `dir` ([`super::hub::notes_dir`]).
fn note_file(dir: &Path, id: &str) -> PathBuf {
	super::hub::notes_dir(&dir.join("buffers")).join(format!("{id}.md"))
}

#[test]
fn a_note_saves_itself_and_is_never_dirty() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:0a1b2c"));
	assert_eq!(w.text(), "", "a new note is empty");
	w.type_at(0, "# Groceries\n");
	assert!(!w.files.dirty(w.doc), "typing never makes a note dirty");
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	assert_eq!(std::fs::read_to_string(note_file(dir.path(), "0a1b2c")).unwrap(), "# Groceries\n");
	let meta = w.heard.iter().find_map(|e| match e {
		FileEvent::Meta { meta, first: true, .. } => Some(meta.clone()),
		_ => None,
	});
	assert_eq!(meta.expect("meta").path, "note:0a1b2c", "windows only see the note's name");
}

#[test]
fn a_note_outlives_its_window_and_its_hub() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:feed"));
	w.type_at(0, "typed just before quitting");
	// Straight away: the hub has not saved yet, its stop writes it.
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	drop(w);
	drop(hub);
	let hub = hub_in(dir.path());
	let back = Window::open(&hub, Path::new("note:feed"));
	assert_eq!(back.text(), "typed just before quitting");
}

/// A hub under `dir` and a window that opened its note `0a1b2c`, holding
/// `text`: from now on the hub cannot save it (a folder is in the file's
/// place), however long the test takes.
fn stuck_note(dir: &Path, text: &str) -> (Arc<Hub>, Window) {
	let file = note_file(dir, "0a1b2c");
	std::fs::create_dir_all(file.parent().unwrap()).unwrap();
	std::fs::write(&file, text).unwrap();
	let hub = hub_in(dir);
	let w = Window::open(&hub, Path::new("note:0a1b2c"));
	std::fs::rename(&file, dir.join("aside")).unwrap();
	std::fs::create_dir(&file).unwrap();
	std::fs::write(file.join("in-the-way"), "").unwrap();
	(hub, w)
}

/// [`stuck_note`], empty, once the window typed `text` and the hub has it.
fn unsaved_note(dir: &Path, text: &str) -> (Arc<Hub>, Window) {
	let (hub, mut w) = stuck_note(dir, "");
	w.type_at(0, text);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	(hub, w)
}

/// `hub`, of [`stuck_note`], goes with what it did not save, as in a crash;
/// the note's file, which its path is returned for, is as it last was.
fn crash(dir: &Path, hub: Arc<Hub>, windows: &mut [&mut Window]) -> PathBuf {
	for w in windows {
		w.files.disconnect(LOCAL);
	}
	drop(hub);
	let _ = std::fs::remove_dir_all(dir.join("buffers"));
	let file = note_file(dir, "0a1b2c");
	std::fs::remove_dir_all(&file).unwrap();
	std::fs::rename(dir.join("aside"), &file).unwrap();
	file
}

/// Whether `e` says the note is in conflict with its file.
fn in_conflict(e: &FileEvent) -> bool {
	matches!(e, FileEvent::Changed { kind: DiskChange::Modified, clean: false, .. })
}

/// Drives `windows` until they all show `text`.
fn until_all_show(windows: &mut [&mut Window], text: &str) {
	let start = Instant::now();
	while !windows.iter().all(|w| w.text() == text) {
		for w in &mut *windows {
			w.drive();
		}
		let shown: Vec<String> = windows.iter().map(|w| w.text()).collect();
		assert!(start.elapsed() < PATIENCE, "never all {text:?}: {shown:?}");
		thread::sleep(Duration::from_millis(2));
	}
}

/// A hub replaced (an update restarts the daemon) before it saved a note:
/// every window showing it holds the text, and the note gets it back once.
#[test]
fn a_replaced_hub_gets_an_unsaved_note_back_from_its_windows() {
	let dir = tempfile::tempdir().unwrap();
	let (old, mut a) = unsaved_note(dir.path(), "# What's new\n");
	let mut b = Window::open(&old, Path::new("note:0a1b2c"));
	assert_eq!(b.text(), "# What's new\n");
	crash(dir.path(), old, &mut [&mut a, &mut b]);
	let hub = hub_in(dir.path());
	a.files.in_process(LOCAL, &hub);
	b.files.in_process(LOCAL, &hub);
	for w in [&mut a, &mut b] {
		w.loaded = false;
		w.until(|w| w.loaded);
	}
	hub.flush().unwrap();
	let saved = std::fs::read_to_string(note_file(dir.path(), "0a1b2c")).unwrap();
	assert_eq!(saved, "# What's new\n");
	until_all_show(&mut [&mut a, &mut b], "# What's new\n");
	assert!(!a.heard(in_conflict) && !b.heard(in_conflict));
}

/// The text `w`'s hub left to it, once it did.
fn draft(w: &mut Window) -> String {
	let is_draft = |e: &FileEvent| matches!(e, FileEvent::Draft { .. });
	w.until(|w| w.heard(is_draft));
	let text = w.heard.iter().find_map(|e| match e {
		FileEvent::Draft { text, .. } => Some(text.to_string()),
		_ => None,
	});
	text.expect("just heard")
}

/// The journals under `dir`.
fn journals(dir: &Path) -> usize {
	std::fs::read_dir(dir.join("buffers")).map_or(0, |entries| {
		entries
			.filter_map(Result::ok)
			.filter(|e| e.path().extension().is_some_and(|x| x == "journal"))
			.count()
	})
}

/// The note moved on without the window, and another window shows it: its
/// text is never replaced, and the older one is left to its window.
#[test]
fn an_older_text_never_replaces_what_another_window_shows() {
	let dir = tempfile::tempdir().unwrap();
	let (old, mut a) = unsaved_note(dir.path(), "one\n");
	let file = crash(dir.path(), old, &mut [&mut a]);
	std::fs::write(&file, "one\ntwo\n").unwrap();
	let hub = hub_in(dir.path());
	let mut b = Window::open(&hub, Path::new("note:0a1b2c"));
	a.files.in_process(LOCAL, &hub);
	assert_eq!(draft(&mut a), "one\n");
	hub.flush().unwrap();
	b.drive();
	assert_eq!(b.text(), "one\ntwo\n");
	assert!(!b.heard(|e| matches!(e, FileEvent::Edited { .. })) && !b.heard(in_conflict));
	assert_eq!(a.text(), "one\ntwo\n");
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");
	let ticket = a.files.bytes(&FileRef::local("note:0a1b2c"), 0..u64::MAX);
	a.until(|w| {
		w.heard(|e| {
			matches!(e, FileEvent::Bytes { ticket: t, bytes, last: true, .. }
				if *t == ticket && &bytes[..] == b"one\ntwo\n")
		})
	});
}

/// A note in conflict restored from an older journal, and a window with more
/// than that: the window's text is no reason for its Revert or Save to wait.
#[test]
fn a_recovered_text_does_not_hold_up_the_conflict_it_meets() {
	let dir = tempfile::tempdir().unwrap();
	let (old, mut w) = unsaved_note(dir.path(), "v1\n");
	old.flush().unwrap();
	let (kept, aside) = (dir.path().join("buffers"), dir.path().join("kept"));
	std::fs::create_dir(&aside).unwrap();
	for entry in std::fs::read_dir(&kept).unwrap().map(Result::unwrap) {
		std::fs::copy(entry.path(), aside.join(entry.file_name())).unwrap();
	}
	w.type_at(3, "v2\n");
	let file = crash(dir.path(), old, &mut [&mut w]);
	std::fs::rename(&aside, &kept).unwrap();
	std::fs::write(&file, "theirs\n").unwrap();
	let hub = hub_in(dir.path());
	w.files.in_process(LOCAL, &hub);
	w.until(|w| w.heard(in_conflict));
	assert_eq!(draft(&mut w), "v1\nv2\n");
	assert_eq!(w.text(), "v1\n");
	hub.flush().unwrap();
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs\n", "not saved unasked");
	let over = w.heard.iter().rev().find_map(|e| match e {
		FileEvent::Changed { disk, kind: DiskChange::Modified, .. } => disk.map(|d| d.hash),
		_ => None,
	});
	w.files.save(w.doc, None, over);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1\n");
	assert_eq!(journals(dir.path()), 0);
}

/// A save that failed left a journal; the flush that then writes newer text
/// takes it away, or the next hub would bring the older text back.
#[test]
fn a_flush_that_saves_a_note_removes_its_older_journal() {
	let dir = tempfile::tempdir().unwrap();
	let (hub, mut w) = unsaved_note(dir.path(), "v1\n");
	hub.flush().unwrap();
	assert_eq!(journals(dir.path()), 1);
	let file = note_file(dir.path(), "0a1b2c");
	std::fs::remove_dir_all(&file).unwrap();
	std::fs::rename(dir.path().join("aside"), &file).unwrap();
	w.type_at(3, "v2\n");
	hub.flush().unwrap();
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1\nv2\n");
	assert_eq!(journals(dir.path()), 0);
}

/// What could not be saved is, by the next hub, when its file is still the
/// one it was: no conflict.
#[test]
fn a_journaled_note_is_saved_once_its_file_can_be() {
	let dir = tempfile::tempdir().unwrap();
	let (old, mut w) = unsaved_note(dir.path(), "v1\n");
	old.flush().unwrap();
	std::fs::rename(dir.path().join("buffers"), dir.path().join("kept")).unwrap();
	let file = crash(dir.path(), old, &mut [&mut w]);
	std::fs::rename(dir.path().join("kept"), dir.path().join("buffers")).unwrap();
	let hub = hub_in(dir.path());
	let w = Window::open(&hub, Path::new("note:0a1b2c"));
	assert_eq!(w.text(), "v1\n");
	hub.flush().unwrap();
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1\n");
	assert_eq!(journals(dir.path()), 0);
}

/// The file holds the same content as before, written again since: what was
/// typed and deleted on purpose meanwhile does not come back by itself.
#[test]
fn an_old_copy_of_an_undone_note_is_not_saved_over_it() {
	let dir = tempfile::tempdir().unwrap();
	let (old, mut w) = unsaved_note(dir.path(), "deleted since\n");
	let file = crash(dir.path(), old, &mut [&mut w]);
	std::fs::write(file.with_extension("new"), "").unwrap();
	std::fs::rename(file.with_extension("new"), &file).unwrap();
	let hub = hub_in(dir.path());
	w.files.in_process(LOCAL, &hub);
	assert_eq!(draft(&mut w), "deleted since\n");
	hub.flush().unwrap();
	assert_eq!(w.text(), "");
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
}

/// An edit that only deletes is one: the lines it lacks are no reason to
/// take it for contained in a file that moved on.
#[test]
fn a_deletion_the_file_moved_on_from_is_kept() {
	let dir = tempfile::tempdir().unwrap();
	let (old, mut w) = stuck_note(dir.path(), "a\nb\n");
	let changes = ChangeSet::delete(w.rope.len(), 2..4);
	changes.apply(&mut w.rope);
	w.files.edit(w.doc, &changes);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	let file = crash(dir.path(), old, &mut [&mut w]);
	std::fs::write(&file, "a\nb\nc\n").unwrap();
	let hub = hub_in(dir.path());
	w.files.in_process(LOCAL, &hub);
	assert_eq!(draft(&mut w), "a\n");
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\nb\nc\n");
}

/// Another program wrote the note's file: neither the note's own save nor a
/// flush writes over it, whichever comes first.
#[test]
fn a_flush_never_writes_over_a_note_another_program_changed() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:0a1b2c"));
	w.type_at(0, "mine\n");
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	let file = note_file(dir.path(), "0a1b2c");
	std::fs::write(&file, "theirs, longer\n").unwrap();
	hub.flush().unwrap();
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs, longer\n");
}

/// Text that is neither in its file nor journaled exists in the hub alone:
/// the flush says so, and a handover does not go on.
#[test]
fn a_flush_that_can_write_nothing_fails() {
	let dir = tempfile::tempdir().unwrap();
	std::fs::write(dir.path().join("buffers"), "no folder").unwrap();
	let (hub, mut w) = unsaved_note(dir.path(), "only here\n");
	assert!(hub.flush().is_err());
	w.drive();
	assert_eq!(w.text(), "only here\n");
}

/// Windows that saw different revisions of the lost buffer: the latest one
/// wins whatever the order they come back in, and nothing doubles.
#[test]
fn an_older_copy_of_a_lost_note_never_replaces_a_newer_one() {
	let dir = tempfile::tempdir().unwrap();
	let (old, mut a) = unsaved_note(dir.path(), "one\n");
	let mut b = Window::open(&old, Path::new("note:0a1b2c"));
	let mut late = Window::open(&old, Path::new("note:0a1b2c"));
	crash(dir.path(), old, &mut [&mut a, &mut b, &mut late]);
	// Typed as the hub went away: only this window has it.
	b.type_at(4, "two\n");
	let hub = hub_in(dir.path());
	a.files.in_process(LOCAL, &hub);
	a.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: false, .. })));
	assert_eq!(a.text(), "one\n");
	b.files.in_process(LOCAL, &hub);
	until_all_show(&mut [&mut b, &mut a], "one\ntwo\n");
	late.files.in_process(LOCAL, &hub);
	until_all_show(&mut [&mut late], "one\ntwo\n");
	hub.flush().unwrap();
	for w in [&mut a, &mut b, &mut late] {
		w.drive();
		assert_eq!(w.text(), "one\ntwo\n");
		assert!(!w.heard(in_conflict));
	}
	let saved = std::fs::read_to_string(note_file(dir.path(), "0a1b2c")).unwrap();
	assert_eq!(saved, "one\ntwo\n");
}

/// A window whose link dropped comes back to the same hub: it catches up
/// from the version it saw, and its old copy undoes nothing typed since.
#[test]
fn a_window_back_at_a_note_catches_up_instead_of_undoing_it() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let note = Path::new("note:0a1b2c");
	let (mut a, mut b) = (Window::open(&hub, note), Window::open(&hub, note));
	a.type_at(0, "one\n");
	until_all_show(&mut [&mut a, &mut b], "one\n");
	a.files.disconnect(LOCAL);
	a.type_at(0, "zero\n");
	b.type_at(4, "two\n");
	b.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	a.files.in_process(LOCAL, &hub);
	until_all_show(&mut [&mut a, &mut b], "zero\none\ntwo\n");
	assert!(!a.heard(|e| matches!(e, FileEvent::Reopened { .. })));
	hub.flush().unwrap();
	let saved = std::fs::read_to_string(note_file(dir.path(), "0a1b2c")).unwrap();
	assert_eq!(saved, "zero\none\ntwo\n");
}

#[test]
fn deleting_a_note_removes_it_for_good() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:gone"));
	w.type_at(0, "short-lived");
	let file = FileRef::local("note:gone");
	w.files.close(w.doc);
	w.files.delete_note(&file);
	let path = note_file(dir.path(), "gone");
	let start = Instant::now();
	while path.exists() {
		assert!(start.elapsed() < PATIENCE, "the note file stayed");
		thread::sleep(Duration::from_millis(5));
	}
	let again = Window::open(&hub, Path::new("note:gone"));
	assert_eq!(again.text(), "", "a deleted note comes back empty");
}

#[test]
fn save_as_turns_a_note_into_an_ordinary_file() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:keep"));
	w.type_at(0, "keep me\n");
	let to = dir.path().join("kept.md");
	w.files.save(w.doc, Some(to.clone()), None);
	w.until(|w| {
		w.heard(
			|e| matches!(e, FileEvent::Meta { first: false, meta, .. } if !meta.path.starts_with("note:")),
		)
	});
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	assert_eq!(std::fs::read_to_string(&to).unwrap(), "keep me\n");
	let start = Instant::now();
	while note_file(dir.path(), "keep").exists() {
		assert!(start.elapsed() < PATIENCE, "the note file stayed");
		thread::sleep(Duration::from_millis(5));
	}
	// Now an ordinary file: unsaved typing makes it dirty.
	w.type_at(0, "more ");
	assert!(w.files.dirty(w.doc));
}

#[test]
fn a_note_name_that_could_leave_the_notes_folder_is_refused() {
	let hub = hub();
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	let doc = files.open(&FileRef::local("note:../../etc/passwd"), true);
	let mut heard = Vec::new();
	wait(
		&mut files,
		&mut heard,
		|e| matches!(e, FileEvent::Failed { ticket, .. } if *ticket == doc),
	);
}

#[test]
fn a_note_deleted_while_the_link_is_down_goes_when_it_is_back() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:later"));
	w.type_at(0, "bye");
	let file = FileRef::local("note:later");
	w.files.close(w.doc);
	w.files.disconnect(LOCAL);
	w.files.delete_note(&file);
	let path = note_file(dir.path(), "later");
	thread::sleep(Duration::from_millis(100));
	assert!(path.exists(), "nothing reached the hub while away");
	w.files.in_process(LOCAL, &hub);
	let start = Instant::now();
	while path.exists() {
		assert!(start.elapsed() < PATIENCE, "the deletion never went");
		thread::sleep(Duration::from_millis(5));
	}
}

#[test]
fn orphaned_notes_go_once_and_named_open_or_fresh_ones_stay() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	std::fs::create_dir_all(&notes).unwrap();
	let old = std::time::SystemTime::now() - super::hub::ORPHAN_AGE - Duration::from_secs(60);
	for id in ["named", "orphan", "open"] {
		let file = std::fs::File::create(notes.join(format!("{id}.md"))).unwrap();
		file.set_modified(old).unwrap();
	}
	std::fs::write(notes.join("fresh.md"), "just made").unwrap();
	let hub = hub_in(dir.path());
	let _w = Window::open(&hub, Path::new("note:open"));
	let structure = r#"{"panes":[{"file":{"path":"note:named","mode":"rendered"}}]}"#;
	hub.reconcile_notes(super::hub::note_ids_in(structure));
	let start = Instant::now();
	while notes.join("orphan.md").exists() {
		assert!(start.elapsed() < PATIENCE, "the orphan stayed");
		thread::sleep(Duration::from_millis(5));
	}
	for id in ["named", "open", "fresh"] {
		assert!(notes.join(format!("{id}.md")).exists(), "{id} went");
	}
	// Only the first structure counts.
	hub.reconcile_notes(Vec::new());
	thread::sleep(Duration::from_millis(100));
	assert!(notes.join("named.md").exists());
}

/// A PNG of `side` × `side` pixels.
fn png(side: u32) -> bytes::Bytes {
	let mut bytes = Vec::new();
	let pixels = vec![stencil_color::Rgba8::new(40, 120, 220, 255); (side * side) as usize];
	stencil_image::encode_png(side, side, &pixels, &mut bytes).expect("encodes");
	bytes.into()
}

/// Has `file`'s hub keep `png` with the note: the image's name, or why not.
fn keep_image(files: &mut Files, file: &FileRef, png: &bytes::Bytes) -> Result<String, Error> {
	let asked = files.save_note_image(file, png.clone());
	let mut heard = Vec::new();
	wait(files, &mut heard, |e| {
		matches!(e, FileEvent::NoteImage { ticket, .. } | FileEvent::Failed { ticket, .. }
			if *ticket == asked)
	});
	heard
		.into_iter()
		.find_map(|e| match e {
			FileEvent::NoteImage { ticket, name } if ticket == asked => Some(Ok(name)),
			FileEvent::Failed { ticket, error, .. } if ticket == asked => Some(Err(error)),
			_ => None,
		})
		.expect("waited for it")
}

/// Reads `path` whole through `host`'s hub.
fn read_whole(files: &mut Files, host: HostId, path: &str) -> Result<Vec<u8>, Error> {
	let asked = files.bytes(&FileRef { host, path: PathBuf::from(path) }, 0..u64::MAX);
	let mut heard = Vec::new();
	wait(files, &mut heard, |e| match e {
		FileEvent::Bytes { ticket, last, .. } => *ticket == asked && *last,
		FileEvent::Failed { ticket, .. } => *ticket == asked,
		_ => false,
	});
	let mut read = Vec::new();
	for event in heard {
		match event {
			FileEvent::Bytes { ticket, bytes, .. } if ticket == asked => {
				read.extend_from_slice(&bytes)
			},
			FileEvent::Failed { ticket, error, .. } if ticket == asked => return Err(error),
			_ => {},
		}
	}
	Ok(read)
}

/// The PNG files in `notes`, sorted.
fn images_in(notes: &Path) -> Vec<String> {
	let mut names = names_in(notes);
	names.retain(|name| name.ends_with(".png"));
	names
}

#[test]
fn a_notes_images_take_the_next_free_number_and_outlive_the_hub() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:0a1b"));
	let note = FileRef::local("note:0a1b");
	// The second number is taken already: its file must stay as it is.
	std::fs::write(notes.join("0a1b-2.png"), "someone's").unwrap();
	let (first, third) = (png(3), png(5));
	assert_eq!(keep_image(&mut w.files, &note, &first), Ok(String::from("0a1b-1.png")));
	assert_eq!(keep_image(&mut w.files, &note, &third), Ok(String::from("0a1b-3.png")));
	assert_eq!(std::fs::read(notes.join("0a1b-2.png")).unwrap(), b"someone's");
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt as _;
		let mode = std::fs::metadata(notes.join("0a1b-1.png"))
			.unwrap()
			.permissions()
			.mode();
		assert_eq!(mode & 0o777, 0o600, "only its owner reads it");
	}
	drop(w);
	drop(hub);
	let hub = hub_in(dir.path());
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	assert_eq!(read_whole(&mut files, LOCAL, "note:0a1b-1.png"), Ok(first.to_vec()));
	assert_eq!(read_whole(&mut files, LOCAL, "note:0a1b-3.png"), Ok(third.to_vec()));
}

#[test]
fn a_notes_image_is_kept_on_the_notes_own_host() {
	let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
	let remote = 7;
	let mut w = Window::open(&hub_in(here.path()), Path::new("note:same"));
	w.files.in_process(remote, &hub_in(there.path()));
	let note = FileRef { host: remote, path: PathBuf::from("note:same") };
	let opened = w.files.open(&note, true);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Loaded { doc } if *doc == opened)));
	let image = png(3);
	assert_eq!(keep_image(&mut w.files, &note, &image), Ok(String::from("same-1.png")));
	let notes = |dir: &Path| super::hub::notes_dir(&dir.join("buffers"));
	assert_eq!(images_in(&notes(there.path())), ["same-1.png"]);
	assert!(images_in(&notes(here.path())).is_empty());
	assert_eq!(read_whole(&mut w.files, remote, "note:same-1.png"), Ok(image.to_vec()));
	assert_eq!(read_whole(&mut w.files, LOCAL, "note:same-1.png"), Err(Error::NotFound));
}

#[test]
fn an_image_a_note_cannot_take_fails_and_leaves_no_file() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:open"));
	let open = FileRef::local("note:open");

	let mut large = png(3).to_vec();
	large.resize(super::wire::MAX_NOTE_IMAGE_BYTES + 1, 0);
	let size = large.len() as u64;
	assert_eq!(keep_image(&mut w.files, &open, &large.into()), Err(Error::TooLarge(size)));
	let text = bytes::Bytes::from_static(b"#!/bin/sh\n");
	assert!(matches!(keep_image(&mut w.files, &open, &text), Err(Error::Io(_))));
	// Deleted: no note file to keep it with.
	let gone = FileRef::local("note:gone");
	let doc = w.files.open(&gone, true);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Loaded { doc: loaded } if *loaded == doc)));
	w.files.close(doc);
	w.files.delete_note(&gone);
	w.until(|_| !note_file(dir.path(), "gone").exists());
	assert_eq!(keep_image(&mut w.files, &gone, &png(3)), Err(Error::NotFound));
	let outside = FileRef::local("note:../open");
	assert_eq!(keep_image(&mut w.files, &outside, &png(3)), Err(Error::Denied));
	assert!(images_in(&notes).is_empty(), "{:?}", images_in(&notes));

	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt as _;
		let allow = |mode| {
			std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(mode)).unwrap();
		};
		allow(0o500);
		let refused = keep_image(&mut w.files, &open, &png(3));
		allow(0o700);
		assert_eq!(refused, Err(Error::Denied));
		assert!(images_in(&notes).is_empty());
	}
}

/// Opens note `id` in `w` too, beside its own document.
fn open_too(w: &mut Window, id: &str) {
	let opened = w.files.open(&FileRef::note(LOCAL, id), true);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Loaded { doc } if *doc == opened)));
}

/// Has the hub keep `n` images with open note `id`.
fn keep_images(w: &mut Window, id: &str, n: usize) -> FileRef {
	let note = FileRef::note(LOCAL, id);
	for n in 1..=n {
		let kept = keep_image(&mut w.files, &note, &png(n as u32));
		assert_eq!(kept, Ok(format!("{id}-{n}.png")));
	}
	note
}

/// Makes `text` the whole text of `w`'s document and waits for the hub to
/// save it.
fn write_note(w: &mut Window, text: &str) {
	let edits = vec![(0..w.rope.len(), Arc::from(text))];
	let changes = ChangeSet::from_edits(w.rope.len(), edits).expect("an edit");
	changes.apply(&mut w.rope);
	w.heard.clear();
	w.files.edit(w.doc, &changes);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
}

/// The names in `dir`, sorted.
fn names_in(dir: &Path) -> Vec<String> {
	let mut names: Vec<String> = std::fs::read_dir(dir)
		.expect("a folder")
		.map(|entry| {
			let name = entry.expect("an entry").file_name();
			name.into_string().expect("UTF-8")
		})
		.collect();
	names.sort();
	names
}

/// Waits until `dir` holds exactly the files `names`.
fn until_names(dir: &Path, names: &[&str]) {
	let start = Instant::now();
	while names_in(dir) != names {
		assert!(start.elapsed() < PATIENCE, "{:?}, not {names:?}", names_in(dir));
		thread::sleep(Duration::from_millis(5));
	}
}

#[test]
fn deleting_a_note_removes_its_images_and_no_others() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	let original = dir.path().join("cat-1.png");
	std::fs::write(&original, "original").unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:cat"));
	open_too(&mut w, "cat-1");
	open_too(&mut w, "ca");
	let open = keep_images(&mut w, "cat", 2);
	keep_images(&mut w, "cat-1", 1);
	let closed = keep_images(&mut w, "ca", 1);
	write_note(&mut w, &format!("![](cat-1.png) ![mine]({})", original.display()));

	w.files.delete_note(&open);
	until_names(&notes, &["ca-1.png", "ca.md", "cat-1-1.png", "cat-1.md"]);
	drop(w);
	drop(hub);

	// One no window shows goes the same way.
	let hub = hub_in(dir.path());
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	files.delete_note(&closed);
	until_names(&notes, &["cat-1-1.png", "cat-1.md"]);
	assert_eq!(std::fs::read(&original).unwrap(), b"original");
}

#[test]
fn an_image_outlives_its_link_until_its_note_goes() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:undo"));
	let note = keep_images(&mut w, "undo", 1);
	write_note(&mut w, "![](undo-1.png)");
	write_note(&mut w, "no picture");
	assert_eq!(read_whole(&mut w.files, LOCAL, "note:undo-1.png"), Ok(png(1).to_vec()));
	w.files.close(w.doc);
	w.files.delete_note(&note);
	until_names(&notes, &[]);
}

#[test]
fn the_cleanup_takes_images_of_notes_nothing_names_and_of_none() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	std::fs::create_dir_all(&notes).unwrap();
	let old = std::time::SystemTime::now() - super::hub::ORPHAN_AGE - Duration::from_secs(60);
	for name in [
		"named.md",
		"named-1.png",
		"open.md",
		"open-1.png",
		"fresh-1.png",
		"orphan.md",
		"orphan-1.png",
		"gone-1.png",
		"unrelated.png",
	] {
		let file = std::fs::File::create(notes.join(name)).unwrap();
		file.set_modified(old).unwrap();
	}
	for name in ["fresh.md", "orphan-2.png", "late-1.png"] {
		std::fs::write(notes.join(name), "just made").unwrap();
	}
	let hub = hub_in(dir.path());
	let _w = Window::open(&hub, Path::new("note:open"));
	hub.reconcile_notes(vec![String::from("named")]);
	until_names(&notes, &[
		"fresh-1.png",
		"fresh.md",
		"late-1.png",
		"named-1.png",
		"named.md",
		"open-1.png",
		"open.md",
		"unrelated.png",
	]);
}

#[test]
fn save_as_copies_the_images_the_text_links_to() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	let (pictures, out) = (dir.path().join("pictures"), dir.path().join("out"));
	std::fs::create_dir(&pictures).unwrap();
	std::fs::create_dir(&out).unwrap();
	let original = pictures.join("shot-1.png");
	std::fs::write(&original, "original").unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:one"));
	open_too(&mut w, "two");
	keep_images(&mut w, "one", 2);
	keep_images(&mut w, "two", 1);
	// The original's name is taken here, too: its link means the original.
	std::fs::write(notes.join("shot-1.png"), "another note's").unwrap();
	let text = format!(
		"![](one-1.png) and ![](two-1.png)\n\n![shot]({})\n\n`one-2.png` ![](gone-1.png)\n",
		original.display()
	);
	write_note(&mut w, &text);

	w.heard.clear();
	w.files.save(w.doc, Some(out.join("kept.md")), None);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. } | FileEvent::SaveFailed { .. })));
	assert_eq!(names_in(&out), ["kept.md", "one-1.png", "two-1.png"]);
	assert_eq!(std::fs::read_to_string(out.join("kept.md")).unwrap(), text);
	assert_eq!(std::fs::read(out.join("one-1.png")).unwrap(), png(1).to_vec());
	assert_eq!(std::fs::read(out.join("two-1.png")).unwrap(), png(1).to_vec());
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt as _;
		let mode = |name| {
			let meta = std::fs::metadata(out.join(name)).unwrap();
			meta.permissions().mode() & 0o777
		};
		assert_eq!(mode("one-1.png"), mode("kept.md"), "as any new file");
	}
	until_names(&notes, &["shot-1.png", "two-1.png", "two.md"]);
	assert_eq!(names_in(&pictures), ["shot-1.png"]);
	assert_eq!(std::fs::read(&original).unwrap(), b"original");
}

#[test]
fn save_as_that_cannot_copy_an_image_leaves_the_note_as_it_was() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	let out = dir.path().join("out");
	std::fs::create_dir(&out).unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:one"));
	keep_images(&mut w, "one", 2);
	write_note(&mut w, "![](one-1.png)![](one-2.png)");
	let save_as = |w: &mut Window| {
		w.heard.clear();
		w.files.save(w.doc, Some(out.join("kept.md")), None);
		w.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. } | FileEvent::SaveFailed { .. })));
		w.heard(|e| matches!(e, FileEvent::Saved { .. }))
	};

	// Another file has the second image's name.
	std::fs::write(out.join("one-2.png"), "someone's").unwrap();
	assert!(!save_as(&mut w));
	assert_eq!(names_in(&out), ["one-2.png"], "the first copy went again");
	assert_eq!(std::fs::read(out.join("one-2.png")).unwrap(), b"someone's");
	assert_eq!(names_in(&notes), ["one-1.png", "one-2.png", "one.md"]);

	// The second image cannot be read.
	std::fs::remove_file(out.join("one-2.png")).unwrap();
	std::fs::remove_file(notes.join("one-2.png")).unwrap();
	std::fs::create_dir(notes.join("one-2.png")).unwrap();
	assert!(!save_as(&mut w));
	assert!(names_in(&out).is_empty(), "{:?}", names_in(&out));

	// Still a note: it goes on saving itself.
	write_note(&mut w, "still a note ![](one-1.png)![](one-2.png)");
	let kept = std::fs::read_to_string(note_file(dir.path(), "one")).unwrap();
	assert!(kept.starts_with("still a note"), "{kept}");

	// The same image there already is as good as a copy.
	std::fs::remove_dir(notes.join("one-2.png")).unwrap();
	std::fs::write(notes.join("one-2.png"), png(2)).unwrap();
	std::fs::write(out.join("one-2.png"), png(2)).unwrap();
	assert!(save_as(&mut w));
	assert_eq!(names_in(&out), ["kept.md", "one-1.png", "one-2.png"]);
	until_names(&notes, &[]);
}

#[test]
fn an_image_another_window_just_pasted_survives_save_as() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	let out = dir.path().join("out");
	std::fs::create_dir(&out).unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:one"));
	let mut other = Window::open(&hub, Path::new("note:one"));
	keep_images(&mut other, "one", 1);
	w.files.save(w.doc, Some(out.join("kept.md")), None);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	// Its link comes only now.
	other.type_at(0, "![](one-1.png)");
	w.until(|w| w.rope.to_string().contains("one-1.png"));
	assert_eq!(names_in(&out), ["kept.md", "one-1.png"]);
	assert_eq!(std::fs::read(out.join("one-1.png")).unwrap(), png(1).to_vec());
	until_names(&notes, &[]);
}

#[test]
fn text_typed_before_a_failed_save_as_is_saved_with_the_note() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:typed"));
	w.type_at(0, "last words");
	// No such folder, and none is made.
	w.files
		.save(w.doc, Some(dir.path().join("missing/kept.md")), None);
	w.until(|w| w.heard(|e| matches!(e, FileEvent::SaveFailed { .. })));
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Saved { .. })));
	assert_eq!(std::fs::read_to_string(note_file(dir.path(), "typed")).unwrap(), "last words");
}

#[test]
fn a_note_deleted_while_save_as_runs_leaves_the_new_file() {
	let dir = tempfile::tempdir().unwrap();
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	let out = dir.path().join("out");
	std::fs::create_dir(&out).unwrap();
	std::fs::write(out.join("kept-1.png"), "someone's").unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:quit"));
	let note = keep_images(&mut w, "quit", 1);
	write_note(&mut w, "![](quit-1.png)");
	w.files.save(w.doc, Some(out.join("kept.md")), None);
	w.files.delete_note(&note);
	until_names(&out, &["kept-1.png", "kept.md", "quit-1.png"]);
	until_names(&notes, &[]);
	// What the hub still had to remove is removed once it stopped.
	drop(w);
	drop(hub);
	assert_eq!(names_in(&out), ["kept-1.png", "kept.md", "quit-1.png"]);
}

#[test]
fn a_window_that_may_only_view_the_host_keeps_no_image() {
	use super::{
		hub::{Access, Sink},
		wire::{Reply, Request},
	};

	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let _w = Window::open(&hub, Path::new("note:seen"));
	let (tx, rx) = flume::unbounded();
	let viewer = hub.attach(
		Access::View,
		Sink::Values(Arc::new(move |reply| {
			let _ = tx.send(reply);
		})),
	);
	hub.request(viewer, Request::SaveNoteImage {
		id:   4,
		path: String::from("note:seen"),
		png:  png(3),
	});
	let answer = rx.recv_timeout(PATIENCE).expect("an answer");
	assert_eq!(answer, Reply::Failed { id: 4, error: Error::Denied });
	assert!(images_in(&super::hub::notes_dir(&dir.path().join("buffers"))).is_empty());
}

#[test]
fn only_a_note_and_its_images_read_from_the_notes_folder() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:0a1b"));
	let notes = super::hub::notes_dir(&dir.path().join("buffers"));
	std::fs::write(notes.join("secret.txt"), "private").unwrap();
	std::fs::write(dir.path().join("0a1b-1.png"), "outside").unwrap();
	for name in ["0a1b.md", "secret.txt", "../0a1b-1.png", "0a1b-1.png/../0a1b.md", ""] {
		let path = format!("note:{name}");
		assert_eq!(read_whole(&mut w.files, LOCAL, &path), Err(Error::Denied), "{path}");
	}
}

#[test]
fn an_older_daemon_fails_a_notes_image_without_waiting_for_a_reply() {
	use crate::daemon::{client::Client, wire as daemon};

	let mut files = Files::new();
	files.connect(LOCAL, &Client::replaying(daemon::NOTE_IMAGE_LEVEL - 1));
	let asked = files.save_note_image(&FileRef::local("note:0a1b"), png(3));
	assert!(
		files
			.poll()
			.any(|e| matches!(e, FileEvent::Failed { ticket, .. } if ticket == asked))
	);
}

#[test]
fn a_structure_names_its_notes() {
	let json = r#"{"a":{"path":"note:0a1b"},"b":{"path":"/tmp/note:x.md"},"c":"note:../etc","d":{"path":"note:ff_2"}}"#;
	assert_eq!(super::hub::note_ids_in(json), ["0a1b", "ff_2"]);
}

#[test]
fn closing_right_after_typing_keeps_the_last_keystrokes() {
	let dir = tempfile::tempdir().unwrap();
	let hub = hub_in(dir.path());
	let mut w = Window::open(&hub, Path::new("note:quick"));
	// The first change is in flight, the rest wait behind it.
	for (at, c) in "Oat milk".char_indices() {
		w.type_at(at, &c.to_string());
	}
	w.files.close(w.doc);
	let start = Instant::now();
	loop {
		w.drive();
		let back = std::fs::read_to_string(note_file(dir.path(), "quick")).unwrap_or_default();
		if back == "Oat milk" {
			break;
		}
		assert!(start.elapsed() < PATIENCE, "the note lost its last keystrokes: {back:?}");
		thread::sleep(Duration::from_millis(5));
	}
}

#[test]
fn a_search_brings_the_projects_matching_lines_and_a_newer_one_silences_it() {
	use stencil_files::{proto::path_string, search};

	let dir = tempfile::tempdir().unwrap();
	let src = dir.path().join("src");
	std::fs::create_dir_all(&src).unwrap();
	std::fs::write(src.join("a.rs"), "one\n  needle two\n").unwrap();
	std::fs::write(src.join("b.rs"), "nothing\n").unwrap();
	let hub = hub();
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	let mut heard = Vec::new();
	let first = files.search(LOCAL, &src, "needle");
	let ticket = files.search(LOCAL, &src, "two");
	wait(
		&mut files,
		&mut heard,
		|e| matches!(e, FileEvent::Found { ticket: t, done: true, .. } if *t == ticket),
	);
	let mut found = Vec::new();
	for event in &heard {
		match event {
			FileEvent::Found { ticket: t, root, files, capped, .. } if *t == ticket => {
				assert_eq!((root.as_str(), *capped), (path_string(&src).as_str(), false));
				found.extend(files.iter().cloned());
			},
			other => panic!("only the newer search is heard: {other:?}"),
		}
	}
	assert_eq!(found, [search::File {
		path:  String::from("a.rs"),
		lines: vec![search::Line {
			number: 2,
			column: 10,
			text:   String::from("needle two"),
			ranges: vec![std::ops::Range { start: 7, end: 10 }],
			before: Vec::new(),
			after:  Vec::new(),
		}],
	}]);
	assert_ne!(first, ticket);

	let missing = files.search(LOCAL, &dir.path().join("gone"), "x");
	wait(
		&mut files,
		&mut heard,
		|e| matches!(e, FileEvent::Failed { ticket, error: Error::NotFound, .. } if *ticket == missing),
	);
}

fn path_query(files: &mut Files, path: &Path, method: &str, col: usize) -> u64 {
	files.lsp_query(
		LOCAL,
		path.display().to_string(),
		method,
		serde_json::json!({"line": 1, "col": col}).to_string(),
	)
}

fn path_reply(files: &mut Files, ticket: u64) -> Result<serde_json::Value, String> {
	let mut heard = Vec::new();
	wait(
		files,
		&mut heard,
		|e| matches!(e, FileEvent::LspQueryResponse { ticket: t, .. } if *t == ticket),
	);
	heard
		.into_iter()
		.find_map(|e| match e {
			FileEvent::LspQueryResponse { ticket: t, ok, payload_json } if t == ticket => {
				Some(if ok {
					Ok(serde_json::from_str(&payload_json).unwrap())
				} else {
					Err(serde_json::from_str(&payload_json).unwrap())
				})
			},
			_ => None,
		})
		.unwrap()
}

#[test]
fn path_queries_report_disabled_and_missing_files_without_opening_an_editor() {
	let dir = tempfile::tempdir().unwrap();
	let missing = dir.path().join("missing.rs");
	let hub = hub();
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);
	let fails = |files: &mut Files, path: &Path, code: &str| {
		let ticket = path_query(files, path, "hover", 1);
		let error = path_reply(files, ticket).unwrap_err();
		assert!(error.starts_with(code), "{error}");
	};
	fails(&mut files, &missing, "disabled:");
	files.set_lsp_config(stencil_lsp::LspConfig { enabled: true, ..Default::default() });
	fails(&mut files, &missing, "not_found:");
	fails(&mut files, dir.path(), "not_text:");
	let binary = dir.path().join("binary.rs");
	std::fs::write(&binary, b"\0\0\0").unwrap();
	fails(&mut files, &binary, "not_text:");
	#[cfg(unix)]
	{
		let cycle = dir.path().join("loop.rs");
		std::os::unix::fs::symlink(&cycle, &cycle).unwrap();
		fails(&mut files, &cycle, "io:");
	}
}

/// Runs the test binary as the workspace's language server over stdio.
pub fn mock_lsp() -> stencil_lsp::LspConfig {
	let mut cfg = stencil_lsp::LspConfig { enabled: true, ..Default::default() };
	cfg.servers
		.insert("rust".into(), stencil_lsp::ServerOverride {
			command: Some(std::env::current_exe().unwrap().display().to_string()),
			args: Some(
				[
					"--exact",
					"files::tests::definition_uses_the_synced_source_and_each_targets_scalar_columns",
					"mock-lsp",
					"--quiet",
					"--nocapture",
				]
				.map(String::from)
				.into(),
			),
			..Default::default()
		});
	cfg
}

fn serve_queries() {
	use serde_json::json;
	use stencil_lsp::rpc::{IncomingMessage, OutgoingResponse, read_frame, write_frame};
	let mut input = std::io::stdin().lock();
	let mut output = std::io::stdout().lock();
	let mut held = None;
	while let Some(msg) = read_frame(&mut input).unwrap() {
		match msg {
			IncomingMessage::Request { id, method, params } => {
				let result = match method.as_str() {
					"initialize" => {
						let deadline = Instant::now() + PATIENCE;
						while Path::new("starting").exists() {
							assert!(Instant::now() < deadline, "startup not released");
							thread::sleep(Duration::from_millis(2));
						}
						json!({"capabilities": {"textDocumentSync": 1, "definitionProvider":true, "hoverProvider":true, "referencesProvider":true}})
					},
					"textDocument/definition"
						if params["textDocument"]["uri"]
							.as_str()
							.is_some_and(|uri| uri.ends_with("/symbol%20example.rs")) =>
					{
						let unused = params["position"]["line"] == 3;
						let (line, start, end) = if unused { (3, 3, 9) } else { (0, 10, 15) };
						json!([{
							"targetUri": params["textDocument"]["uri"],
							"targetRange": {
								"start": {"line": line, "character": 0},
								"end": {"line": if unused { 3 } else { 2 }, "character": 14}
							},
							"targetSelectionRange": {
								"start": {"line": line, "character": start},
								"end": {"line": line, "character": end}
							}
						}])
					},
					"textDocument/definition"
						if params["textDocument"]["uri"]
							.as_str()
							.is_some_and(|uri| uri.ends_with("/enclosing.rs")) =>
					{
						json!({
							"uri": params["textDocument"]["uri"],
							"range": {
								"start": {"line": 0, "character": 10},
								"end": {"line": 2, "character": 1}
							}
						})
					},
					"textDocument/definition" => {
						let target = std::env::current_dir().unwrap().join("target.rs");
						json!([
							{"uri":params["textDocument"]["uri"],"range":{"start":params["position"],"end":{"line":0,"character":4}}},
							{"uri":stencil_lsp::uri::path_to_uri(&target),"range":{"start":{"line":0,"character":5},"end":{"line":0,"character":8}}}
						])
					},
					"textDocument/references" => {
						let pos = &params["position"];
						let include_decl = params["context"]["includeDeclaration"].as_bool().unwrap();
						let loc = |line, start, end| {
							json!({
								"uri": params["textDocument"]["uri"],
								"range": {
									"start": {"line": line, "character": start},
									"end": {"line": line, "character": end}
								}
							})
						};
						match (pos["line"].as_u64(), pos["character"].as_u64(), include_decl) {
							(Some(0), Some(10..15), false) => json!([loc(1, 4, 9), loc(4, 12, 17)]),
							(Some(0), Some(10..15), true) => {
								json!([loc(0, 10, 15), loc(1, 4, 9), loc(4, 12, 17)])
							},
							(Some(3), Some(3..9), false) => json!([]),
							_ => panic!("unexpected references position or context: {params}"),
						}
					},
					"textDocument/hover" => {
						held = Some(serde_json::to_value(id).unwrap());
						std::fs::write("hovering", "").unwrap();
						continue;
					},
					_ => serde_json::Value::Null,
				};
				write_frame(&mut output, &OutgoingResponse {
					jsonrpc: "2.0",
					id,
					result: Some(result),
					error: None,
				})
				.unwrap();
			},
			IncomingMessage::Notification { method, params }
				if method == "$/cancelRequest" && held.as_ref() == Some(&params["id"]) =>
			{
				std::fs::write("canceled", "").unwrap();
			},
			IncomingMessage::Notification { method, .. } if method == "exit" => break,
			_ => {},
		}
	}
}

#[test]
fn definition_uses_the_synced_source_and_each_targets_scalar_columns() {
	if std::env::args().any(|a| a == "mock-lsp") {
		serve_queries();
		return;
	}
	let (dir, source) = fixture("source.rs", "abcdefg");
	let root = source.parent().unwrap();
	std::fs::write(root.join("Cargo.toml"), "").unwrap();
	let target = root.join("target.rs");
	std::fs::write(&target, "x\u{1f642}\u{1f642}foo").unwrap();
	let gate = dir.path().join("starting");
	std::fs::write(&gate, "").unwrap();
	let hub = hub();
	let mut w = Window::open(&hub, &source);
	w.files.set_lsp_config(mock_lsp());
	let ticket = path_query(&mut w.files, &source, "definition", 3);
	w.type_at(0, "\u{1f642}");
	w.until(|w| w.heard(|e| matches!(e, FileEvent::Edited { ack: true, .. })));
	std::fs::remove_file(gate).unwrap();
	let reply = path_reply(&mut w.files, ticket).unwrap();
	assert_eq!(
		reply,
		serde_json::json!([
			{"path":source, "line":1, "col":3, "end_line":1, "end_col":4},
			{"path":target, "line":1, "col":4, "end_line":1, "end_col":7}
		])
	);
}

#[test]
fn a_query_reads_an_unsaved_new_file_before_its_first_save() {
	let dir = tempfile::tempdir().unwrap();
	let root = dunce::canonicalize(dir.path()).unwrap();
	std::fs::write(root.join("Cargo.toml"), "").unwrap();
	let path = root.join("untitled.rs");
	let hub = hub();
	let mut w = Window::open(&hub, &path);
	w.files.set_lsp_config(mock_lsp());
	w.type_at(0, "abcde");
	let ticket = path_query(&mut w.files, &path, "definition", 3);
	let reply = path_reply(&mut w.files, ticket).unwrap();
	assert_eq!(reply[0]["col"], 3);
	#[cfg(unix)]
	{
		let alias = root.join("alias");
		std::os::unix::fs::symlink(&root, &alias).unwrap();
		let ticket = path_query(&mut w.files, &alias.join("untitled.rs"), "definition", 3);
		assert_eq!(path_reply(&mut w.files, ticket).unwrap()[0]["path"], serde_json::json!(path));
	}
	assert!(!path.exists());
}

#[test]
fn lsp_is_off_by_default_and_workspace_edits_apply_to_open_and_closed_files() {
	let dir = tempfile::tempdir().unwrap();
	let open_path = dir.path().join("open.rs");
	let closed_path = dir.path().join("closed.rs");
	std::fs::write(&open_path, "fn old_name() {}\n").unwrap();
	std::fs::write(&closed_path, "fn call() { old_name(); }\n").unwrap();

	let hub = hub();
	let mut w = Window::open(&hub, &open_path);
	assert_eq!(w.text(), "fn old_name() {}\n");

	// With default config (LSP off), zero servers spawn and requests fail
	// cleanly.
	let req_ticket = w
		.files
		.lsp_request(w.doc, "hover", r#"{"byte":3}"#.to_owned())
		.expect("open doc produces a ticket");
	let mut heard = Vec::new();
	wait(
		&mut w.files,
		&mut heard,
		|e| matches!(e, FileEvent::LspResponse { ticket, .. } if *ticket == req_ticket),
	);
	assert!(heard.iter().any(|e| matches!(
		e,
		FileEvent::LspResponse { ticket, ok: false, .. } if *ticket == req_ticket
	)));
	assert!(
		!heard
			.iter()
			.any(|e| matches!(e, FileEvent::LspStatus { .. }))
	);

	// Multi-file WorkspaceEdit updates the open buffer through OT and the closed
	// file on disk.
	let open_uri = stencil_lsp::uri::path_to_uri(&dunce::canonicalize(&open_path).unwrap());
	let closed_uri = stencil_lsp::uri::path_to_uri(&dunce::canonicalize(&closed_path).unwrap());
	let edit_json = serde_json::json!({
		"changes": {
			open_uri: [{
				"range": {
					"start": { "line": 0, "character": 3 },
					"end": { "line": 0, "character": 11 }
				},
				"newText": "new_name"
			}],
			closed_uri: [{
				"range": {
					"start": { "line": 0, "character": 12 },
					"end": { "line": 0, "character": 20 }
				},
				"newText": "new_name"
			}]
		}
	})
	.to_string();

	let apply_ticket = w
		.files
		.lsp_host_request(LOCAL, "applyWorkspaceEdit", edit_json);
	w.until(|w| {
		w.text() == "fn new_name() {}\n"
			&& w.heard(
				|e| matches!(e, FileEvent::LspResponse { ticket, ok: true, .. } if *ticket == apply_ticket),
			)
	});
	assert_eq!(w.text(), "fn new_name() {}\n");
	assert_eq!(std::fs::read_to_string(&closed_path).unwrap(), "fn call() { new_name(); }\n");
}

#[test]
fn project_replace_updates_open_buffer_via_ot_and_writes_unopened_atomically() {
	let dir = tempfile::tempdir().unwrap();
	let open_path = dir.path().join("open.rs");
	let closed_path = dir.path().join("closed.rs");
	std::fs::write(&open_path, "fn get_alpha() {}\nfn get_beta() {}\n").unwrap();
	std::fs::write(&closed_path, "fn get_gamma() {}\n").unwrap();

	let hub = hub();
	let mut files = Files::new();
	files.in_process(LOCAL, &hub);

	// Open `open.rs` in the hub so it lives as an active OT buffer.
	let doc = files.open(&FileRef::local(open_path.clone()), false);
	let mut rope = Rope::new();
	let mut events = Vec::new();
	wait(&mut files, &mut events, |e| matches!(e, FileEvent::Loaded { doc: d } if *d == doc));
	for e in events.drain(..) {
		if let FileEvent::Chunk { doc: d, text, .. } = e
			&& d == doc
		{
			rope.append(text);
		}
	}
	assert_eq!(rope, "fn get_alpha() {}\nfn get_beta() {}\n");

	// Run regex project-wide replace with capture group `$1`.
	let opts = stencil_files::search::SearchOptions {
		regex: true,
		..stencil_files::search::SearchOptions::default()
	};
	let ticket = files.replace(LOCAL, dir.path(), r"get_(\w+)", "fetch_$1", opts, Vec::new());
	wait(
		&mut files,
		&mut events,
		|e| matches!(e, FileEvent::Replaced { ticket: t, .. } if *t == ticket),
	);

	let mut saw_replaced = false;
	let mut saw_ot_edit = false;
	for e in &events {
		match e {
			FileEvent::Edited { doc: d, changes, origin: Origin::Replace, ack: false }
				if *d == doc =>
			{
				changes.apply(&mut rope);
				saw_ot_edit = true;
			},
			FileEvent::Replaced {
				ticket: t,
				files_changed,
				replacements,
				open_buffers_updated,
				errors,
			} if *t == ticket => {
				assert!(errors.is_empty(), "{errors:?}");
				assert_eq!(*files_changed, 2);
				assert_eq!(*replacements, 3);
				assert_eq!(*open_buffers_updated, 1);
				saw_replaced = true;
			},
			_ => {},
		}
	}
	assert!(saw_ot_edit, "open buffer must receive OT edit");
	assert!(saw_replaced, "replace reply must arrive");
	assert_eq!(rope, "fn fetch_alpha() {}\nfn fetch_beta() {}\n");
	// Open buffer stays dirty until saved (not clobbered silently on disk).
	assert!(files.dirty(doc));
	// Unopened file was updated atomically on disk.
	assert_eq!(std::fs::read_to_string(&closed_path).unwrap(), "fn fetch_gamma() {}\n");
}
