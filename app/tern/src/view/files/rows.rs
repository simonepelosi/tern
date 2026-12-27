//! The Files pane's keyed viewport and the path line over its top.
//! The document positions uniform rows; only its requested band and
//! keyboard pin participate in reconciliation.
//!
//! DOM of a row (kit `.tree-row`, guides from `--d`):
//!
//! ```text
//! div.tree-row.ft-row[role=treeitem][aria-level][aria-selected][aria-expanded]
//!                     [data-name][data-ext][data-kind][data-open]
//!   svg.ico.tw          chevron (hidden for files)
//!   span.ft-ic > svg.ico  the entry's icon ([`Icon::for_entry`]; + .ln symlink badge); the row's data-*
//!   span.lbl            name (compact chains: span.seg / span.sep; filter hits: mark);
//!                       a file's with an extension is .split: span.stem + span.ext,
//!                       the stem cut short with an ellipsis so the extension shows
//!   span.ft-meta        huge-folder count, "Empty", "No permission", errors
//!   span.ft-here > svg  you-are-here marker (the focused block's directory)
//!   span.ft-st          git status dot
//!   span.ft-dot         open in a block (dirty: strong)
//! ```
//!
//! The `data-*` attributes are the entry's identity for icon themes (plugin
//! sheets, `docs`): `data-name` its lowercased name, `data-ext` the
//! text after its last dot (empty for folders, dotfiles like `.env` and
//! names without one), `data-kind` `dir` or `file`, and a folder's
//! `data-open` `true` or `false` (files have none). A compact chain's row is
//! its last folder's.

use std::{
	collections::{HashMap, HashSet},
	path::Path,
};

use stencil_files::{
	listing::Flags,
	matcher::PathMatcher,
	model::{Flat, Load, NodeIx, Row, Splice, Tree, View},
	proto::listing_error_message,
	status::Status,
};
use stencil_icons::{Entry, Icon};
use stencil_kit::{
	Selection,
	motion::{self, Keyframe},
};
use stencil_ui::{
	Document, ExitTransition, NodeId, Tag,
	anim::{AnimId, Fill as AnimFill},
	css::{BgSize, Length, Property, Transform, Value},
	ui,
};

use super::{Tern, ops::Naming};

/// Rows' `aria-posinset` / `aria-setsize`: each shown node's 1-based place
/// among its shown siblings and their count.
///
/// Built per parent on first use (one pass over its kids) and kept until the
/// tree, the view settings or the shown tree (filter results) change, so
/// scrolling a 10 000-entry folder costs one lookup per row.
#[derive(Default)]
pub struct Sets {
	/// What the entries were computed for: tree generation, settings,
	/// filtering.
	key:  Option<(u64, View, Option<u32>)>,
	/// Parents whose kids are in `rank`.
	done: HashSet<NodeIx>,
	/// Node → (posinset, setsize).
	rank: HashMap<NodeIx, (u32, u32)>,
}

impl Sets {
	/// Drops everything unless `key` is what the entries were built for.
	fn validate(&mut self, key: (u64, View, Option<u32>)) {
		if self.key != Some(key) {
			self.key = Some(key);
			self.done.clear();
			self.rank.clear();
		}
	}

	/// `node`'s place and set size.
	fn of(&mut self, tree: &Tree, view: View, node: NodeIx) -> (u32, u32) {
		if let Some(&r) = self.rank.get(&node) {
			return r;
		}
		let parent = tree.parent(node);
		if parent == NodeIx::NONE || !self.done.insert(parent) {
			return (1, 1);
		}
		let kids = view.kids(tree, parent);
		let size = kids.iter().filter(|&&k| view.shows(tree, k)).count() as u32;
		let mut at = 0;
		for &k in kids.iter() {
			if view.shows(tree, k) {
				at += 1;
				self.rank.insert(k, (at, size));
			}
		}
		self.rank.get(&node).copied().unwrap_or((1, 1))
	}
}

/// Indent per depth level in px (kit `tree.css`: `--d × 14px`).
const INDENT: f32 = 14.0;
/// Folders past this many entries show their count.
const HUGE: usize = 20_000;

/// The rows' stride: [`stencil_kit::TREE_ROW`] at the font size's zoom.
///
/// The engine places, reveals and hit-tests items in window px, while the
/// pane's own row math (pinned stack, scroll offsets over the zoom) runs in
/// the sheet's px.
pub fn stride(app: &Tern) -> f32 {
	stencil_kit::TREE_ROW * super::zoom::factor(app)
}

/// How the rows moved since they were last drawn, played by the next fill.
///
/// A row that was there slides from its old place (a fold opening pushes
/// the rows below it down, closing pulls them up); a new row fades in, the
/// first few staggered. Transform and opacity only, so nothing lays out
/// again while it plays.
pub struct Motion {
	/// The rows' splices, oldest first.
	splices: Vec<Splice>,
}

/// Where a row of the new rows came from ([`Motion::came`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Came {
	/// It was row `n`.
	From(usize),
	/// The `k`-th row a splice inserted.
	New(usize),
}

