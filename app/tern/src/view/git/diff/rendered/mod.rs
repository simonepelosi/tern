//! A Markdown file's change rendered, in place of the rows while Rendered
//! Markdown is on.
//!
//! Both sides are drawn as documents ([`MarkdownView`]), the blocks and
//! words that changed marked; the setting is
//! [`diff_markdown_rendered`](stencil_git::settings::GitSettings::diff_markdown_rendered).
//!
//! [`align`] works out the steps from the old side's blocks to the new
//! side's. Unified, as GitHub draws rendered prose diffs, the new document
//! is the column holding both versions: each removed block of the old one is
//! moved in where it stood, struck; an edited block is its new version with
//! its removed words (`del.rd-x`, struck, formatting kept) put back where
//! they stood beside its added ones (`.rd-w`), a code block's removed lines
//! and a table's removed rows likewise (`.rd-x`) beside the added ones
//! (`.rd-l`), and a table row edited in place by word; a rewrite shows its
//! old version struck above its new one. A bar in the gutter marks each
//! changed top-level block: added, removed or edited (`.rd-mod`). Side by
//! side, each top-level block is a row of its old and new version, a side
//! without one hatched; removed blocks wear the deletion tint, added ones the
//! addition tint, and an edited block both, its changed words or lines a
//! tier stronger, as the rows mark theirs.
//!
//! The view is built from both sides of the file whole: its text at the
//! diff's new side and the version it is compared with (the old side), read
//! for each diff the body shows ([`RepoSession::load_whole_file`]; a side
//! the file is missing from is empty). Both are parsed and aligned off the
//! UI thread ([`Align`]); until then the rows show, or the last drawing of
//! the same file. It is kept while the same diff shows in the same layout,
//! and drawn again where the reader was ([`Anchor`]): a new revision after
//! a save, find closing, the toggle. The header's change navigation steps
//! through the marked changes ([`step`]); line picking, comments and find
//! stay with the rows, which show while find is open.
//!
//! **DOM.** `.kd-view` holds `div.kd-rd` (the scroller) beside the rows,
//! shown while the surface (`.kd`) has `.rd`. Unified, it holds
//! `div.kd-rd-col > div.md`; side by side, `div.kd-rd-grid` of
//! `div.kd-rd-row > div.md.kd-rd-o + div.md.kd-rd-n` (`.kd-rd-none` for a
//! missing side). Both scale with the diff text size (`--kd-mdz`).

mod align;

use std::{path::Path, rc::Rc, sync::Arc};

use stencil_code::work;
use stencil_filetype::FileType;
use stencil_git::{
	model::FileDoc,
	repo::{Open, OpenMode, RepoSession},
};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_markdown::{BlockKind, BlockSpan, Definitions, Options, SourceMap, parse_mapped};
use stencil_markdown_view::{MarkdownHandle, MarkdownView};
use stencil_ui::{Document, NodeId, NodeKind, ScrollBlock, Tag};

use self::align::{Detail, Edit, Place, Side, Step};
use super::{nodes, open, split, surface, surface_mut};
use crate::view::Tern;

/// Sides larger than this (bytes, together) show as rows only.
const MAX_BYTES: usize = 2 << 20;

/// A git block's rendered Markdown diff.
#[derive(Default)]
pub struct Rendered {
	/// The scroller (`div.kd-rd`), mounted on first use.
	host:      Option<NodeId>,
	/// What the view shows: the body's revision, whether side by side, and
	/// whether it is a whole-file preview (`OpenMode::File`).
	key:       Option<(u64, bool, bool)>,
	/// The file it shows.
	path:      String,
	/// What holds its top-level blocks: unified, the document; side by side,
	/// the grid of rows.
	level:     Option<NodeId>,
	/// The two sides' views, kept for their code highlighting; their
	/// elements are moved into the layout.
	views:     Vec<MarkdownHandle>,
	/// Each marked change's first element, in order.
	changes:   Vec<NodeId>,
	/// The change last stepped to, 1-based (0: none yet).
	cur:       usize,
	/// The body's revision whose sides were asked for.
	asked:     Option<u64>,
	/// The sides of the body's revision, as far as they got.
	sides:     Option<(u64, Sides)>,
	/// Where the reader was in the view last drawn.
	anchor:    Option<Anchor>,
	/// The file whose next view lands on its last change ([`land_last`]).
	land_last: Option<String>,
	/// The file whose sides last showed as rows (unreadable, binary or too
	/// large): no eye or switch offers it ([`offered`]).
	rows:      Option<String>,
}

/// A diff's two sides, as far as the rendered view got with them.
enum Sides {
	/// They show as rows: unreadable, binary or too large.
	Rows,
	/// Their texts (old, new), being aligned off the UI thread.
	Aligning(Arc<[String; 2]>, work::Handle<Aligned>),
	/// Their texts and alignment.
	Aligned(Arc<[String; 2]>, Rc<Aligned>),
}

/// Both sides parsed and aligned ([`Align`]).
struct Aligned {
	/// Each side's source map (old, new).
	maps:  [SourceMap; 2],
	/// The steps from the old side's blocks to the new side's.
	steps: Vec<Step>,
}

/// Parses both sides of a diff (old, new) with their source maps and aligns
/// them, off the UI thread: what is left on it is mounting the views.
struct Align(Arc<[String; 2]>);

impl work::Task for Align {
	type Out = Aligned;

	fn run(&mut self, _budget: &work::Budget, out: &mut Vec<Aligned>) -> bool {
		let [old, new] = &*self.0;
		let (opts, defs) = (Options::default(), Definitions::default());
		let maps = [parse_mapped(old, &opts, &defs).1, parse_mapped(new, &opts, &defs).1];
		let steps = align::align(&Side::new(old, &maps[0]), &Side::new(new, &maps[1]));
		out.push(Aligned { maps, steps });
		true
	}
}

/// Where the reader was in a rendered view, for the same file's next one.
struct Anchor {
	/// The file.
	path:  String,
	/// Side by side.
	split: bool,
	/// The top-level block at the top of the scroller (its index), how far
	/// past its top the scroller was, and its height (px).
	top:   (usize, f32, f32),
	/// The top-level block holding the change last stepped to.
	cur:   Option<usize>,
}

/// Whether `path` names a Markdown file.
fn is_markdown(path: &str) -> bool {
	FileType::from_path(Path::new(path)) == Some(FileType::Markdown)
}

