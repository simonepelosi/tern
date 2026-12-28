//! Markdown heading navigation for a file view, in source and rendered modes.

use stencil_kit::rows::VirtualList;
use stencil_markdown::edit::source::{Heading, headings};
use stencil_ui::{InlineStyle, ScrollBlock};

use super::*;

const ROW: f32 = 28.0;

/// Largest document (bytes) with an outline. Reading the headings parses the
/// whole text in one step, on the UI thread where there are no workers.
const SOURCE_MAX: usize = 512 << 10;
/// How long edits rest before the headings are read again (ms).
const REST_MS: f64 = 250.0;

/// The mounted list and its only in-flight source snapshot.
pub(super) struct Pane {
	root:    NodeId,
	list:    NodeId,
	rows:    VirtualList,
	empty:   NodeId,
	/// The document version whose headings are listed.
	version: Option<u64>,
	/// The version read last or next, and when its read may start (app
	/// clock, ms).
	due:     Option<(u64, f64)>,
	/// The read of `due`'s version, until its result lands.
	job:     Option<work::Handle<Vec<Entry>>>,
}

struct Entry {
	heading: Heading,
	depth:   u8,
}

#[derive(Default)]
struct List {
	entries: Vec<Entry>,
	current: Option<usize>,
	cursor:  usize,
}

struct Row {
	list:  NodeId,
	label: NodeId,
}

impl Pane {
	fn mount(ui: &mut UiDocument, parent: NodeId, file: NodeId, row_height: f32) -> Self {
		let mut list = NodeId::default();
		let mut empty = NodeId::default();
		let root = ui!(retain ui, parent =>
			<div class="ed-contents" aria-label={tr!("file_contents.title")} role="navigation">
				<div class="ed-contents-title">{tr!("file_contents.title")}</div>
				<div ref={&mut list} class="ed-contents-list" role="tree" tabindex="0"
					aria-label={tr!("file_contents.title")} />
				<div ref={&mut empty} class="ed-contents-empty" hidden>{tr!("file_contents.empty")}</div>
			</div>
		);
		ui.set_state(list, List::default());
		ui.set_attr(list, "aria-busy", "true");
		let stride = ui.zoom_of(parent).window(row_height);
		let rows = VirtualList::mount(
			ui,
			list,
			stride,
			"",
			"ed-contents-row",
			move |ui, row| {
				ui.set_attr(row, "role", "treeitem");
				let label = ui!(retain ui, row => <span class="ed-contents-label"/>);
				Row { list, label }
			},
			fill,
		);
		ui.set_attr(rows.el, "role", "presentation");
		ui.on(list, EventKind::PointerDown, |_, ev| {
			ev.keep_focus();
			ev.stop();
		});
		ui.on(list, EventKind::Click, move |ui, ev| {
			if let Some(index) = rows.row_at(ui, ev.target) {
				jump(ui, file, index);
			}
		});
		ui.on(list, EventKind::KeyDown, move |ui, ev| list_key(ui, file, list, rows, ev));
		Self { root, list, rows, empty, version: None, due: None, job: None }
	}

	/// Lists `doc`'s headings once its edits rest and a worker has read them;
	/// true when they landed now. A newer edit supersedes an in-flight read.
	fn read(&mut self, ui: &mut UiDocument, doc: &Document, wake: &Wake) -> bool {
		let due = match self.due {
			Some((version, due)) if version == doc.version => due,
			last => {
				// The first read, as the list opens, has no edits to wait out.
				let due = if last.is_some() {
					ui.now + REST_MS
				} else {
					ui.now
				};
				self.due = Some((doc.version, due));
				self.job = None;
				if due > ui.now {
					ui.wake_at(due);
				}
				due
			},
		};
		let Some(job) = &self.job else {
			if ui.now >= due {
				self.job = Some(work::spawn(Read(doc.text.clone()), wake.clone()));
			}
			return false;
		};
		// The one result can land before the task counts as finished.
		let mut entries = None;
		job.drain(|result| entries = Some(result));
		let Some(entries) = entries else {
			return false;
		};
		self.job = None;
		let n = entries.len();
		ui.set_attr(self.empty, "hidden", n != 0);
		// The list itself stays: it may hold the keyboard, and Escape closes
		// the outline from it.
		ui.toggle_class(self.root, "empty", n == 0);
		ui.remove_attr(self.list, "aria-busy");
		self.rows.set_len(ui, n);
		if let Some(list) = ui.state_mut::<List>(self.list) {
			list.entries = entries;
			list.cursor = list.cursor.min(n.saturating_sub(1));
		}
		self.version = Some(doc.version);
		true
	}