impl Motion {
	/// A row sliding down (a fold opening above it), ms.
	const DOWN_MS: f64 = 180.0;
	/// A new row's fade, ms.
	const FADE_MS: f64 = 120.0;
	/// Most rows a change may add and remove and still play.
	const MAX_ROWS: usize = 200;
	/// New rows past this many share the last delay.
	const STAGGERED: usize = 12;
	/// Stagger between new rows, ms.
	const STAGGER_MS: f64 = 8.0;
	/// A row sliding up (a fold closing above it), ms.
	const UP_MS: f64 = 160.0;

	/// The motion of `splices`; `None` when nothing moved or too much did.
	pub fn new(splices: Vec<Splice>) -> Option<Self> {
		let rows: usize = splices.iter().map(|s| s.removed + s.inserted).sum();
		(rows > 0 && rows <= Self::MAX_ROWS).then_some(Self { splices })
	}

	/// Where row `row` came from, undoing the splices newest first.
	fn came(&self, mut row: usize) -> Came {
		for s in self.splices.iter().rev() {
			if row < s.at {
				continue;
			}
			if row < s.at + s.inserted {
				return Came::New(row - s.at);
			}
			row = row - s.inserted + s.removed;
		}
		Came::From(row)
	}

	/// Starts row `row`'s motion on its element `node`; `None` when it
	/// stayed in place.
	fn start(&self, doc: &mut Document, node: NodeId, row: usize) -> Option<AnimId> {
		match self.came(row) {
			Came::New(k) => {
				let keys = vec![
					Keyframe::new().set(Property::Opacity, 0.0_f32),
					Keyframe::new().set(Property::Opacity, 1.0_f32),
				];
				let mut timing = motion::timing(Self::FADE_MS, motion::OUT, AnimFill::Backwards);
				timing.delay = k.min(Self::STAGGERED) as f64 * Self::STAGGER_MS;
				Some(doc.animate(node, keys, timing))
			},
			Came::From(old) if old != row => {
				let dy = (old as f64 - row as f64) * f64::from(stencil_kit::TREE_ROW);
				let ms = if dy < 0.0 { Self::DOWN_MS } else { Self::UP_MS };
				let keys = vec![
					Keyframe::new().set(Property::Transform, Transform::translate(0.0, dy)),
					Keyframe::new().set(Property::Transform, Transform::translate(0.0, 0.0)),
				];
				Some(doc.animate(node, keys, motion::timing(ms, motion::OUT, AnimFill::None)))
			},
			Came::From(_) => None,
		}
	}
}

/// Bind just the live rows by domain key, including a cursor pinned outside
/// the viewport. The item index determines placement, never identity.
pub(super) fn project(
	doc: &mut Document,
	items: NodeId,
	mut key: impl FnMut(usize) -> (u64, u64),
	mut paint: impl FnMut(&mut Document, NodeId, usize),
) {
	let mut window = doc.wanted_items(items);
	window.end = window.end.min(doc.items_len(items));
	window.start = window.start.min(window.end);
	let band = doc.item_band(items, window.clone());
	let mut nodes = smallvec::SmallVec::<[NodeId; 64]>::new();
	nodes.resize(band.indices().count(), NodeId::default());
	// ItemBand takes held roots after the window, but places an earlier pin
	// before it in the document. Reconcile in document order so it never
	// moves a focused row just to put it back.
	let held = || band.indices().enumerate().skip(window.len());
	let order = held()
		.filter(|&(_, i)| i < window.start)
		.chain(window.clone().enumerate())
		.chain(held().filter(|&(_, i)| i >= window.end));
	bind(doc, items, &mut nodes, order.map(|(slot, i)| (slot, key(i))));
	for (row, &node) in band.indices().zip(&nodes) {
		paint(doc, node, row);
	}
	band.place(doc, &nodes);
}

fn bind(
	doc: &mut Document,
	items: NodeId,
	nodes: &mut [NodeId],
	entries: impl Iterator<Item = (usize, (u64, u64))>,
) {
	ui!(patch doc, items =>
		<div>
			for (slot, key) in entries, key = key {
				<div ref={&mut nodes[slot]}/>
			}
		</div>
	);
}

/// The running fold animation belongs to this entry, even if its index moves.
struct Travel(AnimId);

/// Per-entry inputs that can change without changing the tree. Selection
/// joins depend on the neighbours even when this row stays selected.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Marks {
	on:      bool,
	up:      bool,
	down:    bool,
	cursor:  bool,
	opened:  Option<bool>,
	cur:     bool,
	cut:     bool,
	here:    bool,
	here_in: bool,
	hit:     bool,
	/// The rename field stands in for its label.
	renamed: bool,
	/// A new entry's field above it pushes it down.
	pushed:  bool,
}