/// Whether `open` can show rendered: a Markdown file's diff or whole-file
/// view that is text.
pub fn renders(open: &Open) -> bool {
	if !is_markdown(&open.request.path) {
		return false;
	}
	match open.mode {
		OpenMode::Diff => open.diff().is_none_or(|d| d.assets.is_none() && !d.binary),
		OpenMode::File => open
			.file
			.as_ref()
			.is_none_or(|f| !f.binary && f.text.len() <= MAX_BYTES),
		OpenMode::History => false,
	}
}

/// Whether block `id`'s open file can show rendered ([`renders`]): not
/// once its sides showed as rows (unreadable, binary or too large), so the
/// eye and the View sheet's switch offer only what they can draw.
pub fn offered(app: &Tern, id: u64) -> bool {
	open(app, id).is_some_and(|o| {
		renders(o)
			&& surface(app, id).is_none_or(|d| d.rendered.rows.as_ref() != Some(&o.request.path))
	})
}

/// Whether block `id` is to show its diff or file rendered: the setting is on,
/// its open file is Markdown ([`renders`]), inline editing is not active or
/// pending, and find is closed (it searches the rows, or the file's source,
/// which show while it is open).
fn wanted(app: &Tern, id: u64) -> bool {
	on(app)
		&& !super::editor::is_editing_or_pending(app, id)
		&& open(app, id).is_some_and(|o| {
			let finding = if o.mode == OpenMode::File {
				super::editor::find_bar(app, id).is_some()
			} else {
				o.search.is_some()
			};
			renders(o) && !finding
		})
}

/// Whether Markdown diffs show rendered (the setting).
pub const fn on(app: &Tern) -> bool {
	app.session.settings.git.diff_markdown_rendered
}

/// Whether block `id` shows its diff rendered.
pub fn shown(app: &Tern, id: u64) -> bool {
	surface(app, id).is_some_and(|d| d.rendered.key.is_some())
}

/// Whether block `id`'s rendered view stays as it is (`git wait`): not
/// wanted, or drawn for the body's revision, or left as rows for it.
pub fn settled(app: &Tern, id: u64) -> bool {
	if !wanted(app, id) {
		return true;
	}
	surface(app, id).is_some_and(|d| {
		let revision = d.body.revision();
		d.rendered.key.is_some_and(|(drawn, ..)| drawn == revision)
			|| matches!(&d.rendered.sides, Some((rev, Sides::Rows)) if *rev == revision)
	})
}

/// Flips Rendered Markdown (the header's eye, the palette).
pub fn toggle(app: &mut Tern, _id: u64) {
	set(app, !on(app));
}

/// Turns Rendered Markdown on or off (persisted).
pub fn set(app: &mut Tern, on: bool) {
	let settings = &mut app.session.settings.git;
	if settings.diff_markdown_rendered != on {
		settings.diff_markdown_rendered = on;
		app.session.save_settings();
		app.render();
	}
}

/// Where block `id`'s rendered view of the body's revision stands.
enum Ready {
	/// Its sides are being read or aligned.
	Pending,
	/// It shows as rows.
	Rows,
	/// It can be drawn: the sides' texts and their alignment.
	Drawn(Arc<[String; 2]>, Rc<Aligned>),
}

/// Shows block `id`'s diff or whole Markdown file rendered when it should
/// (`diff`: the body shows a diff; `file`: the body shows a whole file),
/// building the view for a new revision or layout; else puts the rows or code
/// view back.
pub(super) fn sync(app: &mut Tern, id: u64, diff: bool, file: Option<&Rc<FileDoc>>) {
	let Some(n) = nodes(app, id) else {
		return;
	};
	let revision = surface(app, id)
		.map(|d| d.body.revision())
		.filter(|_| (diff || file.is_some()) && wanted(app, id));
	let Some(revision) = revision else {
		rows(app, id, n.root);
		return;
	};
	if let Some(file) = file {
		if file.binary || file.text.len() > MAX_BYTES {
			rows(app, id, n.root);
			return;
		}
		let key = (revision, false, true);
		if surface(app, id).is_some_and(|d| d.rendered.key != Some(key)) {
			let text = file.text.to_string();
			build_file(app, id, key, &text);
		}
		app.ui.add_class(n.root, "rd");
		let zoom = f32::from(super::font(app)) / f32::from(crate::settings::DEFAULT_FONT);
		app.ui.style(n.root).var("--kd-mdz", zoom);
		return;
	}
	match ready(app, id, revision) {
		Ready::Drawn(texts, aligned) => {
			let key = (revision, crate::view::diff::splits(app), false);
			if surface(app, id).is_some_and(|d| d.rendered.key != Some(key)) {
				build(app, id, key, &texts, &aligned);
			}
			app.ui.add_class(n.root, "rd");
			let zoom = f32::from(super::font(app)) / f32::from(crate::settings::DEFAULT_FONT);
			app.ui.style(n.root).var("--kd-mdz", zoom);
		},
		// The same file's changed diff is on its way: its last drawing stays
		// until the new one is ready.
		Ready::Pending if showing(app, id) => {},
		Ready::Pending | Ready::Rows => rows(app, id, n.root),
	}
}

/// Puts block `id`'s rows back (`root`: its surface), unmounting its
/// rendered view.
fn rows(app: &mut Tern, id: u64, root: NodeId) {
	app.ui.remove_class(root, "rd");
	clear(app, id);
}

/// Whether block `id`'s rendered view shows its open file (an earlier
/// revision of it).
fn showing(app: &Tern, id: u64) -> bool {
	open(app, id)
		.zip(surface(app, id))
		.is_some_and(|(o, d)| d.rendered.key.is_some() && d.rendered.path == o.request.path)
}

/// Drops block `id`'s rendered view (the rows show).
pub(super) fn reset(app: &mut Tern, id: u64) {
	if let Some(n) = nodes(app, id) {
		app.ui.remove_class(n.root, "rd");
	}
	clear(app, id);
}

/// Unmounts block `id`'s rendered view, keeping its scroller and noting
/// where the reader was ([`Anchor`]).
fn clear(app: &mut Tern, id: u64) {
	let Some((ui, diff)) = split(app, id) else {
		return;
	};
	let r = &mut diff.rendered;
	if r.key.is_none() {
		return;
	}
	let anchor = anchor(ui, r);
	if let Some(host) = r.host {
		while let Some(&child) = ui.children(host).first() {
			ui.remove(child);
		}
	}
	*r = Rendered {
		host: r.host,
		asked: r.asked.take(),
		sides: r.sides.take(),
		anchor,
		land_last: r.land_last.take(),
		rows: r.rows.take(),
		..Rendered::default()
	};
	// The header counts the rows' hunks again.
	super::head::sync(app, id);
}