	/// Publishes only current headings and follows the editor's caret without
	/// taking its focus.
	fn sync(&mut self, ui: &mut UiDocument, doc: &Document, head: Option<usize>, wake: &Wake) {
		let first = self.version.is_none();
		let updated = self.version != Some(doc.version);
		if updated && !self.read(ui, doc, wake) {
			return;
		}
		// A list the keyboard opened has its focus before its headings: it too
		// starts at the caret's section.
		let navigating = !first && ui.focused() == Some(self.list);
		let Some(list) = ui.state_mut::<List>(self.list) else {
			return;
		};
		let current = head.and_then(|head| {
			list
				.entries
				.partition_point(|entry| entry.heading.offset <= head)
				.checked_sub(1)
		});
		let old = list.current;
		if !updated && old == current {
			return;
		}
		list.current = current;
		let old_cursor = list.cursor;
		if !navigating {
			list.cursor = current.unwrap_or(0);
		}
		let cursor = (!list.entries.is_empty()).then_some(list.cursor);
		if updated {
			self.rows.refill(ui, fill);
		} else {
			for i in [old, current, Some(old_cursor), cursor]
				.into_iter()
				.flatten()
			{
				mark_at(ui, self.list, self.rows, i);
			}
		}
		if updated || !navigating {
			set_cursor(ui, self.list, self.rows, cursor);
		}
	}
}

struct Read(Rope);

impl work::Task for Read {
	type Out = Vec<Entry>;

	fn run(&mut self, _: &work::Budget, out: &mut Vec<Self::Out>) -> bool {
		let mut levels = [0; 6];
		let mut depth = 0u8;
		let entries = headings(&self.0.to_string())
			.into_iter()
			.map(|heading| {
				while depth != 0 && levels[usize::from(depth - 1)] >= heading.level {
					depth -= 1;
				}
				levels[usize::from(depth)] = heading.level;
				let entry = Entry { heading, depth };
				depth += 1;
				entry
			})
			.collect();
		out.push(entries);
		true
	}
}

fn row_id(list: NodeId, index: usize) -> String {
	format!("contents-{list:?}-{index}")
}

fn fill(ui: &mut UiDocument, node: NodeId, row: &mut Row, index: usize) {
	let Some(list) = ui.state::<List>(row.list) else {
		return;
	};
	let Some(entry) = list.entries.get(index) else {
		return;
	};
	let name = if entry.heading.title.trim().is_empty() {
		tr!("file_contents.untitled")
	} else {
		Cow::Owned(entry.heading.title.clone())
	};
	let depth = entry.depth;
	let current = list.current == Some(index);
	let key = list.cursor == index;
	ui.set_text(row.label, &name);
	ui.set_attr(node, "id", row_id(row.list, index));
	ui.set_attr(node, "aria-level", (depth + 1).to_string());
	ui.set_style(
		row.label,
		InlineStyle::default().with(P::PaddingLeft, 8.0 + 12.0 * f32::from(depth)),
	);
	mark(ui, node, current, key);
}

fn mark_at(ui: &mut UiDocument, list: NodeId, rows: VirtualList, index: usize) {
	if let (Some(node), Some(list)) = (rows.node(ui, index), ui.state::<List>(list)) {
		let current = list.current == Some(index);
		let key = list.cursor == index;
		mark(ui, node, current, key);
	}
}

fn mark(ui: &mut UiDocument, node: NodeId, current: bool, key: bool) {
	ui.set_attr(node, "aria-current", if current { "location" } else { "false" });
	ui.toggle_class(node, "cur", current);
	ui.toggle_class(node, "key", key);
}

fn set_cursor(ui: &mut UiDocument, list: NodeId, rows: VirtualList, cursor: Option<usize>) {
	rows.pin(ui, cursor);
	if let Some(cursor) = cursor {
		ui.set_attr(list, "aria-activedescendant", row_id(list, cursor));
		rows.reveal(ui, cursor, ScrollBlock::Nearest);
	} else {
		ui.remove_attr(list, "aria-activedescendant");
	}
}

fn list_key(ui: &mut UiDocument, file: NodeId, list: NodeId, rows: VirtualList, ev: &mut Event) {
	let Some(key) = ev.key else { return };
	if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
		return;
	}
	if key == Key::Escape {
		FileHandle::from_root(file).with_view(ui, |ui, view| view.dismiss_contents(ui));
	} else {
		let Some(state) = ui.state_mut::<List>(list) else {
			return;
		};
		let Some(last) = state.entries.len().checked_sub(1) else {
			return;
		};
		let next = match key {
			Key::Up => state.cursor.saturating_sub(1),
			Key::Down => (state.cursor + 1).min(last),
			Key::Home => 0,
			Key::End => last,
			Key::Enter | Key::Space => {
				let index = state.cursor;
				// The Enter that opened the list may still be held down.
				if !ev.repeat {
					jump(ui, file, index);
				}
				ev.prevent();
				ev.stop();
				return;
			},
			_ => return,
		};
		let old = state.cursor;
		state.cursor = next;
		mark_at(ui, list, rows, old);
		mark_at(ui, list, rows, next);
		set_cursor(ui, list, rows, Some(next));
	}
	ev.prevent();
	ev.stop();
}