/// What rows are filled from, borrowed from the session per sync.
pub struct Fill<'a> {
	/// The root's absolute path on its host.
	root_path: &'a Path,
	/// The tree shown.
	tree:      &'a Tree,
	/// Its rows.
	flat:      &'a Flat,
	/// The selection.
	sel:       &'a Selection<NodeIx>,
	/// The you-are-here folder.
	here:      Option<NodeIx>,
	/// Rows whose collapsed folder holds the marker.
	here_in:   Option<NodeIx>,
	/// Files open in the active tab's blocks, dirty or not.
	opened:    HashMap<NodeIx, bool>,
	/// The active editor's file.
	cur:       Option<NodeIx>,
	/// Cut paths' nodes.
	cut:       HashSet<NodeIx>,
	/// Filtering: matched nodes and the query's matcher.
	filter:    Option<(&'a HashSet<NodeIx>, PathMatcher)>,
	/// Scratch.
	scratch:   Vec<u8>,
	/// Scratch positions.
	hits:      Vec<u32>,
	/// Scratch label.
	text:      String,
	/// Scratch runs of a hit label: byte range, marked.
	runs:      Vec<(usize, usize, bool)>,
	/// The view settings.
	view:      View,
	/// Revision of localized labels and accessibility text.
	locale:    u64,
	/// Places among siblings.
	sets:      &'a mut Sets,
	/// How the rows moved, played by this sync's fills.
	motion:    Option<Motion>,
	/// The open name field.
	naming:    Option<Naming>,
}