/// Block `id`'s rendered view of the body's `revision`: asks for both sides
/// whole the first time, aligns them off the UI thread once they arrive
/// ([`Align`]), and can be drawn once [`poll`] took the alignment in.
fn ready(app: &mut Tern, id: u64, revision: u64) -> Ready {
	let Some(r) = surface(app, id).map(|d| &d.rendered) else {
		return Ready::Rows;
	};
	if let Some((rev, sides)) = &r.sides
		&& *rev == revision
	{
		return match sides {
			Sides::Rows => Ready::Rows,
			Sides::Aligning(..) => Ready::Pending,
			Sides::Aligned(texts, aligned) => Ready::Drawn(Arc::clone(texts), Rc::clone(aligned)),
		};
	}
	if r.asked != Some(revision) {
		// The diff changed: both sides are read again.
		super::super::with_repo(app, id, |repo: &mut RepoSession, _| repo.load_whole_file());
		if let Some(d) = surface_mut(app, id) {
			d.rendered.asked = Some(revision);
		}
		return Ready::Pending;
	}
	let answer = open(app, id).and_then(|o| Some((o.request.path.clone(), o.whole.clone()?)));
	let Some((path, answer)) = answer else {
		return Ready::Pending;
	};
	let sides = match answer.ok().as_deref().and_then(texts) {
		Some(texts) => {
			let texts = Arc::new(texts);
			let wake = stencil_thread::Wake::Later(app.session.repos.waker().clone());
			let handle = work::spawn(Align(Arc::clone(&texts)), wake);
			work::drive(&mut app.ui);
			Sides::Aligning(texts, handle)
		},
		// Unreadable, binary or too large: the rows show.
		None => Sides::Rows,
	};
	let as_rows = matches!(sides, Sides::Rows);
	let Some(d) = surface_mut(app, id) else {
		return Ready::Rows;
	};
	let r = &mut d.rendered;
	r.sides = Some((revision, sides));
	if as_rows {
		r.rows = Some(path);
	} else if r.rows.as_ref() == Some(&path) {
		r.rows = None;
	}
	if as_rows { Ready::Rows } else { Ready::Pending }
}

/// Takes in block `id`'s alignment once worked out off the UI thread, to
/// draw it.
pub(super) fn poll(app: &mut Tern, id: u64) {
	let Some((_, sides)) = surface_mut(app, id).and_then(|d| d.rendered.sides.as_mut()) else {
		return;
	};
	let Sides::Aligning(texts, handle) = sides else {
		return;
	};
	let mut aligned = None;
	if !handle.drain(|a| aligned = Some(a)) {
		return;
	}
	let texts = Arc::clone(texts);
	*sides = aligned.map_or(Sides::Rows, |a| Sides::Aligned(texts, Rc::new(a)));
	app.render();
}

/// `file`'s old side (the version it is compared with; none: every line
/// added) and its text, unless binary or too large.
fn texts(file: &FileDoc) -> Option<[String; 2]> {
	let old = file.bases.index.as_ref().or(file.bases.head.as_ref());
	let size = file.text.len() + old.map_or(0, stencil_textbuf::Rope::len);
	(!file.binary && size <= MAX_BYTES)
		.then(|| [old.map_or_default(ToString::to_string), file.text.to_string()])
}

/// Builds block `id`'s rendered preview for a whole Markdown file
/// (`OpenMode::File`).
fn build_file(app: &mut Tern, id: u64, key: (u64, bool, bool), text: &str) {
	let _span = tracing::trace_span!("file_rendered", id, bytes = text.len()).entered();
	let label = tr!("git.diff_head.rendered_markdown");
	let path = open(app, id).map_or_default(|o| o.request.path.clone());
	let Some(view) = nodes(app, id).map(|n| n.view(&app.ui)) else {
		return;
	};
	clear(app, id);
	let Some((ui, diff)) = split(app, id) else {
		return;
	};
	let host = *diff.rendered.host.get_or_insert_with(|| {
		let host = ui.create(Tag::Div);
		ui.add_class(host, "kd-rd");
		ui.set_attr(host, "tabindex", "0");
		ui.set_attr(host, "role", "document");
		ui.set_attr(host, "aria-label", label.into_owned());
		ui.append(view, host);
		let _ = stencil_kit::Scrollbar::attach(ui, view, host);
		host
	});
	let col = ui.create(Tag::Div);
	ui.add_class(col, "kd-rd-col");
	ui.append(host, col);
	let md_view = MarkdownView::default().source(text).mount(ui, col);
	let level = md_view.root;
	let r = &mut diff.rendered;
	r.key = Some(key);
	r.level = Some(level);
	r.views = vec![md_view];
	r.changes.clear();
	let anchor = r.anchor.take().filter(|a| a.path == path && !a.split);
	r.path = path;
	r.cur = 0;
	if let Some(anchor) = anchor {
		restore(ui, host, level, anchor.top);
	} else {
		ui.scroll_to(host, 0.0, 0.0, stencil_ui::ScrollBehavior::Instant);
	}
	super::head::sync(app, id);
}