/// Puts the caret at heading `index` and the keyboard in the text.
fn jump(ui: &mut UiDocument, file: NodeId, index: usize) {
	let moved = FileHandle::from_root(file)
		.with(ui, |ui, view, doc| {
			let (Some(doc), Some(pane)) = (doc, &view.contents) else {
				return false;
			};
			if pane.version != Some(doc.version) {
				return false;
			}
			let Some(offset) = ui
				.state::<List>(pane.list)
				.and_then(|list| list.entries.get(index))
				.map(|entry| entry.heading.offset)
			else {
				return false;
			};
			let moved = match view.mode {
				Mode::Rendered => view
					.views
					.markdown
					.and_then(|md| md.with_view(ui, |ui, md| md.goto(ui, doc, offset))),
				Mode::Source => view
					.views
					.code
					.and_then(|code| code.with_view(ui, |ui, code| code.goto_byte(ui, doc, offset))),
				_ => None,
			};
			if moved.is_some() && !view.touch.on {
				view.focus(ui);
			}
			moved.is_some()
		})
		.unwrap_or(false);
	// The views place a caret they are told to without reporting it.
	if moved {
		ui.emit(file, EditorAction::SelectionChanged);
	}
}

impl FileView {
	/// Whether the shown view is Markdown text, which the outline lists.
	fn shows_markdown(&self) -> bool {
		self.kind == Kind::Markdown && matches!(self.mode, Mode::Rendered | Mode::Source)
	}

	/// Keeps the toolbar toggle scoped to Markdown text views. It mounts
	/// hidden: [`Self::sync_contents`] shows it once the text is known to
	/// have an outline.
	pub(super) fn sync_contents_button(&mut self, ui: &mut UiDocument) {
		if !self.shows_markdown() {
			self.show_contents_button(ui, false);
			return;
		}
		if self.head.contents.is_some() {
			return;
		}
		let button = IconButton::default()
			.icon(Icon::ListTree)
			.label(tr!("file_contents.title"))
			.mount_in(ui, self.head.actions);
		ui.add_class(button, "ed-contents-toggle");
		ui.set_attr(button, "aria-expanded", "false");
		ui.set_attr(button, "hidden", true);
		let file = self.root;
		ui.on(button, EventKind::PointerDown, |_, ev| {
			ev.keep_focus();
			ev.stop();
		});
		ui.on(button, EventKind::Click, move |ui, ev| {
			// A press by pointer leaves the keyboard in the text; one by key or
			// assistive technology (no click count) goes on in the list.
			let keyed = ev.clicks == 0;
			FileHandle::from_root(file).with_view(ui, |ui, view| {
				if view.contents.is_some() {
					view.dismiss_contents(ui);
				} else {
					let row_height = if view.touch.on { 44.0 } else { ROW };
					let pane = Pane::mount(ui, view.frame.body, file, row_height);
					if keyed {
						ui.focus(pane.list);
					}
					view.contents = Some(pane);
					ui.add_class(view.frame.body, "contents-open");
					ui.set_attr(button, "aria-expanded", "true");
				}
			});
		});
		self.head.contents = Some(button);
	}

	/// Per frame: offers the outline while `doc` is small enough to have one,
	/// and keeps an open one on `doc` and the caret.
	pub(super) fn sync_contents(&mut self, ui: &mut UiDocument, doc: &Document) {
		self.show_contents_button(ui, self.shows_markdown() && doc.text.len() <= SOURCE_MAX);
		if self.contents.is_none() {
			return;
		}
		let head = match self.mode {
			// The caret the view keeps: its selection maps to the source by
			// parsing the block around it.
			Mode::Rendered => self
				.views
				.markdown
				.and_then(|md| md.view(ui))
				.map(crate::markdown::MarkdownEditor::head),
			_ => self.text_selection(ui).map(|(sel, _)| sel.head),
		};
		if let Some(pane) = &mut self.contents {
			pane.sync(ui, doc, head, &self.waker);
		}
	}

	/// Shows or hides the toggle; the outline goes with it.
	fn show_contents_button(&mut self, ui: &mut UiDocument, on: bool) {
		let Some(button) = self.head.contents else {
			return;
		};
		if ui.attr(button, "hidden").is_none() == on {
			return;
		}
		ui.set_attr(button, "hidden", !on);
		// The bar's other parts share the room it takes.
		self.head.fitting.widths = None;
		if !on {
			self.dismiss_contents(ui);
		}
	}

	/// Whether the keyboard is in the outline's list.
	pub(super) fn contents_focused(&self, ui: &UiDocument) -> bool {
		self
			.contents
			.as_ref()
			.is_some_and(|pane| ui.focused() == Some(pane.list))
	}

	/// Closes the outline, handing the keyboard back to the text if the list
	/// had it.
	fn dismiss_contents(&mut self, ui: &mut UiDocument) {
		let focused = self.contents_focused(ui);
		self.close_contents(ui);
		if focused {
			self.focus(ui);
		}
	}

	/// Dismisses the outline and drops its pending snapshot when switching
	/// files.
	pub(super) fn close_contents(&mut self, ui: &mut UiDocument) {
		if let Some(pane) = self.contents.take() {
			ui.remove(pane.root);
			ui.remove_class(self.frame.body, "contents-open");
			if let Some(button) = self.head.contents {
				ui.set_attr(button, "aria-expanded", "false");
			}
		}
	}
}