impl Fill<'_> {
	fn paint(&mut self, doc: &mut Document, node: NodeId, row: usize) {
		let Some(r) = self.flat.get(row) else { return };
		if let Some(motion) = &self.motion {
			if let Some(Travel(id)) = doc.take_state::<Travel>(node) {
				doc.anim_cancel(id);
			}
			if let Some(id) = motion.start(doc, node, row) {
				doc.set_state(node, Travel(id));
			}
		}
		let tail = r.tail;
		let on = self.sel.contains(&tail);
		let on_at = |at: Option<usize>| {
			on && at
				.and_then(|i| self.flat.get(i))
				.is_some_and(|n| self.sel.contains(&n.tail))
		};
		let marks = Marks {
			on,
			up: on_at(row.checked_sub(1)),
			down: on_at(row.checked_add(1)),
			cursor: self.sel.cursor() == Some(&tail),
			opened: self.opened.get(&tail).copied(),
			cur: self.cur == Some(tail),
			cut: self.cut.contains(&tail),
			here: self.here == Some(tail),
			here_in: self.here_in == Some(tail),
			hit: self
				.filter
				.as_ref()
				.is_some_and(|(matched, _)| matched.contains(&tail)),
			renamed: self.naming == Some(Naming::Rename(row)),
			pushed: matches!(self.naming, Some(Naming::New(at, _)) if row >= at),
		};
		// The node key already includes the root, query generation and path.
		// A scroll moves retained entries without changing their contents.
		let revision = (self.tree.generation(), r, self.view, self.locale, marks);
		doc.memo::<Row, _>(node, revision, |doc, node| self.patch(doc, node, r, marks));
	}

	fn patch(&mut self, doc: &mut Document, node: NodeId, r: Row, marks: Marks) {
		let Marks { on, up, down, cursor, opened, cur, cut, here, here_in, hit, renamed, pushed } =
			marks;
		let tree = self.tree;
		let tail = r.tail;
		let kind = tree.kind(tail);
		let dir = kind.is_dir();
		let open = dir && tree.is_open(tail);
		let expanded = dir.then_some(if open { "true" } else { "false" });
		let ignored = tree.flags(r.node).has(Flags::IGNORED);
		let status = if dir {
			tree.aggregate(tail)
		} else {
			tree.status(tail)
		};
		let (pos, size) = self.sets.of(tree, self.view, r.node);
		doc.memo::<super::drag::RowDropTarget, _>(node, (tree.generation(), r), |doc, node| {
			let parent = if dir { tail } else { tree.parent(r.node) };
			tree.rel_path(parent, &mut self.scratch);
			let into = stencil_files::proto::join(self.root_path, &self.scratch);
			tree.rel_path(r.node, &mut self.scratch);
			doc.set_state(node, super::drag::RowDropTarget {
				dir: into,
				path: stencil_files::proto::join(self.root_path, &self.scratch),
				dir_row: dir,
				open,
			});
		});
		let name = tree.name_str(tail);
		let lower = name.to_lowercase();
		let ext = if dir {
			""
		} else {
			ext_at(&lower).map_or("", |at| &lower[at + 1..])
		};
		let data_kind = if dir { "dir" } else { "file" };
		let icon = Icon::for_entry(
			&lower,
			if dir {
				Entry::Folder { open }
			} else {
				Entry::File { exec: tree.flags(tail).has(Flags::EXEC) }
			},
		);
		// Meta: huge counts, empty, errors.
		self.text.clear();
		if open && tree.load(tail) == Load::Loaded {
			let shown = tree.kids(tail).len();
			if shown == 0 {
				self
					.text
					.push_str(&stencil_i18n::tr!("files_carly.files_rows.empty"));
			} else if shown > HUGE {
				self.text.push_str(&group(shown));
			}
		} else if let Some(err) = tree.error(tail) {
			self.text.push_str(&listing_error_message(err));
		}
		let mut aria = String::new();
		if r.span > 0 {
			// The last `span + 1` segments of the tail's path.
			tree.rel_path(tail, &mut self.scratch);
			let path = &self.scratch[..];
			let start = path
				.iter()
				.enumerate()
				.rev()
				.filter(|&(_, &c)| c == b'/')
				.nth(usize::from(r.span))
				.map_or_default(|(i, _)| i + 1);
			aria.push_str(&String::from_utf8_lossy(&path[start..]));
		} else {
			aria.push_str(&name);
		}
		if dir {
			aria.push_str(", folder");
		}
		if status != Status::Clean {
			aria.push_str(", ");
			aria.push_str(&status.localized_word());
		}
		if ignored {
			aria.push_str(", ignored");
		}
		let mut tw = NodeId::default();
		let mut label = NodeId::default();
		ui!(patch doc, node =>
			<div class="tree-row ft-row" part="row" role="treeitem"
				class:on={on} class:on-up={up} class:on-down={down} class:cursor={cursor}
				class:dir={dir} class:leaf={!dir} class:open={open} class:shut={dir && !open}
				class:ign={ignored} class:link={kind.is_link()}
				class:loading={dir && tree.load(tail) == Load::Loading}
				class:failed={dir && tree.load(tail) == Load::Failed}
				class:denied={dir && tree.error(tail) == Some("No permission")}
				class:cut={cut || tree.is_cut(tail)}
				class:here={here} class:here-in={here_in}
				class:opened={opened.is_some()} class:dirty={opened == Some(true)} class:cur={cur}
				class:hit={hit} class:dim={self.filter.is_some() && !hit}
				class:renamed={renamed} class:pushed={pushed}
				class:s-new={status == Status::Untracked} class:s-stg={status == Status::Staged}
				class:s-mod={status == Status::Modified} class:s-bad={status == Status::Conflicted}
				tabindex={if cursor { "0" } else { "-1" }}
				aria-label={aria} aria-level={u32::from(r.depth) + 1}
				aria-posinset={pos} aria-setsize={size}
				aria-selected={if on { "true" } else { "false" }} aria-expanded={expanded}
				data-name={lower.as_str()} data-ext={ext} data-kind={data_kind} data-open={expanded}>
				<Icon ref={&mut tw} class="tw" aria-hidden="true" props={Icon::Chev}/>
				<span class="ft-ic" aria-hidden="true"
					data-name={lower.as_str()} data-ext={ext} data-kind={data_kind} data-open={expanded}>
					<Icon props={icon}/>
				</span>
				<span ref={&mut label} class="lbl"/>
				<span class="ft-meta">{self.text.as_str()}</span>
				<span class="ft-here" aria-hidden="true"
					title={stencil_i18n::tr!("files_carly.files_rows.the_focused_block_s_directory")}>
					<i:terminal/>
				</span>
				<span class="ft-st" aria-hidden="true"/>
				<span class="ft-dot" aria-hidden="true"/>
			</div>
		);
		let indent = f32::from(r.depth) * INDENT;
		doc.style(tw).set(Property::MarginLeft, indent);
		doc.style(node).set(
			Property::BackgroundSize,
			Value::Sizes(
				[BgSize::Explicit(Some(Length::Px(indent)), Some(Length::Percent(100.0)))].into(),
			),
		);
		self.label(doc, label, r, &name, hit, !dir);
	}

	/// Each compact segment remains its own pointer target. Filter positions
	/// are relative to the path, not to the displayed file name.
	fn label(
		&mut self,
		doc: &mut Document,
		label: NodeId,
		r: Row,
		name: &str,
		hit: bool,
		file: bool,
	) {
		let tree = self.tree;
		let cut = file.then(|| ext_at(name)).flatten();
		if r.span > 0 {
			let mut chain = smallvec::SmallVec::<[NodeIx; 8]>::new();
			let mut at = r.tail;
			loop {
				chain.push(at);
				if at == r.node {
					break;
				}
				at = tree.parent(at);
			}
			chain.reverse();
			doc.remove_class(label, "split");
			reconcile_lbl(
				doc,
				label,
				chain.iter().enumerate().flat_map(|(k, &seg)| {
					(k > 0)
						.then_some((label, LblKey::Sep(k), LblVal::Text("/")))
						.into_iter()
						.chain(std::iter::once((label, LblKey::Seg(k), LblVal::Seg {
							k,
							text: tree.name_str(seg).into_owned(),
						})))
				}),
			);
			return;
		}
		doc.toggle_class(label, "split", cut.is_some());
		if !hit {
			if let Some(c) = cut {
				reconcile_lbl(doc, label, [
					(label, LblKey::Stem, LblVal::Text(&name[..c])),
					(label, LblKey::Ext, LblVal::Text(&name[c..])),
				]);
			} else {
				reconcile_lbl(doc, label, [(label, LblKey::Run(0, false), LblVal::Text(name))]);
			}
			return;
		}
		tree.rel_path(r.tail, &mut self.scratch);
		let start = self.scratch.len() - tree.name(r.tail).len();
		self.hits.clear();
		if let Some((_, m)) = self.filter.as_mut() {
			m.positions(&self.scratch, &mut self.hits);
		}
		let mut at = 0;
		let bytes = name.as_bytes();
		let marks: Vec<usize> = self
			.hits
			.iter()
			.filter_map(|&p| (p as usize).checked_sub(start))
			.filter(|&p| p < bytes.len() && name.is_char_boundary(p))
			.collect();
		// The runs: plain text, then marked, in order.
		let runs = &mut self.runs;
		runs.clear();
		let mut k = 0;
		while k < marks.len() {
			let s = marks[k];
			let mut e = s + utf8_len(bytes[s]);
			while k + 1 < marks.len() && marks[k + 1] == e {
				k += 1;
				e += utf8_len(bytes[e]);
			}
			if s > at {
				runs.push((at, s, false));
			}
			runs.push((s, e, true));
			at = e;
			k += 1;
		}
		if at < name.len() {
			runs.push((at, name.len(), false));
		}
		// A file's runs part at its extension: the stem's go in `.stem`, the
		// rest in `.ext`.
		if let Some(c) = cut {
			let mut i = 0;
			while i < runs.len() {
				let (s, e, mark) = runs[i];
				if s < c && c < e {
					runs[i] = (s, c, mark);
					runs.insert(i + 1, (c, e, mark));
					i += 1;
				}
				i += 1;
			}
		}
		let stem_runs = cut.map_or(runs.len(), |c| runs.iter().take_while(|r| r.0 < c).count());
		if cut.is_some() {
			reconcile_lbl(doc, label, [
				(label, LblKey::Stem, LblVal::Runs { text: name, runs: &runs[..stem_runs] }),
				(label, LblKey::Ext, LblVal::Runs { text: name, runs: &runs[stem_runs..] }),
			]);
		} else {
			let items = runs
				.iter()
				.enumerate()
				.map(|(idx, &(s, e, mark))| (label, LblKey::Run(idx, mark), LblVal::Text(&name[s..e])));
			reconcile_lbl(doc, label, items);
		}
	}
}