/// Builds block `id`'s rendered view for `key` of `texts` (old, new),
/// `aligned` off the UI thread.
fn build(app: &mut Tern, id: u64, key: (u64, bool, bool), texts: &[String; 2], aligned: &Aligned) {
	let [old, new] = texts;
	let _span = tracing::trace_span!("diff_rendered", id, bytes = old.len() + new.len()).entered();
	let label = tr!("git.diff_head.rendered_markdown");
	let path = open(app, id).map_or_default(|o| o.request.path.clone());
	let Some(view) = nodes(app, id).map(|n| n.view(&app.ui)) else {
		return;
	};
	clear(app, id);
	let Some((ui, diff)) = split(app, id) else {
		return;
	};
	let host = *diff.rendered.host.get_or_insert_with(|| {
		let host = ui.create(Tag::Div);
		ui.add_class(host, "kd-rd");
		ui.set_attr(host, "tabindex", "0");
		ui.set_attr(host, "role", "document");
		ui.set_attr(host, "aria-label", label.into_owned());
		ui.append(view, host);
		let _ = stencil_kit::Scrollbar::attach(ui, view, host);
		host
	});
	let (_, split_layout, _) = key;
	let (old_side, new_side) = (Side::new(old, &aligned.maps[0]), Side::new(new, &aligned.maps[1]));
	let steps = &aligned.steps;

	// Both documents, drawn whole; their blocks move into the layout.
	let old_view = MarkdownView::default().source(old.as_str()).mount(ui, host);
	let new_view = MarkdownView::default().source(new.as_str()).mount(ui, host);
	let sides = [Drawn::new(ui, &old_view, &old_side), Drawn::new(ui, &new_view, &new_side)];

	// Find every element first: marking words splits text nodes, and the
	// views find text by walking them.
	let mut marks = Marks { merge: !split_layout, ..Marks::default() };
	marks.walk(ui, &sides, steps, true);
	let changes = marks.apply(ui);
	let els = &marks.els;

	let level = if split_layout {
		let grid = lay_split(ui, host, els, steps);
		ui.remove(old_view.root);
		ui.remove(new_view.root);
		grid
	} else {
		let col = ui.create(Tag::Div);
		ui.add_class(col, "kd-rd-col");
		ui.append(host, col);
		ui.append(col, new_view.root);
		interleave(ui, els, &marks.merged, steps, Some(new_view.root));
		bar_cards(ui, new_view.root);
		ui.remove(old_view.root);
		new_view.root
	};

	let r = &mut diff.rendered;
	r.key = Some(key);
	r.level = Some(level);
	r.views = vec![old_view, new_view];
	r.changes = changes;
	// Back where the reader was: stepping back into the file from the next
	// one's first change, on its last; drawing the same file again, where
	// its last drawing left them; else at the top.
	let land_last = r.land_last.take().is_some_and(|p| p == path);
	let anchor = r
		.anchor
		.take()
		.filter(|a| a.path == path && a.split == split_layout);
	r.path = path;
	r.cur = 0;
	if let Some(&last) = r.changes.last().filter(|_| land_last) {
		r.cur = r.changes.len();
		ui.scroll_into_view(last, ScrollBlock::Center);
	} else if let Some(anchor) = anchor {
		let doc: &Document = ui;
		r.cur = anchor.cur.map_or(0, |at| {
			r.changes
				.iter()
				.rposition(|&el| top_index(doc, level, el).is_some_and(|top| top <= at))
				.map_or(0, |i| i + 1)
		});
		restore(ui, host, level, anchor.top);
	} else {
		ui.scroll_to(host, 0.0, 0.0, stencil_ui::ScrollBehavior::Instant);
	}
	// The header counts the marked changes.
	super::head::sync(app, id);
}

/// Where the reader is in rendered view `r`, shown: the top-level block at
/// the top of its scroller and the one holding the change last stepped to.
fn anchor(ui: &Document, r: &Rendered) -> Option<Anchor> {
	let (host, level, (_, split, _)) = (r.host?, r.level?, r.key?);
	let at = ui.node(host).scroll[1];
	let top = ui
		.children(level)
		.iter()
		.enumerate()
		.find_map(|(i, &block)| {
			let (y, height) = (ui.offset_in(block, host).y, ui.box_size(block).h);
			(y + height > at).then_some((i, at - y, height))
		})?;
	let cur = r
		.cur
		.checked_sub(1)
		.and_then(|i| r.changes.get(i))
		.and_then(|&el| top_index(ui, level, el));
	Some(Anchor { path: r.path.clone(), split, top, cur })
}

/// Scrolls `host` to `top` ([`Anchor::top`]) once its new layout is known:
/// the same top-level block of `level`, as far into it (the same share of
/// it when its height changed).
fn restore(ui: &mut Document, host: NodeId, level: NodeId, top: (usize, f32, f32)) {
	let (i, past, height) = top;
	ui.after_layout(host, move |doc| {
		let blocks = doc.children(level);
		let Some(&block) = blocks.get(i).or_else(|| blocks.last()) else {
			return;
		};
		let (y, now) = (doc.offset_in(block, host).y, doc.box_size(block).h);
		let past = if height > 0.0 && (0.0..=height).contains(&past) {
			past / height * now
		} else {
			past
		};
		doc.scroll_to(host, 0.0, y + past, stencil_ui::ScrollBehavior::Instant);
	});
}

/// The index of the child of `level` that holds `el`.
fn top_index(ui: &Document, level: NodeId, el: NodeId) -> Option<usize> {
	let mut at = el;
	while let Some(parent) = ui.parent(at) {
		if parent == level {
			return ui.children(level).iter().position(|&child| child == at);
		}
		at = parent;
	}
	None
}

/// Block `id`'s next rendered view of its open file lands on its last
/// change: stepping back into the file from the next one's first change,
/// as its rows land on their last hunk.
pub fn land_last(app: &mut Tern, id: u64) {
	let path = open(app, id).map(|o| o.request.path.clone());
	if let Some(d) = surface_mut(app, id) {
		d.rendered.land_last = path;
	}
}

/// One side's drawn document: where each of its blocks is drawn.
struct Drawn<'a> {
	/// The view.
	view:    &'a MarkdownHandle,
	/// The parse it was diffed by.
	side:    &'a Side<'a>,
	/// The top-level blocks' elements, by block.
	tops:    HashMap<u32, NodeId>,
	/// The top-level blocks' elements.
	top_els: HashSet<NodeId>,
}

impl<'a> Drawn<'a> {
	/// `view`, drawing `side`.
	fn new(ui: &Document, view: &'a MarkdownHandle, side: &'a Side<'a>) -> Self {
		let sections = view.sections();
		let top = side.top();
		let tops: HashMap<u32, NodeId> = if sections.len() == top.len() {
			top.iter()
				.zip(sections)
				.map(|(&b, &(_, el))| (b, el))
				.collect()
		} else {
			// The view drew a different number of blocks: find each by its
			// first byte.
			top.iter()
				.filter_map(|&b| {
					let at = side.block(b).span.start as usize;
					view.source_element(ui, at).map(|el| (b, el))
				})
				.collect()
		};
		let top_els = tops.values().copied().collect();
		Self { view, side, tops, top_els }
	}

	/// The element drawing block `i`: a top-level block's own, a list
	/// item's `li`, else the nearest element of its kind around its first
	/// text, else its parent's.
	fn element(&self, ui: &Document, i: u32) -> Option<NodeId> {
		if let Some(&el) = self.tops.get(&i) {
			return Some(el);
		}
		let block = self.side.block(i);
		let at = self.side.first_text(i);
		let found = match &block.kind {
			BlockKind::ListItem { .. } => at
				.and_then(|at| self.view.source_row(at))
				.map(|(_, el)| el)
				.filter(|&el| tag(ui, el) == Some(Tag::Li)),
			kind => at
				.and_then(|at| self.view.text_pos(ui, at, false))
				.and_then(|pos| {
					ui.inclusive_ancestors(pos.node)
						.take_while(|n| !self.top_els.contains(n))
						.find(|&n| fits(ui, n, kind))
				}),
		};
		found.or_else(|| {
			(block.parent != BlockSpan::ROOT)
				.then(|| self.element(ui, block.parent))
				.flatten()
		})
	}