/// Key for reconciling a tree row's label children.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum LblKey {
	Stem,
	Ext,
	Sep(usize),
	Seg(usize),
	Run(usize, bool),
}

/// Payload for reconciling a tree row's label children.
enum LblVal<'a> {
	Text(&'a str),
	Seg { k: usize, text: String },
	Runs { text: &'a str, runs: &'a [(usize, usize, bool)] },
}

/// Reconciles `lbl` with `items` without clearing existing matching nodes.
fn reconcile_lbl<'a>(
	doc: &mut Document,
	lbl: NodeId,
	items: impl IntoIterator<Item = (NodeId, LblKey, LblVal<'a>)>,
) {
	doc.reconcile_children(
		lbl,
		items,
		|doc, parent, key, val| match (key, val) {
			(LblKey::Stem, LblVal::Text(text)) => {
				let s = doc.create(Tag::Span);
				doc.add_class(s, "stem");
				doc.append(parent, s);
				reconcile_runs(doc, s, text, &[(0, text.len(), false)]);
				s
			},
			(LblKey::Ext, LblVal::Text(text)) => {
				let s = doc.create(Tag::Span);
				doc.add_class(s, "ext");
				doc.append(parent, s);
				reconcile_runs(doc, s, text, &[(0, text.len(), false)]);
				s
			},
			(LblKey::Stem, LblVal::Runs { text, runs }) => {
				let s = doc.create(Tag::Span);
				doc.add_class(s, "stem");
				doc.append(parent, s);
				reconcile_runs(doc, s, text, runs);
				s
			},
			(LblKey::Ext, LblVal::Runs { text, runs }) => {
				let s = doc.create(Tag::Span);
				doc.add_class(s, "ext");
				doc.append(parent, s);
				reconcile_runs(doc, s, text, runs);
				s
			},
			(LblKey::Sep(_), LblVal::Text(text)) => {
				let s = doc.create(Tag::Span);
				doc.add_class(s, "sep");
				doc.append_text(s, text);
				doc.append(parent, s);
				s
			},
			(LblKey::Seg(_), LblVal::Seg { k, text }) => {
				let s = doc.create(Tag::Span);
				doc.add_class(s, "seg");
				doc.set_attr(s, "data-seg", k.to_string());
				doc.append_text(s, text);
				doc.append(parent, s);
				s
			},
			(LblKey::Run(_, true), LblVal::Text(text)) => {
				let m = doc.create(Tag::Mark);
				doc.append_text(m, text);
				doc.append(parent, m);
				m
			},
			(LblKey::Run(_, false), LblVal::Text(text)) => {
				let t = doc.create_text(text);
				doc.append(parent, t);
				t
			},
			_ => unreachable!("mismatched label key/value"),
		},
		|doc, node, key, val| match (key, val) {
			(LblKey::Stem | LblKey::Ext, LblVal::Text(text)) => {
				reconcile_runs(doc, node, text, &[(0, text.len(), false)]);
			},
			(LblKey::Stem | LblKey::Ext, LblVal::Runs { text, runs }) => {
				reconcile_runs(doc, node, text, runs);
			},
			(LblKey::Seg(_), LblVal::Seg { text, .. }) => doc.set_text(node, text),
			(_, LblVal::Text(text)) => doc.set_text(node, text),
			_ => {},
		},
	);
}