	/// The element drawing source line `line` of a code block or table:
	/// the code line or table row holding its first character.
	fn row(&self, ui: &Document, line: &std::ops::Range<usize>) -> Option<NodeId> {
		let (_, el) = self.view.source_row(self.side.text_in(line)?)?;
		ui.contains(el).then_some(el)
	}
}

/// Node `n`'s tag; `None` for text.
fn tag(ui: &Document, n: NodeId) -> Option<Tag> {
	match &ui.node(n).kind {
		NodeKind::Element(tag) => Some(*tag),
		NodeKind::Text(_) => None,
	}
}

/// Whether element `n` is what draws a block of `kind`.
fn fits(ui: &Document, n: NodeId, kind: &BlockKind) -> bool {
	let Some(t) = tag(ui, n) else {
		return false;
	};
	match kind {
		BlockKind::Paragraph => t == Tag::P || ui.has_class(n, "li-t"),
		BlockKind::Heading { .. } => matches!(t, Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4),
		BlockKind::Quote => t == Tag::Blockquote,
		BlockKind::List { .. } => matches!(t, Tag::Ul | Tag::Ol),
		BlockKind::ListItem { .. } => t == Tag::Li,
		BlockKind::Code { .. } => t == Tag::Div && ui.has_class(n, "code"),
		BlockKind::Table { .. } => t == Tag::Div && ui.has_class(n, "tbl"),
		_ => false,
	}
}

/// What the steps mark, found before anything changes.
#[derive(Default)]
struct Marks {
	/// One document shows both versions (unified): an edited block's
	/// removed words and lines move into its new version.
	merge:  bool,
	/// Elements and the class they take: `rd-ins` added, `rd-del` removed,
	/// `rd-mod` edited (its new version holding both).
	blocks: Vec<(NodeId, &'static str)>,
	/// Code lines and table rows marked (`rd-l`).
	lines:  Vec<NodeId>,
	/// Text ranges marked, by side (old, new) and text node.
	words:  [HashMap<NodeId, Vec<Piece>>; 2],
	/// The removed runs moving into their block's new version.
	runs:   Vec<Run>,
	/// Where removed runs go, by new text node: the byte and the run.
	points: HashMap<NodeId, Vec<(usize, usize)>>,
	/// Removed code lines and table rows moving into their block's new
	/// version: the line, and the new line it goes before (`true`) or after.
	moves:  Vec<(NodeId, NodeId, bool)>,
	/// The old blocks merged into their new version (not laid out).
	merged: HashSet<u32>,
	/// Each change's first element, in order.
	firsts: Vec<NodeId>,
	/// Every block's element, by side and block.
	els:    Els,
}

/// Blocks' elements, by side (old, new) and block.
type Els = [HashMap<u32, NodeId>; 2];

/// A text range to mark in a text node: bytes into its text, and for a
/// piece of a removed run moving into the new version, the run and the
/// piece's place in it.
struct Piece {
	/// The bytes.
	range: std::ops::Range<usize>,
	/// The run and the piece's order in it.
	run:   Option<(usize, usize)>,
}

/// A removed run moving into its block's new version.
struct Run {
	/// Its marks once split off, with their order in it.
	spans: Vec<(usize, NodeId)>,
	/// Whether it takes a space before it and after it.
	space: (bool, bool),
}

impl Marks {
	/// The element of block `i` on side `s` (0 old, 1 new), found once.
	fn el(&mut self, ui: &Document, sides: &[Drawn<'_>; 2], s: usize, i: u32) -> Option<NodeId> {
		if let Some(&el) = self.els[s].get(&i) {
			return Some(el);
		}
		let el = sides[s].element(ui, i)?;
		self.els[s].insert(i, el);
		Some(el)
	}

	/// Finds what `steps` mark (and every element the layout moves);
	/// `top`: the document's top level.
	fn walk(&mut self, ui: &Document, sides: &[Drawn<'_>; 2], steps: &[Step], top: bool) {
		for step in steps {
			match step {
				Step::Same { old, new } => {
					self.el(ui, sides, 0, *old);
					self.el(ui, sides, 1, *new);
				},
				Step::Removed(o) => {
					if let Some(el) = self.el(ui, sides, 0, *o) {
						self.blocks.push((el, "rd-del"));
						self.firsts.push(el);
					}
				},
				Step::Added(n) => {
					if let Some(el) = self.el(ui, sides, 1, *n) {
						self.blocks.push((el, "rd-ins"));
						self.firsts.push(el);
					}
				},
				Step::Changed { old, new, detail } => {
					let a = self.el(ui, sides, 0, *old);
					let b = self.el(ui, sides, 1, *new);
					if self.merge
						&& let Some(b) = b
						&& self.merges(ui, sides, b, detail)
					{
						self.merged.insert(*old);
						self.blocks.push((b, "rd-mod"));
						self.firsts.push(b);
						continue;
					}
					if let Some(el) = a.or(b) {
						self.firsts.push(el);
					}
					self.blocks.extend(a.map(|el| (el, "rd-del")));
					self.blocks.extend(b.map(|el| (el, "rd-ins")));
					// Unified, a block that does not merge reads as rewritten:
					// its old version struck whole above its new one.
					if !self.merge {
						self.mark_both(ui, sides, detail);
					}
				},
				Step::Nested { old, new, steps } => {
					self.el(ui, sides, 0, *old);
					let b = self.el(ui, sides, 1, *new);
					if self.merge && top {
						// Its bar in the gutter.
						self.blocks.extend(b.map(|el| (el, "rd-mod")));
					}
					self.walk(ui, sides, steps, false);
				},
			}
		}
	}

	/// Notes `detail`'s changed words and lines on both versions of a
	/// block (side by side).
	fn mark_both(&mut self, ui: &Document, sides: &[Drawn<'_>; 2], detail: &Detail) {
		let mut words = |edit: &Edit| {
			for (s, ranges) in edit.ranges.iter().enumerate() {
				for r in ranges {
					self.word(ui, s, &sides[s], r, None);
				}
			}
		};
		match detail {
			Detail::Whole => {},
			Detail::Words(edit) => words(edit),
			Detail::Lines(lines) => {
				lines.rows.iter().for_each(&mut words);
				for (s, ranges) in lines.ranges.iter().enumerate() {
					self
						.lines
						.extend(ranges.iter().filter_map(|r| sides[s].row(ui, r)));
				}
			},
		}
	}

	/// Notes how edited block `detail` merges into its new version `el`:
	/// its added words and lines marked, its removed ones moving in where
	/// they stood. False, noting nothing, when one has no place in it (or
	/// the block changed throughout).
	fn merges(
		&mut self,
		ui: &Document,
		sides: &[Drawn<'_>; 2],
		el: NodeId,
		detail: &Detail,
	) -> bool {
		match detail {
			Detail::Whole => false,
			Detail::Words(edit) => {
				let Some(points) = points(ui, sides, el, edit) else {
					return false;
				};
				self.note_edit(ui, sides, edit, points);
				true
			},
			Detail::Lines(lines) => {
				let moves: Option<Vec<_>> = lines.ranges[0]
					.iter()
					.zip(&lines.at)
					.map(|(r, place)| {
						let (to, before) = match place.as_ref()? {
							Place::Before(to) => (to, true),
							Place::After(to) => (to, false),
						};
						Some((sides[0].row(ui, r)?, sides[1].row(ui, to)?, before))
					})
					.collect();
				let rows: Option<Vec<_>> = lines
					.rows
					.iter()
					.map(|edit| points(ui, sides, el, edit))
					.collect();
				let (Some(moves), Some(rows)) = (moves, rows) else {
					return false;
				};
				self.moves.extend(moves);
				self
					.lines
					.extend(lines.ranges[1].iter().filter_map(|r| sides[1].row(ui, r)));
				for (edit, points) in lines.rows.iter().zip(rows) {
					self.note_edit(ui, sides, edit, points);
				}
				true
			},
		}
	}

	/// Notes `edit` of a block merging into its new version: its added
	/// words marked, its removed runs moving to `points` (their places).
	fn note_edit(
		&mut self,
		ui: &Document,
		sides: &[Drawn<'_>; 2],
		edit: &Edit,
		points: Vec<(NodeId, usize)>,
	) {
		let (old, new) = (sides[0].side.src, sides[1].side.src);
		for ((r, &at), (node, offset)) in edit.ranges[0].iter().zip(&edit.at).zip(points) {
			let run = self.runs.len();
			self
				.runs
				.push(Run { spans: Vec::new(), space: spaces(old, r, new, at) });
			self.word(ui, 0, &sides[0], r, Some(run));
			self.points.entry(node).or_default().push((offset, run));
		}
		for r in &edit.ranges[1] {
			self.word(ui, 1, &sides[1], r, None);
		}
	}

	/// Notes the text `drawn` (side `s`) draws of source bytes `r` as
	/// marked, as piece `run` of a removed run when one: in the one text
	/// node, or from the first to the last of the text nodes between.
	fn word(
		&mut self,
		ui: &Document,
		s: usize,
		drawn: &Drawn<'_>,
		r: &std::ops::Range<usize>,
		run: Option<usize>,
	) {
		let (Some(a), Some(b)) =
			(drawn.view.text_pos(ui, r.start, false), drawn.view.text_pos(ui, r.end, true))
		else {
			return;
		};
		if a.node == b.node {
			if a.offset < b.offset {
				self.words[s]
					.entry(a.node)
					.or_default()
					.push(Piece { range: a.offset..b.offset, run: run.map(|run| (run, 0)) });
			}
			return;
		}
		// The nearest element holding both, and its text nodes in order.
		let Some(common) = ui
			.inclusive_ancestors(b.node)
			.find(|&n| ui.inclusive_ancestors(a.node).any(|m| m == n))
		else {
			return;
		};
		let texts = text_nodes(ui, common);
		let (Some(i), Some(j)) = (
			texts.iter().position(|&(n, _)| n == a.node),
			texts.iter().position(|&(n, _)| n == b.node),
		) else {
			return;
		};
		if i > j {
			return;
		}
		for (k, &(node, len)) in texts[i..=j].iter().enumerate() {
			let start = if k == 0 { a.offset } else { 0 };
			let end = if i + k == j { b.offset } else { len };
			if start < end {
				self.words[s]
					.entry(node)
					.or_default()
					.push(Piece { range: start..end, run: run.map(|run| (run, k)) });
			}
		}
	}

	/// Puts the marks on: block classes, line marks and word marks
	/// (splitting text nodes around them), the old side's first so that its
	/// removed runs and lines move into place. Returns each change's first
	/// element.
	fn apply(&mut self, ui: &mut Document) -> Vec<NodeId> {
		for (el, class) in self.blocks.drain(..) {
			ui.add_class(el, class);
		}
		for el in self.lines.drain(..) {
			ui.add_class(el, "rd-l");
		}
		for (node, mut pieces) in std::mem::take(&mut self.words[0]) {
			pieces.sort_by_key(|p| p.range.start);
			let ranges: Vec<_> = pieces.iter().map(|p| p.range.clone()).collect();
			let spans = split_marks(ui, node, &ranges, &[]);
			for (piece, span) in pieces.iter().zip(spans) {
				if let (Some((run, order)), Some(span)) = (piece.run, span) {
					self.runs[run].spans.push((order, span));
				}
			}
		}
		let mut fragments: Vec<Vec<NodeId>> =
			self.runs.iter_mut().map(|run| fragment(ui, run)).collect();
		let mut words = std::mem::take(&mut self.words[1]);
		let mut points = std::mem::take(&mut self.points);
		let nodes: HashSet<NodeId> = words.keys().chain(points.keys()).copied().collect();
		for node in nodes {
			let mut ranges: Vec<_> = words
				.remove(&node)
				.unwrap_or_default()
				.into_iter()
				.map(|p| p.range)
				.collect();
			ranges.sort_by_key(|r| r.start);
			let mut at = points.remove(&node).unwrap_or_default();
			at.sort_by_key(|&(offset, run)| (offset, run));
			let at: Vec<_> = at
				.into_iter()
				.map(|(offset, run)| (offset, std::mem::take(&mut fragments[run])))
				.collect();
			split_marks(ui, node, &ranges, &at);
		}
		// Where more than one line goes after the same line, each after the
		// one before.
		let mut tails: HashMap<NodeId, NodeId> = HashMap::default();
		for (line, to, before) in self.moves.drain(..) {
			let Some(parent) = ui.parent(to) else {
				continue;
			};
			// Code lines are inline spans parted by newlines; rows stand alone.
			let code = tag(ui, line) == Some(Tag::Span);
			let next = if before {
				Some(to)
			} else {
				let after = *tails.get(&to).unwrap_or(&to);
				tails.insert(to, line);
				next_sibling(ui, after)
			};
			if code && !before {
				let newline = ui.create_text("\n");
				ui.insert_before(parent, newline, next);
			}
			ui.insert_before(parent, line, next);
			if code && before {
				let newline = ui.create_text("\n");
				ui.insert_before(parent, newline, next);
			}
			ui.add_class(line, "rd-x");
		}
		std::mem::take(&mut self.firsts)
	}
}

/// Where each removed run of `edit` goes in new version `el` of its block:
/// the text node and byte (at the start of the word it goes before, else at
/// the end of the text before it); `None` when one has no place in `el`.
fn points(
	ui: &Document,
	sides: &[Drawn<'_>; 2],
	el: NodeId,
	edit: &Edit,
) -> Option<Vec<(NodeId, usize)>> {
	let (src, view) = (sides[1].side.src, sides[1].view);
	edit
		.at
		.iter()
		.map(|&at| {
			let word = src
				.get(at..)?
				.chars()
				.next()
				.is_some_and(char::is_alphanumeric);
			let pos = view
				.text_pos(ui, at, !word)
				.or_else(|| view.text_pos(ui, at, word))?;
			ui.inclusive_ancestors(pos.node)
				.any(|n| n == el)
				.then_some((pos.node, pos.offset))
		})
		.collect()
}

/// Whether removed run `r` of `old`, put before byte `at` of `new`, takes a
/// space before it (one it had that `new` lacks there) and after it (a word
/// follows, past closing emphasis).
fn spaces(old: &str, r: &std::ops::Range<usize>, new: &str, at: usize) -> (bool, bool) {
	let before = |text: &str, at: usize| text.get(..at).and_then(|t| t.chars().next_back());
	let lead = before(new, at).is_some_and(|c| !c.is_whitespace())
		&& before(old, r.start).is_some_and(char::is_whitespace);
	let next = new
		.get(at..)
		.and_then(|t| t.chars().find(|c| !matches!(c, '*' | '_' | '~')));
	let trail = next.is_some_and(|c| {
		c.is_alphanumeric() || matches!(c, '`' | '[' | '(' | '"' | '\'' | '<' | '!')
	});
	(lead, trail)
}

/// Inline elements whose look a removed run keeps when it moves.
fn inline(ui: &Document, n: NodeId) -> bool {
	matches!(
		tag(ui, n),
		Some(
			Tag::Code
				| Tag::Strong
				| Tag::Em
				| Tag::B
				| Tag::I
				| Tag::A
				| Tag::Del
				| Tag::Mark
				| Tag::Kbd
		)
	)
}

/// The nodes drawing removed run `run` in its new place: a struck
/// `del.rd-x` holding its marks, each in copies of the inline elements
/// around it (its code, emphasis and links), with the spaces around it.
fn fragment(ui: &mut Document, run: &mut Run) -> Vec<NodeId> {
	run.spans.sort_by_key(|&(order, _)| order);
	if run.spans.is_empty() {
		return Vec::new();
	}
	let del = ui.create(Tag::Del);
	ui.add_class(del, "rd-x");
	for &(_, span) in &run.spans {
		// Innermost first: each wraps the piece so far.
		let around: Vec<(Tag, Vec<Rc<str>>)> = ui
			.inclusive_ancestors(span)
			.skip(1)
			.take_while(|&n| inline(ui, n))
			.filter_map(|n| {
				let classes = ui.node(n).classes.iter().map(|c| c.text()).collect();
				tag(ui, n).map(|t| (t, classes))
			})
			.collect();
		ui.remove_class(span, "rd-w");
		let mut piece = span;
		for (t, classes) in around {
			let wrap = ui.create(t);
			for class in &classes {
				ui.add_class(wrap, class);
			}
			ui.append(wrap, piece);
			piece = wrap;
		}
		ui.append(del, piece);
	}
	let (lead, trail) = run.space;
	let mut out = Vec::with_capacity(3);
	if lead {
		out.push(ui.create_text(" "));
	}
	out.push(del);
	if trail {
		out.push(ui.create_text(" "));
	}
	out
}

/// Node `n`'s next sibling.
fn next_sibling(ui: &Document, n: NodeId) -> Option<NodeId> {
	let parent = ui.parent(n)?;
	let siblings = ui.children(parent);
	siblings
		.iter()
		.position(|&c| c == n)
		.and_then(|i| siblings.get(i + 1).copied())
}

/// The text nodes under `root` in document order, with their lengths.
fn text_nodes(ui: &Document, root: NodeId) -> Vec<(NodeId, usize)> {
	let mut out = Vec::new();
	let mut stack = vec![root];
	while let Some(n) = stack.pop() {
		let node = ui.node(n);
		if node.pseudo.is_some() {
			continue;
		}
		match &node.kind {
			NodeKind::Text(text) => out.push((n, text.len())),
			NodeKind::Element(_) => stack.extend(node.children.iter().rev()),
		}
	}
	out
}

/// Splits text node `node` so that each of `ranges` (sorted byte ranges
/// into its text) is drawn by a `span.rd-w` of its own, and puts each of
/// `points`' nodes (sorted by byte) at its byte. Returns each range's mark
/// (`None` for a range not in its text).
fn split_marks(
	ui: &mut Document,
	node: NodeId,
	ranges: &[std::ops::Range<usize>],
	points: &[(usize, Vec<NodeId>)],
) -> Vec<Option<NodeId>> {
	/// Puts `text` next: into `node` the first time, else in a node of its
	/// own before `next`.
	fn put(ui: &mut Document, node: NodeId, next: Option<NodeId>, first: &mut bool, text: &str) {
		if std::mem::take(first) {
			ui.set_text(node, text);
		} else if !text.is_empty()
			&& let Some(parent) = ui.parent(node)
		{
			let t = ui.create_text(text);
			ui.insert_before(parent, t, next);
		}
	}
	let mut marks = vec![None; ranges.len()];
	let NodeKind::Text(text) = &ui.node(node).kind else {
		return marks;
	};
	let text = text.clone();
	let Some(parent) = ui.parent(node) else {
		return marks;
	};
	let next = next_sibling(ui, node);
	let (mut at, mut first) = (0, true);
	let (mut r, mut p) = (0, 0);
	loop {
		// A point before a range starting at its byte.
		let point_next = match (points.get(p), ranges.get(r)) {
			(Some(&(offset, _)), Some(range)) => offset <= range.start,
			(Some(_), None) => true,
			(None, Some(_)) => false,
			(None, None) => break,
		};
		if point_next {
			let offset = points[p].0.clamp(at, text.len());
			if text.is_char_boundary(offset) {
				put(ui, node, next, &mut first, &text[at..offset]);
				at = offset;
				for &n in &points[p].1 {
					ui.insert_before(parent, n, next);
				}
			}
			p += 1;
		} else {
			let range = &ranges[r];
			let (start, end) = (range.start.max(at), range.end.min(text.len()));
			if start < end && text.is_char_boundary(start) && text.is_char_boundary(end) {
				put(ui, node, next, &mut first, &text[at..start]);
				let mark = ui.create(Tag::Span);
				ui.add_class(mark, "rd-w");
				ui.append_text(mark, &text[start..end]);
				ui.insert_before(parent, mark, next);
				marks[r] = Some(mark);
				at = end;
			}
			r += 1;
		}
	}
	if !first && at < text.len() {
		put(ui, node, next, &mut first, &text[at..]);
	}
	marks
}

/// Lays the unified view out: moves each removed block of the old side
/// before the block of the new side that follows it in `steps`, and an
/// edited block's old version (unless `merged` into its new one) right
/// before its new one. `container` holds the new side's blocks of this level
/// (for blocks removed after the last of them).
fn interleave(
	ui: &mut Document,
	els: &Els,
	merged: &HashSet<u32>,
	steps: &[Step],
	container: Option<NodeId>,
) {
	let [old_el, new_el] = [0, 1].map(|s| move |b: &u32| els[s].get(b).copied());
	let next_new = |step: &Step| match step {
		Step::Same { new, .. }
		| Step::Added(new)
		| Step::Changed { new, .. }
		| Step::Nested { new, .. } => new_el(new),
		Step::Removed(_) => None,
	};
	let mut last = None;
	for (k, step) in steps.iter().enumerate() {
		match step {
			Step::Removed(o) => {
				let Some(el) = old_el(o) else {
					continue;
				};
				let next = steps[k + 1..].iter().find_map(next_new);
				place(ui, el, next, last, container);
				last = Some(el);
			},
			Step::Changed { old, new, .. } => {
				let b = new_el(new);
				if !merged.contains(old)
					&& let Some(a) = old_el(old)
				{
					place(ui, a, b, last, container);
				}
				last = b.or(last);
			},
			Step::Nested { new, steps, .. } => {
				let el = new_el(new);
				interleave(ui, els, merged, steps, el);
				last = el.or(last);
			},
			Step::Same { new, .. } | Step::Added(new) => {
				last = new_el(new).or(last);
			},
		}
	}
}

/// Puts each changed top-level card of `root` (a code block or table, which
/// clip what strays outside them) in a box of its own (`div.rd-bar`), which
/// wears its bar in the gutter.
fn bar_cards(ui: &mut Document, root: NodeId) {
	let cards: Vec<(NodeId, &str)> = ui
		.children(root)
		.iter()
		.filter(|&&n| ui.has_class(n, "code") || ui.has_class(n, "tbl"))
		.filter_map(|&n| {
			[("rd-ins", "rd-bar-ins"), ("rd-del", "rd-bar-del"), ("rd-mod", "rd-bar-mod")]
				.into_iter()
				.find(|(class, _)| ui.has_class(n, class))
				.map(|(_, bar)| (n, bar))
		})
		.collect();
	for (card, bar) in cards {
		let wrap = ui.create(Tag::Div);
		ui.add_class(wrap, "rd-bar");
		ui.add_class(wrap, bar);
		ui.insert_before(root, wrap, Some(card));
		ui.append(wrap, card);
	}
}

/// Moves `el` before `next`, else after `last`, else to the end of
/// `container`.
fn place(
	ui: &mut Document,
	el: NodeId,
	next: Option<NodeId>,
	last: Option<NodeId>,
	container: Option<NodeId>,
) {
	if let Some(next) = next
		&& let Some(parent) = ui.parent(next)
	{
		ui.insert_before(parent, el, Some(next));
	} else if let Some(last) = last
		&& let Some(parent) = ui.parent(last)
	{
		let after = ui
			.children(parent)
			.iter()
			.position(|&c| c == last)
			.and_then(|i| ui.children(parent).get(i + 1).copied());
		ui.insert_before(parent, el, after);
	} else if let Some(container) = container {
		ui.append(container, el);
	}
}

/// Lays the side-by-side view out in `host`: a row per top-level step, its
/// old block left and new block right; returns the grid of rows.
fn lay_split(ui: &mut Document, host: NodeId, els: &Els, steps: &[Step]) -> NodeId {
	let grid = ui.create(Tag::Div);
	ui.add_class(grid, "kd-rd-grid");
	ui.append(host, grid);
	for step in steps {
		let (old, new) = match step {
			Step::Same { old, new }
			| Step::Changed { old, new, .. }
			| Step::Nested { old, new, .. } => (Some(*old), Some(*new)),
			Step::Removed(o) => (Some(*o), None),
			Step::Added(n) => (None, Some(*n)),
		};
		let row = ui.create(Tag::Div);
		ui.add_class(row, "kd-rd-row");
		for (s, block, class) in [(0, old, "kd-rd-o"), (1, new, "kd-rd-n")] {
			let cell = ui.create(Tag::Div);
			ui.add_class(cell, "md");
			ui.add_class(cell, class);
			match block.and_then(|b| els[s].get(&b).copied()) {
				Some(el) => ui.append(cell, el),
				None => ui.add_class(cell, "kd-rd-none"),
			}
			ui.append(row, cell);
		}
		ui.append(grid, row);
	}
	grid
}

/// Block `id`'s position among its rendered changes, `(current, count)`
/// (current 0 before the first); `None` while it does not show rendered.
pub fn position(app: &Tern, id: u64) -> Option<(usize, usize)> {
	let r = &surface(app, id)?.rendered;
	r.key
		.filter(|(_, _, file)| !file)
		.map(|_| (r.cur, r.changes.len()))
}

/// Scrolls block `id`'s rendered view to its next (`delta > 0`) or
/// previous change; false past either end (the caller rolls into the
/// adjacent file).
pub fn step(app: &mut Tern, id: u64, delta: isize) -> bool {
	let Some(diff) = surface_mut(app, id) else {
		return false;
	};
	let r = &mut diff.rendered;
	let to = r.cur.cast_signed() + delta.signum();
	let Some(&el) = usize::try_from(to)
		.ok()
		.filter(|&to| to >= 1)
		.and_then(|to| r.changes.get(to - 1))
	else {
		return false;
	};
	r.cur = to.cast_unsigned();
	app.ui.scroll_into_view(el, ScrollBlock::Center);
	app.render();
	true
}