/// Reconciles text and `<mark>` runs inside a `.stem` or `.ext` span.
fn reconcile_runs(doc: &mut Document, host: NodeId, text: &str, runs: &[(usize, usize, bool)]) {
	doc.reconcile_children(
		host,
		runs
			.iter()
			.enumerate()
			.map(|(i, &(s, e, mark))| (host, (i, mark), &text[s..e])),
		|doc, parent, &(_, mark), s| {
			let n = if mark {
				let m = doc.create(Tag::Mark);
				doc.append_text(m, s);
				m
			} else {
				doc.create_text(s)
			};
			doc.append(parent, n);
			n
		},
		|doc, node, _, s| doc.set_text(node, s),
	);
}

/// Where file name `name`'s extension starts (its last `.`), which a label
/// keeps in sight when the name is cut short: none without one, for a
/// dotfile's leading dot, or a trailing dot.
fn ext_at(name: &str) -> Option<usize> {
	let at = name.rfind('.')?;
	(at > 0 && at + 1 < name.len()).then_some(at)
}

/// A UTF-8 lead byte's sequence length.
const fn utf8_len(b: u8) -> usize {
	match b {
		0xf0.. => 4,
		0xe0.. => 3,
		0xc0.. => 2,
		_ => 1,
	}
}

/// `42318` as `42,318`.
fn group(n: usize) -> String {
	let s = n.to_string();
	let mut out = String::with_capacity(s.len() + s.len() / 3);
	for (i, c) in s.chars().enumerate() {
		if i > 0 && (s.len() - i).is_multiple_of(3) {
			out.push(',');
		}
		out.push(c);
	}
	out
}

/// Reconcile newly demanded rows after scroll, reflow or a cursor pin.
pub(super) fn demand(app: &mut Tern) {
	if super::items(app).is_some_and(|items| app.ui.items_pending(items)) {
		fill(app, None);
	}
}

pub(super) fn fill(app: &mut Tern, motion: Option<Motion>) {
	run(app, motion);
	// The hover tooltip (and accessible description) names the entry its
	// row shows now: an unchanged entry keeps it (so a refill during the
	// rest does not cancel it); a row unmounted drops it.
	if let Some(titled) = app.tree.titled {
		if app.ui.contains(titled)
			&& let Some(i) = super::items(app).and_then(|items| app.ui.item_index(items, titled))
		{
			super::input::set_title(app, titled, i);
		} else {
			app.tree.titled = None;
			if app.ui.contains(titled) {
				app.ui.remove_attr(titled, "title");
			}
		}
	}
}

fn run(app: &mut Tern, motion: Option<Motion>) {
	let Some(items) = super::items(app) else {
		return;
	};
	super::set_rows_len(app);
	super::ops::follow(app);
	let here = super::here(app);
	let focused = super::has_focus(app);
	let nav = app.tree.root;
	app.ui.toggle_class(nav, "focus", focused);
	let Tern { ui, session, tree: view, .. } = app;
	let Some(root) = session.files.root() else {
		ui.memo::<Selection<NodeIx>, _>(items, (0_u64, None::<NodeIx>), |doc, items| {
			doc.pin_item(items, None);
		});
		bind(ui, items, &mut [], std::iter::empty());
		ui.item_band(items, 0..0).place(ui, &[]);
		return;
	};
	let (tree, flat, sel) = root.shown();
	let filtering = root.filtering();
	// Where the marker hides: the nearest shown ancestor of a collapsed
	// folder holding it.
	let mut here_in = None;
	if let Some(h) = here.filter(|_| !filtering) {
		let mut at = tree.parent(h);
		let mut hidden = false;
		let mut probe = h;
		while at != NodeIx::NONE && at != tree.root() {
			if !tree.is_open(at) {
				hidden = true;
				probe = at;
			}
			at = tree.parent(at);
		}
		if hidden {
			here_in = Some(probe);
		}
	}
	// Open files in the active tab's blocks.
	let mut opened = HashMap::new();
	let mut cur = None;
	if let Some(tab) = session.tab() {
		let active = session.active_file_block();
		for id in tab.visible() {
			let Some(block) = session.pane(id).and_then(|p| p.file()) else {
				continue;
			};
			if block.file.host != root.key.host {
				continue;
			}
			let Some(rel) = stencil_files::proto::rel_of(&root.key.path, &block.file.path) else {
				continue;
			};
			if let Some(n) = tree.resolve(&rel) {
				opened.insert(n, block.dirty);
				if active == Some(id) {
					cur = Some(n);
				}
			}
		}
	}
	let cut = session
		.files
		.cut
		.as_ref()
		.filter(|(h, _)| *h == root.key.host)
		.map_or_default(|(_, paths)| {
			paths
				.iter()
				.filter_map(|p| stencil_files::proto::rel_of(&root.key.path, p))
				.filter_map(|rel| tree.resolve(&rel))
				.collect()
		});
	let filter = root
		.filter
		.as_ref()
		.filter(|f| f.answered)
		.map(|f| (&f.matched, PathMatcher::new(&f.query)));
	let settings = crate::filetree::view_of(&session.settings.file_tree);
	let (domain, query) = domain(root);
	view.sets.validate((tree.generation(), settings, query));
	let mut fill = Fill {
		root_path: &root.key.path,
		tree,
		flat,
		sel,
		here: here.filter(|_| !filtering),
		here_in,
		opened,
		cur,
		cut,
		filter,
		scratch: Vec::new(),
		hits: Vec::new(),
		text: String::new(),
		runs: Vec::new(),
		view: settings,
		locale: stencil_i18n::revision(),
		sets: &mut view.sets,
		motion,
		naming: view.ops.naming(),
	};
	let pin = sel.cursor().copied().filter(|_| focused);
	ui.memo::<Selection<NodeIx>, _>(items, (flat.generation(), pin), |ui, items| {
		ui.pin_item(items, pin.and_then(|key| flat.find(tree, key)));
	});
	let mut rel = Vec::new();
	project(
		ui,
		items,
		|i| {
			tree.rel_path(flat.rows()[i].tail, &mut rel);
			(domain, stencil_hash::hash(&rel))
		},
		|doc, node, i| fill.paint(doc, node, i),
	);
}

/// Rows and crumbs share identity within a root and its current filter.
fn domain(root: &crate::filetree::Root) -> (u64, Option<u32>) {
	let query = root
		.filter
		.as_ref()
		.filter(|f| f.answered)
		.map(|f| f.generation);
	(stencil_hash::hash(&(&root.key, query)), query)
}

/// The path line follows the scroll even when the mounted band hasn't moved.
pub(super) fn scrolled(app: &mut Tern) {
	demand(app);
	path(app);
}

/// The path line over the body's top: the folders the scrolled rows sit
/// in ([`folders`]), outermost first, one `span.ft-crumb` each (a `›`
/// separator but for the first, and a `span.ft-seg` naming the folder, a
/// compact chain's folders as its row names them). A press on a name folds
/// that folder and brings its row back below the line ([`super::input`]);
/// a drop on one lands in that folder ([`super::drag`]); the cursor's
/// folder reads as selected.
///
/// The folders both lines share stay put; the rest roll as the rows do:
/// scrolling down (or a deeper line when nothing scrolled), the old ones
/// leave upward and the new ones arrive from below, and the other way
/// scrolling up (`.rise`, `.sink`, `.rise-out`, `.sink-out`: files.css).
/// A leaving crumb keeps its presented box until its CSS exit finishes.
pub(super) fn path(app: &mut Tern) {
	let body = super::body(app);
	let zoom = super::zoom::factor(app);
	let doc = &mut app.ui;
	let line = app.tree.path_node(doc);
	let Some(root) = app.session.files.root() else {
		doc.remove_class(body, "pathed");
		doc.remove_class(body, "scrolled");
		crumbs(doc, line, std::iter::empty(), false);
		return;
	};
	let scroll = doc.node(body).scroll[1] / zoom;
	let was = std::mem::replace(&mut app.tree.top, scroll);
	let (tree, flat, sel) = root.shown();
	let (domain, _) = domain(root);
	let rows = folders(flat, scroll, stencil_kit::TREE_ROW, app.tree.ops.naming());
	doc.toggle_class(body, "scrolled", scroll >= 0.5);
	doc.toggle_class(body, "pathed", !rows.is_empty());
	let current: smallvec::SmallVec<[_; 8]> = doc
		.children(line)
		.iter()
		.copied()
		.filter(|&n| !doc.is_exiting(n))
		.collect();
	let down = if (scroll - was).abs() >= 0.5 {
		scroll > was
	} else {
		rows.len() > current.len()
	};
	let mut left = None;
	for node in current {
		let Some(id) = doc.state::<FolderId>(node) else {
			continue;
		};
		if rows
			.iter()
			.any(|&i| *id == FolderId(domain, flat.rows()[i].tail))
		{
			continue;
		}
		let x = *left.get_or_insert_with(|| doc.rect(line).raw().x);
		let r = doc.rect(node).raw();
		doc.style(node)
			.set(Property::Left, (r.x - x) / zoom)
			.set(Property::Width, r.w / zoom);
		doc.set_template_exit(
			node,
			ExitTransition::class(if down { "rise-out" } else { "sink-out" }),
		);
	}
	crumbs(
		doc,
		line,
		rows.iter().enumerate().map(|(i, &row)| {
			let r = flat.rows()[row];
			Crumb {
				id: FolderId(domain, r.tail),
				row,
				dir: stencil_files::proto::join(&root.key.path, &tree.rel(r.tail)),
				name: chain_name(tree, r),
				first: i == 0,
				last: i + 1 == rows.len(),
				selected: sel.cursor() == Some(&r.tail),
			}
		}),
		down,
	);
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FolderId(u64, NodeIx);

struct Crumb {
	id:       FolderId,
	row:      usize,
	dir:      std::path::PathBuf,
	name:     String,
	first:    bool,
	last:     bool,
	selected: bool,
}

fn crumbs(doc: &mut Document, line: NodeId, entries: impl Iterator<Item = Crumb>, down: bool) {
	doc.reconcile_children(
		line,
		entries.map(|entry| (line, entry.id, entry)),
		|doc, parent, &id, entry| {
			let node = doc.create(Tag::Span);
			doc.append(parent, node);
			doc.set_state(node, id);
			doc.add_class(node, if down { "rise" } else { "sink" });
			patch_crumb(doc, node, entry);
			node
		},
		|doc, node, _, entry| patch_crumb(doc, node, entry),
	);
}

fn patch_crumb(doc: &mut Document, node: NodeId, entry: &Crumb) {
	let mut name = NodeId::default();
	doc.style(node).clear(Property::Left).clear(Property::Width);
	ui!(patch doc, node =>
		<span class="ft-crumb" class:first={entry.first} class:last={entry.last}>
			if !entry.first {
				<span class="ft-sep">"›"</span>
			}
			<span ref={&mut name} class="ft-seg" class:on={entry.selected}
				data-row={entry.row.to_string()}>{entry.name.as_str()}</span>
		</span>
	);
	doc.set_state(name, super::drag::RowDropDir { dir: entry.dir.clone() });
}

/// What folder row `r` reads as: its name, a compact chain's folders
/// joined as its row shows them.
fn chain_name(tree: &Tree, r: Row) -> String {
	let mut names = Vec::with_capacity(usize::from(r.span) + 1);
	let mut at = r.tail;
	loop {
		names.push(tree.name_str(at));
		if at == r.node || at == NodeIx::NONE {
			break;
		}
		at = tree.parent(at);
	}
	names.reverse();
	names.join(" / ")
}

/// The rows of the folders the path line names, outermost first.
///
/// At scroll offset `scroll` (the sheet's px, rows `row_h` tall;
/// [`super::zoom`]): those enclosing the row under the line's lower edge;
/// none before the body scrolls.
pub(super) fn folders(flat: &Flat, scroll: f32, row_h: f32, naming: Option<Naming>) -> Vec<usize> {
	if scroll < 0.5 || flat.is_empty() {
		return Vec::new();
	}
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a row index")]
	let under = ((scroll + row_h) / row_h) as usize;
	// The gap is a visual row, not a row of `flat`. At its own position
	// the next real row can already be outside the field's folder.
	let (mut i, mut depth) = match naming {
		Some(Naming::New(at, depth)) if under == at => (at, depth),
		_ => {
			let pushed = matches!(naming, Some(Naming::New(at, _)) if under > at);
			let i = (under - usize::from(pushed)).min(flat.len() - 1);
			(i, flat.rows()[i].depth)
		},
	};
	let mut out = Vec::new();
	while depth > 0 && i > 0 {
		i -= 1;
		let r = flat.rows()[i];
		if r.depth < depth {
			out.push(i);
			depth = r.depth;
		}
	}
	out.reverse();
	out
}

#[cfg(test)]
mod tests {
	use stencil_files::model::Splice;

	use super::{Came, Motion, ext_at};

	#[test]
	fn a_cut_name_keeps_its_last_extension_in_sight() {
		fn split(name: &str) -> Option<(&str, &str)> {
			ext_at(name).map(|at| name.split_at(at))
		}
		assert_eq!(split("quarterly-report.pdf"), Some(("quarterly-report", ".pdf")));
		assert_eq!(split("archive.tar.gz"), Some(("archive.tar", ".gz")));
		assert_eq!(split(".env.local"), Some((".env", ".local")));
		// A dotfile's leading dot, a trailing dot or none: nothing to keep.
		assert_eq!(split(".gitignore"), None);
		assert_eq!(split("notes."), None);
		assert_eq!(split("Dockerfile"), None);
	}

	#[test]
	fn rows_trace_back_through_splices_newest_first() {
		let splice = |at, removed, inserted| Splice { at, removed, inserted };
		// Row 2 opens 3 rows, then row 8 (row 5 before) closes 2.
		let m = Motion::new(vec![splice(3, 0, 3), splice(9, 2, 0)]).expect("small change");
		let came: Vec<Came> = (0..10).map(|r| m.came(r)).collect();
		assert_eq!(came, [
			Came::From(0),
			Came::From(1),
			Came::From(2),
			Came::New(0),
			Came::New(1),
			Came::New(2),
			Came::From(3),
			Came::From(4),
			Came::From(5),
			Came::From(8),
		]);
		assert!(Motion::new(vec![splice(0, 0, 201)]).is_none(), "too many rows skip");
		assert!(Motion::new(Vec::new()).is_none());
	}
}
