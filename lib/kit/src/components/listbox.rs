//! Filtered, keyboard-navigable option lists shared by pickers and palettes.

use std::rc::Rc;

use stencil_icons::AnyIcon;
use stencil_textbuf::fuzzy::{self, Match};
use stencil_ui::{
	Document, Event, EventKind, Handle, Key, Modifiers, NodeId, RetainedComponent, ScrollBlock,
	Sheet, Tag, sheet,
};

use super::Kbds;

/// The [`Listbox`] component sheet (`:host`/`::part`).
pub const LISTBOX_SHEET: Sheet = sheet!("kit-listbox.css", "../../styles/listbox.css");

/// A drawable list option; `score` bypasses the matcher when supplied.
#[derive(Clone, Default)]
pub struct ListboxRow {
	/// Group heading, empty for an ungrouped row.
	pub group:    String,
	/// Optional decorative glyph.
	pub icon:     Option<AnyIcon>,
	/// Primary searchable text.
	pub label:    String,
	/// Dim secondary text.
	pub detail:   String,
	/// Keycap labels.
	pub keys:     Vec<String>,
	/// Destructive styling.
	pub danger:   bool,
	/// Current-value marker, independent of the keyboard highlight.
	pub selected: bool,
	/// Source-provided match score, bypassing filtering.
	pub score:    Option<f64>,
	/// Source-provided character indices to mark.
	pub marks:    Option<Vec<usize>>,
	/// The row's logical identity across row sets and queries: its option
	/// keeps its element while the key stays listed. `None`: its group and
	/// label.
	pub key:      Option<u64>,
	/// Revision of what the row's slot shows ([`Listbox::row_slot`]) beyond
	/// these fields: a change re-dresses the option and runs its slot again.
	pub revision: u64,
}

impl ListboxRow {
	/// Matches this row against a query, honoring source-provided scores and
	/// marks.
	pub fn matches(&self, query: &str) -> Option<Match> {
		if let Some(score) = self.score {
			Some(Match { score, hits: self.marks.clone().unwrap_or_default() })
		} else {
			fuzzy::fuzzy(query, &self.label)
		}
	}
}

/// Appends text with matched character indices wrapped in contiguous `<mark>`
/// elements.
pub fn mark_hits(ui: &mut Document, parent: NodeId, text: &str, hits: &[usize]) {
	let mut start = 0;
	let mut marked = false;
	for (index, (byte, _)) in text.char_indices().enumerate() {
		let next = hits.contains(&index);
		if next != marked {
			append_run(ui, parent, &text[start..byte], marked);
			start = byte;
			marked = next;
		}
	}
	append_run(ui, parent, &text[start..], marked);
}

/// Classes and highlight state for a standalone listbox row.
#[derive(Default)]
pub struct ListboxRowStyle<'a> {
	/// Additional class on the option.
	pub class:      &'a str,
	/// Additional class on the leading icon slot.
	pub lead_class: &'a str,
	/// Whether this row is the active option.
	pub active:     bool,
}

/// Nodes exposed by the standalone row renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListboxRowNodes {
	/// Option root.
	pub root:   NodeId,
	/// Leading icon slot, available even when no icon is supplied.
	pub lead:   NodeId,
	/// Primary text slot.
	pub label:  NodeId,
	/// Dim trailing text, when the row has a detail.
	pub detail: Option<NodeId>,
}

/// Dresses option `node` as `row` (its classes, state and content, replaced
/// wholesale): a retained option shows a row's new presentation.
fn fill_listbox_row(
	ui: &mut Document,
	node: NodeId,
	row: &ListboxRow,
	hits: &[usize],
	style: &ListboxRowStyle<'_>,
) -> ListboxRowNodes {
	for child in ui.children(node).to_vec() {
		ui.remove(child);
	}
	ui.add_class(node, "ck-item");
	ui.set_attr(node, "part", "row");
	if !style.class.is_empty() {
		ui.add_class(node, style.class);
	}
	ui.toggle_class(node, "danger", row.danger);
	ui.toggle_class(node, "sel", style.active);
	ui.set_attr(node, "role", "option");
	ui.set_attr(node, "aria-selected", if style.active { "true" } else { "false" });
	let lead = ui.create(Tag::Span);
	ui.add_class(lead, "ck-ic");
	if !style.lead_class.is_empty() {
		ui.add_class(lead, style.lead_class);
	}
	if let Some(icon) = row.icon {
		super::decorative_icon(ui, icon, lead);
	} else {
		ui.set_attr(lead, "hidden", true);
	}
	ui.append(node, lead);
	let label = ui.create(Tag::Span);
	ui.add_class(label, "ck-label");
	mark_hits(ui, label, &row.label, hits);
	ui.append(node, label);
	let detail = (!row.detail.is_empty()).then(|| {
		let sub = ui.create(Tag::Span);
		ui.add_class(sub, "ck-sub");
		ui.append_text(sub, &row.detail);
		ui.append(node, sub);
		sub
	});
	if !row.keys.is_empty() {
		let hint = ui.create(Tag::Span);
		ui.add_class(hint, "ck-hint");
		Kbds::default().keys(&row.keys).mount_into(ui, hint);
		ui.append(node, hint);
	}
	if row.selected {
		let check = ui.create(Tag::Span);
		ui.add_class(check, "ck-check");
		ui.set_attr(check, "aria-hidden", "true");
		ui.append_text(check, "✓");
		ui.append(node, check);
	}
	ListboxRowNodes { root: node, lead, label, detail }
}

fn append_run(ui: &mut Document, parent: NodeId, text: &str, marked: bool) {
	if text.is_empty() {
		return;
	}
	if marked {
		let mark = ui.create(Tag::Mark);
		ui.append_text(mark, text);
		ui.append(parent, mark);
	} else {
		ui.append_text(parent, text);
	}
}

/// Page length used by picker navigation.
pub const LISTBOX_PAGE: usize = 8;

/// Whether the associated query is empty, controlling Home/End behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListboxQuery {
	/// Home and End navigate the list.
	Empty,
	/// Home and End remain available for caret movement.
	NonEmpty,
}

/// Whether a changed listbox highlight is scrolled into view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListboxReveal {
	/// Leave the scroll position unchanged.
	None,
	/// Scroll just enough to reveal the active row.
	Nearest,
}

/// Resolves list navigation, wrapping arrows and preserving Home/End in
/// nonempty fields.
pub fn list_jump(ev: &Event, selected: usize, len: usize, query: ListboxQuery) -> Option<usize> {
	if len == 0 || ev.mods.primary || ev.mods.secondary || ev.mods.alt || ev.mods.shift {
		return None;
	}
	let selected = selected.min(len - 1);
	match ev.key {
		Some(Key::Down) => Some((selected + 1) % len),
		Some(Key::Up) => Some(if selected == 0 { len - 1 } else { selected - 1 }),
		Some(Key::PageDown) => Some(selected.saturating_add(LISTBOX_PAGE).min(len - 1)),
		Some(Key::PageUp) => Some(selected.saturating_sub(LISTBOX_PAGE)),
		Some(Key::Home) if query == ListboxQuery::Empty => Some(0),
		Some(Key::End) if query == ListboxQuery::Empty => Some(len - 1),
		_ => None,
	}
}

/// Matches rows with the default fuzzy ranking, returning source indices and
/// hits.
pub fn match_listbox_rows(query: &str, rows: &[ListboxRow]) -> Vec<(usize, Match)> {
	let mut found: Vec<_> = rows
		.iter()
		.enumerate()
		.filter_map(|(i, row)| {
			let matched = row.matches(query)?;
			Some((i, matched))
		})
		.collect();
	if !query.is_empty() {
		found.sort_by(|a, b| b.1.score.total_cmp(&a.1.score));
	}
	found
}

/// A matcher returns source indices and their scores in display order.
pub type ListboxMatcher = Rc<dyn Fn(&str, &[ListboxRow]) -> Vec<(usize, Match)>>;
/// How a list option was activated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationVia {
	/// Enter or another keyboard action.
	Key,
	/// A pointer click.
	Pointer,
}

/// The modifiers and input method accompanying an activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activation {
	/// Modifier keys held at activation.
	pub mods: Modifiers,
	/// Input method.
	pub via:  ActivationVia,
}

/// What a listbox emits from its root ([`Document::emit`]) for its owner:
/// the source row highlighted or activated. Owners receive it in the
/// document ([`Document::receive_action`]) or at the application edge
/// ([`stencil_ui::Document::on_action`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListboxAction {
	/// The highlight moved to this source row.
	Select(usize),
	/// This source row was activated.
	Activate(usize, Activation),
}

/// A slot fills a container when mounted or when the list is empty.
type Slot = Rc<dyn Fn(&mut Document, NodeId)>;
/// Additional content of an option as it mounts: its node and source row.
type RowSlot = Rc<dyn Fn(&mut Document, NodeId, usize)>;
/// Group decoration mounted after the group heading's text.
pub type ListboxGroupSlot = Rc<dyn Fn(&mut Document, NodeId, &str)>;

/// A reusable listbox. Attach an external input with [`Listbox::field`] or
/// drive its handle; what the user highlights and activates leaves its root
/// as a [`ListboxAction`].
pub struct Listbox {
	rows:              Vec<ListboxRow>,
	matcher:           Option<ListboxMatcher>,
	empty:             Option<Slot>,
	field:             Option<NodeId>,
	row_slot:          Option<RowSlot>,
	group_slot:        Option<ListboxGroupSlot>,
	input:             Option<NodeId>,
	keep_focus:        bool,
	class:             String,
	row_class:         String,
	/// The query a retained list filters by (the Document's `bind:value`
	/// input owns it); imperative callers use [`ListboxHandle::filter`].
	query:             String,
	initial_selection: bool,
	fade_edges:        bool,
	virtual_rows:      bool,
	hover_select:      bool,
}

impl Default for Listbox {
	fn default() -> Self {
		Self {
			rows:              Vec::new(),
			matcher:           None,
			empty:             None,
			field:             None,
			row_slot:          None,
			group_slot:        None,
			input:             None,
			keep_focus:        false,
			class:             String::new(),
			row_class:         String::new(),
			query:             String::new(),
			initial_selection: true,
			fade_edges:        false,
			virtual_rows:      false,
			hover_select:      true,
		}
	}
}

impl Listbox {
	/// Creates a list over source rows.
	pub fn new(rows: Vec<ListboxRow>) -> Self {
		Self { rows, ..Self::default() }
	}

	/// Supplies an alternative bulk matcher and ordering.
	#[must_use]
	pub fn matcher(
		mut self,
		f: impl Fn(&str, &[ListboxRow]) -> Vec<(usize, Match)> + 'static,
	) -> Self {
		self.matcher = Some(Rc::new(f));
		self
	}

	/// Mounts custom content for an empty result.
	#[must_use]
	pub fn empty(mut self, f: impl Fn(&mut Document, NodeId) + 'static) -> Self {
		self.empty = Some(Rc::new(f));
		self
	}

	/// Connects an existing input for filtering and keyboard handling.
	#[must_use]
	pub const fn field(mut self, field: NodeId) -> Self {
		self.field = Some(field);
		self
	}

	/// Mounts additional content in each option as it mounts (eagerly, or as
	/// a virtual list pulls it), indexed by the original source row.
	#[must_use]
	pub fn row_slot(mut self, slot: impl Fn(&mut Document, NodeId, usize) + 'static) -> Self {
		self.row_slot = Some(Rc::new(slot));
		self
	}

	/// Adds controls or decorations to each group heading.
	#[must_use]
	pub fn group_slot(mut self, slot: impl Fn(&mut Document, NodeId, &str) + 'static) -> Self {
		self.group_slot = Some(Rc::new(slot));
		self
	}

	/// Connects an input for accessibility without installing input or key
	/// handlers.
	#[must_use]
	pub const fn input(mut self, input: NodeId) -> Self {
		self.input = Some(input);
		self
	}

	/// Keeps pointer presses from moving focus out of the input.
	#[must_use]
	pub const fn keep_focus(mut self, keep: bool) -> Self {
		self.keep_focus = keep;
		self
	}

	/// Sets the query the list filters by (a retained list's Document-owned
	/// `bind:value`); a `ListboxHandle::filter` call overrides it.
	#[must_use]
	pub fn query(mut self, query: impl Into<String>) -> Self {
		self.query = query.into();
		self
	}

	/// Adds a class to the list root.
	#[must_use]
	pub fn class(mut self, class: impl Into<String>) -> Self {
		self.class = class.into();
		self
	}

	/// Fades the list's top and bottom edges (`.kit-scroll-fade`), for a
	/// list whose rows scroll under chrome or a floating bar.
	#[must_use]
	pub const fn fade_edges(mut self, fade: bool) -> Self {
		self.fade_edges = fade;
		self
	}

	/// Adds a class to every option.
	#[must_use]
	pub fn row_class(mut self, class: impl Into<String>) -> Self {
		self.row_class = class.into();
		self
	}

	/// Chooses whether the first result is initially highlighted.
	#[must_use]
	pub const fn initial_selection(mut self, selected: bool) -> Self {
		self.initial_selection = selected;
		self
	}

	/// Whether hovering an option highlights it (the default); clicks select
	/// and activate either way.
	#[must_use]
	pub const fn hover_select(mut self, hover: bool) -> Self {
		self.hover_select = hover;
		self
	}

	/// Mounts only the options and headings near the list's scrollport (the
	/// list root is the engine's virtual container and scrolls itself): a
	/// long list opens and refilters at the cost of what shows, not of every
	/// match. The document pulls options as its layout needs them
	/// ([`Document::bind_item_rows`]); the highlighted one stays mounted
	/// wherever it is.
	#[must_use]
	pub const fn virtual_rows(mut self, virtual_rows: bool) -> Self {
		self.virtual_rows = virtual_rows;
		self
	}

	/// Mounts the list under `parent`. DOM: `<div role="listbox">` (with the
	/// list's class) of `.ck-item` options and `.ck-group` headings, or
	/// `.ck-empty`; the connected input gets `aria-controls` and its active
	/// descendant.
	pub fn mount(self, ui: &mut Document, parent: NodeId) -> ListboxHandle {
		let root = ui.mount_component::<Self>(parent, self);
		*ui.component_state::<Self>(root)
			.expect("mounted listbox state")
	}

	fn build(self, ui: &mut Document, parent: NodeId) -> ListboxHandle {
		let field = self.field;
		let query = self.query;
		let input = self.input.or(field);
		let root = ui.create(Tag::Div);
		ui.set_attr(root, "role", "listbox");
		// Capture handlers decide whether a pan lets go of the keyboard
		// before the option can prevent the press. Keep its anchor focused.
		if self.keep_focus {
			ui.set_attr(root, "data-preserve-focus", true);
		}
		let id = format!("listbox-{root:?}");
		ui.set_attr(root, "id", id.clone());
		if let Some(input) = input {
			ui.set_attr(input, "aria-controls", id);
			ui.set_attr(input, "aria-expanded", "true");
		}
		ui.toggle_class(root, "kit-scroll-fade", self.fade_edges);
		if !self.class.is_empty() {
			ui.add_class(root, &self.class);
		}
		ui.append(parent, root);
		let virtual_rows = self.virtual_rows;
		ui.set_state(root, State {
			rows: Rc::new(self.rows),
			shown: Vec::new(),
			hits: Vec::new(),
			entries: Vec::new(),
			entry_of: Vec::new(),
			nodes: Vec::new(),
			groups: Vec::new(),
			selected: None,
			matcher: self.matcher,
			empty: self.empty,
			row_slot: self.row_slot,
			group_slot: self.group_slot,
			keys: Vec::new(),
			anchor: input,
			scroller: root,
			hover_select: self.hover_select,
			empty_nodes: None,
			keep_focus: self.keep_focus,
			row_class: self.row_class,
			initial_selection: self.initial_selection,
			virtual_rows,
			extents: [None; 2],
		});
		let handle = ListboxHandle { root, input };
		handle.filter(ui, &query);
		if let Some(field) = field {
			ui.on_event(field, EventKind::Input, move |doc, _| {
				let query = doc.input_value(field).to_owned();
				handle.filter(doc, &query);
			});
			ui.on_event(field, EventKind::KeyDown, move |doc, ev| {
				let query = if doc.input_value(field).is_empty() {
					ListboxQuery::Empty
				} else {
					ListboxQuery::NonEmpty
				};
				if handle.key(doc, ev, query) {
					ev.prevent();
					ev.stop();
				}
			});
		}
		handle
	}
}

impl RetainedComponent for Listbox {
	type Action = ListboxAction;
	type Props<'a> = Listbox;
	type State = ListboxHandle;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("listbox", &LISTBOX_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Listbox) -> (NodeId, ListboxHandle) {
		let handle = props.build(doc, parent);
		(handle.root, handle)
	}

	fn patch(doc: &mut Document, _root: NodeId, state: &mut ListboxHandle, props: Listbox) {
		let query = props.query;
		state.set_rows(doc, props.rows, &query);
	}
}

/// One entry of a listbox's displayed sequence (a virtual list's item).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
	/// The heading of group `groups[i]`.
	Head(usize),
	/// The option at display position `i`.
	Row(usize),
}

/// What a virtual list estimates a heading and an option at (CSS px) until
/// it has laid one out.
const ESTIMATE: [f32; 2] = [32.0, 36.0];

struct State {
	rows:              Rc<Vec<ListboxRow>>,
	/// Each displayed option's source row, by position.
	shown:             Vec<usize>,
	/// Each displayed option's matched characters.
	hits:              Vec<Vec<usize>>,
	/// Headings and options in display order.
	entries:           Vec<Entry>,
	/// Each displayed option's entry.
	entry_of:          Vec<usize>,
	/// Each displayed option's element while mounted.
	nodes:             Vec<Option<NodeId>>,
	/// Each group's label and heading element while mounted.
	groups:            Vec<(String, Option<NodeId>)>,
	selected:          Option<usize>,
	matcher:           Option<ListboxMatcher>,
	empty:             Option<Slot>,
	row_slot:          Option<RowSlot>,
	group_slot:        Option<ListboxGroupSlot>,
	/// Each entry's identity ([`entry_keys`]), in display order.
	keys:              Vec<u64>,
	/// The input the list is the popup of (`aria-controls`, its active
	/// descendant), while it has one ([`ListboxHandle::set_anchor`]).
	anchor:            Option<NodeId>,
	/// The outermost box that scrolls the options: the list, or a host's box
	/// around it ([`ListboxHandle::set_scroller`]).
	scroller:          NodeId,
	/// Hovering an option highlights it ([`Listbox::hover_select`]).
	hover_select:      bool,
	/// The eager empty slot's children while nothing matches (an empty
	/// vector for a virtual list, whose model owns the empty content).
	empty_nodes:       Option<Vec<NodeId>>,
	keep_focus:        bool,
	row_class:         String,
	initial_selection: bool,
	virtual_rows:      bool,
	/// The window px a virtual list last laid out a heading and an option
	/// at: what entries it has not shown yet are estimated at.
	extents:           [Option<f32>; 2],
}

/// Distinct identities of a list's entries: a heading by its label, an
/// option by its row's key (else its group and label). An entry listed again
/// keeps its element and measured extent.
fn entry_keys(
	rows: &[ListboxRow],
	shown: &[usize],
	groups: &[(String, Option<NodeId>)],
	entries: &[Entry],
) -> Vec<u64> {
	let mut seen = stencil_hash::HashSet::<u64>::default();
	entries
		.iter()
		.map(|entry| {
			let mut key = match *entry {
				Entry::Head(g) => stencil_hash::hash((0u8, &groups[g].0)),
				Entry::Row(p) => {
					let row = &rows[shown[p]];
					row.key.map_or_else(
						|| stencil_hash::hash((1u8, &row.group, &row.label)),
						|key| stencil_hash::hash((2u8, key)),
					)
				},
			};
			while !seen.insert(key) {
				key = key.wrapping_add(0x9e37_79b9_7f4a_7c15);
			}
			key
		})
		.collect()
}

/// What an entry shows, apart from its highlight: a change re-dresses its
/// retained element.
fn entry_stamp(rows: &[ListboxRow], shown: &[usize], hits: &[Vec<usize>], entry: Entry) -> u64 {
	match entry {
		Entry::Head(_) => 0,
		Entry::Row(p) => {
			let row = &rows[shown[p]];
			stencil_hash::hash((
				shown[p],
				&row.label,
				&row.detail,
				&row.keys,
				row.danger,
				row.selected,
				row.revision,
				row.marks.as_deref().unwrap_or(&hits[p]),
			))
		},
	}
}

/// Handle to a mounted listbox and its per-node state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListboxHandle {
	/// Listbox root.
	pub root:  NodeId,
	/// The connected external query input, if any.
	pub input: Option<NodeId>,
}

impl Handle for ListboxHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}

/// Whether `node`'s `attr` is one a list set: its value starts with `prefix`.
fn owns(doc: &Document, node: NodeId, attr: &str, prefix: &str) -> bool {
	doc.attr(node, attr)
		.and_then(stencil_ui::AttrValue::text)
		.is_some_and(|v| v.starts_with(prefix))
}

/// What an option knows of its list: which list and display position it
/// shows, so a released element is never taken for a live one.
#[derive(Clone, Copy)]
struct OptionOf {
	list:     NodeId,
	/// Its display position now (options re-bind as the rows reorder).
	position: usize,
	/// What it shows ([`entry_stamp`]).
	stamp:    u64,
}

impl ListboxHandle {
	/// Replaces rows and filters them for `query`.
	pub fn set_rows(self, ui: &mut Document, rows: Vec<ListboxRow>, query: &str) {
		self.relist(ui, query, Some(rows));
	}

	/// Filters and redraws the list, retaining a valid highlight.
	pub fn filter(self, ui: &mut Document, query: &str) {
		self.relist(ui, query, None);
	}

	fn relist(self, ui: &mut Document, query: &str, replacement: Option<Vec<ListboxRow>>) {
		let Some(s) = ui.state::<State>(self.root) else {
			return;
		};
		// Demand can still bind the previous display positions until the new
		// rows, positions and keys have been published together.
		// Filtering the same source can change only a retained option's
		// marks. A custom slot still gets its usual full rebind.
		let filtering = replacement.is_none() && !s.virtual_rows && s.row_slot.is_none();
		let rows = replacement.map_or_else(|| Rc::clone(&s.rows), Rc::new);
		let mut matches = if let Some(matcher) = &s.matcher {
			matcher(query, &rows)
		} else {
			match_listbox_rows(query, &rows)
		};
		matches.retain(|(i, _)| *i < rows.len());
		let (empty, virtual_rows) = (s.empty.clone(), s.virtual_rows);
		// The highlighted option's identity, kept through reorders.
		let was = s
			.selected
			.and_then(|p| s.entry_of.get(p))
			.and_then(|&e| s.keys.get(e))
			.copied();
		let selected = if matches.is_empty() {
			None
		} else {
			s.selected
				.map(|i| i.min(matches.len() - 1))
				.or(if s.initial_selection { Some(0) } else { None })
		};
		// Headings and options in display order: a heading leads each run of
		// a nonempty group.
		let mut entries = Vec::with_capacity(matches.len() + 8);
		let mut entry_of = Vec::with_capacity(matches.len());
		let mut groups: Vec<(String, Option<NodeId>)> = Vec::new();
		let mut group = "";
		for (position, (index, _)) in matches.iter().enumerate() {
			let row = &rows[*index];
			if row.group != group {
				group = &row.group;
				if !group.is_empty() {
					entries.push(Entry::Head(groups.len()));
					groups.push((row.group.clone(), None));
				}
			}
			entry_of.push(entries.len());
			entries.push(Entry::Row(position));
		}
		let shown: Vec<usize> = matches.iter().map(|(i, _)| *i).collect();
		let hits: Vec<_> = matches.into_iter().map(|(_, m)| m.hits).collect();
		let positions = shown.len();
		let count = entries.len();
		let keys = entry_keys(&rows, &shown, &groups, &entries);
		// The highlight stays on its option where it is still listed; else
		// it takes the nearest position.
		let selected = was
			.and_then(|key| keys.iter().position(|&k| k == key))
			.and_then(|e| match entries[e] {
				Entry::Row(position) => Some(position),
				Entry::Head(_) => None,
			})
			.or(selected);
		let pinned = selected.map(|p| entry_of[p]);
		let stamps: Vec<u64> = entries
			.iter()
			.map(|&entry| entry_stamp(&rows, &shown, &hits, entry))
			.collect();
		if virtual_rows && count > 0 {
			self.remember_extents(ui);
		}
		let (empty_nodes, previous) = match ui.state_mut::<State>(self.root) {
			Some(s) => {
				s.rows = rows;
				let previous = std::mem::replace(&mut s.shown, shown);
				s.hits = hits;
				s.entries = entries;
				s.entry_of = entry_of;
				s.nodes = vec![None; positions];
				s.groups = groups;
				s.selected = selected;
				s.keys.clone_from(&keys);
				(s.empty_nodes.take(), filtering.then_some(previous))
			},
			None => return,
		};
		if virtual_rows && (empty_nodes.is_some() || count == 0) {
			// Swapping between eager empty content and pulled options also
			// retires the previous model's demand callback.
			if ui.items_revision(self.root).is_some() {
				ui.clear_items(self.root);
			}
			for node in ui.children(self.root).to_vec() {
				ui.remove(node);
			}
		} else if let Some(nodes) = empty_nodes {
			for node in nodes {
				if ui.contains(node) && ui.parent(node) == Some(self.root) {
					ui.remove(node);
				}
			}
		}
		if virtual_rows {
			if count > 0 {
				// The document keeps the elements of listed keys, re-binding
				// those whose presentation changed, and releases the rest.
				// Estimates must not force a layout of the previous item model.
				let zoom = ui.node(self.root).style().computed.zoom();
				let state = ui.state::<State>(self.root).expect("mounted listbox");
				let px = [0, 1].map(|i| state.extents[i].unwrap_or(zoom * ESTIMATE[i]));
				let estimates: Vec<_> = state
					.entries
					.iter()
					.map(|e| px[usize::from(matches!(e, Entry::Row(_)))])
					.collect();
				ui.sync_items(
					self.root,
					stencil_ui::ItemSelection::Widget,
					keys.iter().copied().zip(stamps.iter().copied()),
					|i, _| estimates[i],
				);
				ui.on_item_demand(self.root, move |doc, root| {
					doc.bind_item_rows(root, |doc, entry, _, old| self.bind(doc, entry, old));
				});
				ui.pin_item(self.root, pinned);
			}
		} else {
			ui.reconcile_appended_children::<State, _, _>(
				self.root,
				keys
					.iter()
					.copied()
					.enumerate()
					.map(|(entry, key)| (key, entry)),
				|ui, _, _, &entry| self.build(ui, entry, stamps[entry]),
				|ui, node, _, &entry| {
					self.rebind(ui, entry, node, stamps[entry], previous.as_deref());
				},
			);
		}
		if positions == 0 {
			let empty_nodes = if let Some(empty) = empty {
				// A slot can insert several children. Record only those it
				// adds, leaving the host's children alone on the next relist.
				let unmanaged = (!virtual_rows).then(|| ui.children(self.root).to_vec());
				empty(ui, self.root);
				unmanaged.map_or_else(Vec::new, |unmanaged| {
					ui.children(self.root)
						.iter()
						.copied()
						.filter(|node| !unmanaged.contains(node))
						.collect()
				})
			} else {
				let el = ui.create(Tag::Div);
				ui.add_class(el, "ck-empty");
				ui.set_attr(el, "part", "empty");
				ui.append_text(el, &stencil_i18n::tr!("search.no_matches"));
				ui.append(self.root, el);
				if virtual_rows { Vec::new() } else { vec![el] }
			};
			if virtual_rows {
				// Empty content is eager, not selectable. Give its actual children
				// measured slots so the list has a model and a natural height even
				// before the first options arrive. Only option rows need demand.
				let children = ui.children(self.root).to_vec();
				let estimate = ui.node(self.root).style().computed.zoom() * ESTIMATE[1];
				ui.sync_items(
					self.root,
					stencil_ui::ItemSelection::Widget,
					children.iter().map(|&node| (stencil_hash::hash(node), 0)),
					|_, _| estimate,
				);
				ui.set_mounted_items(self.root, 0, &children);
			}
			if let Some(s) = ui.state_mut::<State>(self.root) {
				s.empty_nodes = Some(empty_nodes);
			}
		}
		self.sync_active(ui);
		ui.clamp_scroll(self.root);
	}

	/// Builds entry `entry`'s element (detached), showing `stamp`, its
	/// option selected or not, and records it.
	fn build(self, ui: &mut Document, entry: usize, stamp: u64) -> NodeId {
		let head = matches!(
			ui.state::<State>(self.root)
				.and_then(|s| s.entries.get(entry).copied()),
			Some(Entry::Head(_))
		);
		let node = ui.create(Tag::Div);
		if !head {
			let keep = ui.state::<State>(self.root).is_some_and(|s| s.keep_focus);
			if keep {
				// A finger still scrolls a list taller than its room.
				ui.on_event(node, EventKind::PointerDown, move |doc, ev| {
					ev.prevent();
					let scroller = doc
						.state::<State>(self.root)
						.map_or(self.root, |s| s.scroller);
					if [self.root, scroller]
						.into_iter()
						.any(|node| doc.user_scrollable(node)[1])
					{
						doc.let_press_pan(scroller);
					}
				});
			}
			// The option reads where it shows as the event arrives: a retained
			// one moves as the rows reorder.
			let handle = self;
			if ui.state::<State>(self.root).is_some_and(|s| s.hover_select) {
				ui.on_event(node, EventKind::PointerMove, move |doc, ev| {
					if let Some(o) = doc.state::<OptionOf>(ev.current).copied() {
						handle.select(doc, Some(o.position), ListboxReveal::None);
					}
				});
			}
			ui.on_event(node, EventKind::Click, move |doc, ev| {
				ev.stop();
				if let Some(o) = doc.state::<OptionOf>(ev.current).copied() {
					handle.select(doc, Some(o.position), ListboxReveal::None);
					handle.activate(doc, &Activation { mods: ev.mods, via: ActivationVia::Pointer });
				}
			});
		}
		self.dress(ui, entry, node, stamp);
		node
	}

	/// Binds retained element `node` to entry `entry` (its position, its
	/// highlight), re-dressing it when what it shows changed (`stamp`).
	fn rebind(
		self,
		ui: &mut Document,
		entry: usize,
		node: NodeId,
		stamp: u64,
		previous: Option<&[usize]>,
	) -> NodeId {
		let old = ui.state::<OptionOf>(node).copied();
		let mut same = old.is_some_and(|o| o.stamp == stamp);
		// Keep the icon, detail, keycaps and checkmark when only the query
		// changed. A duplicate key may now name a different source row.
		if !same
			&& let (Some(previous), Some(old)) = (previous, old)
			&& let Some(s) = ui.state::<State>(self.root)
			&& let Some(&Entry::Row(position)) = s.entries.get(entry)
			&& previous.get(old.position) == Some(&s.shown[position])
			&& let Some(&label) = ui
				.children(node)
				.iter()
				.find(|&&n| ui.has_class(n, "ck-label"))
		{
			let rows = Rc::clone(&s.rows);
			let row = &rows[s.shown[position]];
			let hits = s.hits[position].clone();
			while let Some(&child) = ui
				.children(label)
				.iter()
				.rfind(|&&n| ui.node(n).pseudo.is_none())
			{
				ui.remove(child);
			}
			mark_hits(ui, label, &row.label, row.marks.as_deref().unwrap_or(&hits));
			same = true;
		}
		let Some(s) = ui.state_mut::<State>(self.root) else {
			return node;
		};
		match s.entries.get(entry).copied() {
			Some(Entry::Row(position)) if same => {
				s.nodes[position] = Some(node);
				let on = s.selected == Some(position);
				ui.set_state(node, OptionOf { list: self.root, position, stamp });
				ui.toggle_class(node, "sel", on);
				ui.set_attr(node, "aria-selected", if on { "true" } else { "false" });
			},
			Some(Entry::Head(g)) => s.groups[g].1 = Some(node),
			Some(Entry::Row(_)) => self.dress(ui, entry, node, stamp),
			None => {},
		}
		node
	}

	/// Dresses `node` as entry `entry` showing `stamp`: a heading's label and
	/// slot, or an option's content, state and slot; and records it.
	fn dress(self, ui: &mut Document, entry: usize, node: NodeId, stamp: u64) {
		let Some(s) = ui.state::<State>(self.root) else {
			return;
		};
		match s.entries.get(entry).copied() {
			Some(Entry::Head(g)) => {
				let label = s.groups[g].0.clone();
				let slot = s.group_slot.clone();
				for child in ui.children(node).to_vec() {
					ui.remove(child);
				}
				ui.add_class(node, "ck-group");
				ui.set_attr(node, "part", "group");
				ui.append_text(node, &label);
				if let Some(slot) = slot {
					slot(ui, node, &label);
				}
				if let Some(s) = ui.state_mut::<State>(self.root) {
					s.groups[g].1 = Some(node);
				}
			},
			Some(Entry::Row(position)) => {
				let index = s.shown[position];
				let rows = Rc::clone(&s.rows);
				let hits = s.hits[position].clone();
				let (row_slot, row_class, active) =
					(s.row_slot.clone(), s.row_class.clone(), s.selected == Some(position));
				let row = &rows[index];
				let style = ListboxRowStyle { class: &row_class, active, ..ListboxRowStyle::default() };
				fill_listbox_row(ui, node, row, row.marks.as_deref().unwrap_or(&hits), &style);
				ui.set_attr(node, "id", format!("listbox-{:?}-option-{index}", self.root));
				if let Some(slot) = &row_slot {
					slot(ui, node, index);
				}
				ui.set_state(node, OptionOf { list: self.root, position, stamp });
				if let Some(s) = ui.state_mut::<State>(self.root) {
					s.nodes[position] = Some(node);
				}
			},
			None => {},
		}
	}

	/// Binds a virtual list's entry `entry`: builds it, or keeps `old`, the
	/// element the document shows for the same key, re-binding it
	/// ([`Document::bind_item_rows`]).
	fn bind(self, ui: &mut Document, entry: usize, old: Option<NodeId>) -> NodeId {
		let stamp = ui
			.state::<State>(self.root)
			.map_or(0, |s| entry_stamp(&s.rows, &s.shown, &s.hits, s.entries[entry]));
		match old {
			Some(node) => self.rebind(ui, entry, node, stamp, None),
			None => self.build(ui, entry, stamp),
		}
	}

	/// The mounted element of the option at display `position`, if the
	/// document still shows it (a virtual list releases what scrolls away).
	fn live(self, ui: &Document, node: Option<NodeId>, position: usize) -> Option<NodeId> {
		node.filter(|&n| {
			ui.state::<OptionOf>(n)
				.is_some_and(|o| o.list == self.root && o.position == position)
		})
	}

	/// Keeps the extents a virtual list laid its mounted heading and option
	/// out at, for the entries it lists next.
	fn remember_extents(self, ui: &mut Document) {
		let Some(s) = ui.state::<State>(self.root) else {
			return;
		};
		let mut extents = s.extents;
		for i in ui.mounted_items(self.root) {
			let Some(entry) = s.entries.get(i) else {
				continue;
			};
			let extent = ui.item_extent(self.root, i);
			if extent.epoch != 0 {
				extents[usize::from(matches!(entry, Entry::Row(_)))] = Some(extent.px);
			}
		}
		if let Some(s) = ui.state_mut::<State>(self.root) {
			s.extents = extents;
		}
	}

	/// Clears the highlight before a fresh filtering operation.
	pub fn clear_selection(self, ui: &mut Document) {
		if let Some(s) = ui.state_mut::<State>(self.root) {
			s.selected = None;
		}
		self.sync_active(ui);
	}

	/// Returns the highlighted display index.
	pub fn selected(self, ui: &Document) -> Option<usize> {
		ui.state::<State>(self.root).and_then(|s| s.selected)
	}

	/// Returns each displayed source index whose option is mounted, and its
	/// node (a virtual list mounts those near its scrollport and the
	/// highlighted one).
	pub fn shown_nodes(self, ui: &Document) -> Vec<(usize, NodeId)> {
		ui.state::<State>(self.root).map_or_else(Vec::new, |s| {
			s.shown
				.iter()
				.zip(&s.nodes)
				.enumerate()
				.filter_map(|(p, (&index, &node))| Some((index, self.live(ui, node, p)?)))
				.collect()
		})
	}

	/// Returns each mounted group label and its heading node.
	pub fn group_nodes(self, ui: &Document) -> Vec<(String, NodeId)> {
		ui.state::<State>(self.root).map_or_else(Vec::new, |s| {
			s.groups
				.iter()
				.filter_map(|(label, node)| Some((label.clone(), (*node).filter(|&n| ui.contains(n))?)))
				.collect()
		})
	}

	/// Returns the highlighted row's original source index.
	pub fn selected_source(self, ui: &Document) -> Option<usize> {
		ui.state::<State>(self.root)
			.and_then(|s| s.selected.and_then(|i| s.shown.get(i)).copied())
	}

	/// Selects a visible source row and returns whether it was found.
	pub fn select_source(self, ui: &mut Document, index: usize, reveal: ListboxReveal) -> bool {
		let position = ui
			.state::<State>(self.root)
			.and_then(|s| s.shown.iter().position(|&source| source == index));
		if let Some(position) = position {
			self.select(ui, Some(position), reveal);
			true
		} else {
			false
		}
	}

	/// Returns the number of displayed options.
	pub fn len(self, ui: &Document) -> usize {
		ui.state::<State>(self.root).map_or(0, |s| s.shown.len())
	}

	/// Moves the highlight to display position `selected` and optionally
	/// reveals it; a changed highlight emits [`ListboxAction::Select`].
	pub fn select(self, ui: &mut Document, selected: Option<usize>, reveal: ListboxReveal) {
		let Some(s) = ui.state_mut::<State>(self.root) else {
			return;
		};
		let selected = selected.filter(|&i| i < s.shown.len());
		let old = std::mem::replace(&mut s.selected, selected);
		let (old_node, node, index, entry, virtual_rows) = (
			old.and_then(|i| s.nodes.get(i).copied().flatten().map(|n| (i, n))),
			selected.and_then(|i| s.nodes.get(i).copied().flatten().map(|n| (i, n))),
			selected.and_then(|i| s.shown.get(i)).copied(),
			selected.and_then(|i| s.entry_of.get(i)).copied(),
			s.virtual_rows,
		);
		if let Some(n) = old_node.and_then(|(i, n)| self.live(ui, Some(n), i)) {
			ui.remove_class(n, "sel");
			ui.set_attr(n, "aria-selected", "false");
		}
		if let Some(n) = node.and_then(|(i, n)| self.live(ui, Some(n), i)) {
			ui.add_class(n, "sel");
			ui.set_attr(n, "aria-selected", "true");
			if reveal == ListboxReveal::Nearest && !virtual_rows {
				ui.scroll_into_view(n, ScrollBlock::Nearest);
			}
		}
		if virtual_rows {
			// The highlighted option stays mounted (it is the input's active
			// descendant) and mounts selected when it was not.
			ui.pin_item(self.root, entry);
			if reveal == ListboxReveal::Nearest
				&& let Some(entry) = entry
			{
				ui.reveal_item(self.root, entry, ScrollBlock::Nearest);
			}
		}
		self.sync_active(ui);
		if old != selected
			&& let Some(i) = index
		{
			ui.emit(self.root, ListboxAction::Select(i));
		}
	}

	fn sync_active(self, ui: &mut Document) {
		let Some((input, active)) = ui
			.state::<State>(self.root)
			.and_then(|s| Some((s.anchor?, s.selected.and_then(|i| s.shown.get(i)).copied())))
		else {
			return;
		};
		if let Some(index) = active {
			ui.set_attr(
				input,
				"aria-activedescendant",
				format!("listbox-{:?}-option-{index}", self.root),
			);
		} else if owns(
			ui,
			input,
			"aria-activedescendant",
			&format!("listbox-{:?}-option-", self.root),
		) {
			ui.remove_attr(input, "aria-activedescendant");
		}
	}

	/// The input the list is the popup of now, if any.
	pub fn anchor(self, ui: &Document) -> Option<NodeId> {
		ui.state::<State>(self.root).and_then(|s| s.anchor)
	}

	/// Makes `anchor` the input the list is the popup of (`None`: none): the
	/// old one lets go of it, the new one controls it and names its
	/// highlighted option.
	pub fn set_anchor(self, ui: &mut Document, anchor: Option<NodeId>) {
		let Some(s) = ui.state_mut::<State>(self.root) else {
			return;
		};
		let old = std::mem::replace(&mut s.anchor, anchor);
		// Only what this list set: a newer popup may own the input now.
		if let Some(old) = old.filter(|&old| Some(old) != anchor && ui.contains(old)) {
			let id = format!("listbox-{:?}", self.root);
			if ui
				.attr(old, "aria-controls")
				.and_then(stencil_ui::AttrValue::text)
				.is_some_and(|v| v == id.as_str())
			{
				ui.remove_attr(old, "aria-controls");
				ui.set_attr(old, "aria-expanded", "false");
			}
			if owns(ui, old, "aria-activedescendant", &format!("{id}-option-")) {
				ui.remove_attr(old, "aria-activedescendant");
			}
		}
		if let Some(new) = anchor {
			ui.set_attr(new, "aria-controls", format!("listbox-{:?}", self.root));
			ui.set_attr(new, "aria-expanded", "true");
		}
		self.sync_active(ui);
	}

	/// Names the host's box around the list that scrolls it: a finger dragging
	/// over the options scrolls the list, then that box, and nothing around
	/// them.
	pub fn set_scroller(self, ui: &mut Document, scroller: NodeId) {
		if let Some(s) = ui.state_mut::<State>(self.root) {
			s.scroller = scroller;
		}
	}

	/// Activates the highlighted source row: emits
	/// [`ListboxAction::Activate`].
	pub fn activate(self, ui: &mut Document, activation: &Activation) {
		let index = ui
			.state::<State>(self.root)
			.and_then(|s| s.selected.and_then(|i| s.shown.get(i)).copied());
		if let Some(i) = index {
			ui.emit(self.root, ListboxAction::Activate(i, *activation));
		}
	}

	/// Handles navigation and Enter on an external input; returns whether
	/// consumed.
	pub fn key(self, ui: &mut Document, ev: &Event, query: ListboxQuery) -> bool {
		let len = self.len(ui);
		let current = self.selected(ui);
		if let Some(key) = ev.key {
			if current.is_none()
				&& len > 0
				&& matches!(key, Key::Down | Key::Up)
				&& !ev.mods.primary
				&& !ev.mods.secondary
				&& !ev.mods.alt
				&& !ev.mods.shift
			{
				self.select(
					ui,
					Some(if key == Key::Down { 0 } else { len - 1 }),
					ListboxReveal::Nearest,
				);
				return true;
			}
			if let Some(next) = list_jump(ev, current.unwrap_or(0), len, query) {
				self.select(ui, Some(next), ListboxReveal::Nearest);
				return true;
			}
			if key == Key::Enter && current.is_some() {
				self.activate(ui, &Activation { mods: ev.mods, via: ActivationVia::Key });
				return true;
			}
		}
		false
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn row(label: &str, key: u64) -> ListboxRow {
		ListboxRow { label: label.to_owned(), key: Some(key), ..ListboxRow::default() }
	}

	#[test]
	fn shrinking_a_virtual_list_before_layout_binds_only_the_new_matches() {
		let mut doc = Document::new();
		doc.set_viewport(320.0, 200.0, 1.0);
		let body = doc.body();
		let list = Listbox::new(vec![row("a", 1), row("b", 2), row("c", 3)])
			.virtual_rows(true)
			.mount(&mut doc, body);
		list.set_rows(&mut doc, vec![row("c", 3)], "");
		doc.update(0.0);
		let shown = list.shown_nodes(&doc);
		assert_eq!(shown.len(), 1);
		assert_eq!(doc.text_content(shown[0].1), "c");
		assert_eq!(shown[0].0, 0);
	}

	/// A finger dragging over the options scrolls the list; the sheet around
	/// it, which scrolls and follows vertical drags itself, stays still, also
	/// once the list is at its end.
	#[test]
	fn a_finger_scrolls_the_list_and_leaves_the_sheet_around_it() {
		use stencil_ui::{InputEvent, Pointer, PointerButton, PointerType};

		let mut doc = Document::new();
		doc.set_viewport(320.0, 400.0, 1.0);
		let body = doc.body();
		let sheet = doc.create(Tag::Div);
		doc.append(body, sheet);
		doc.set_style(sheet, "height:200px;overflow-y:auto");
		doc.set_attr(sheet, "data-gesture-drag", "y");
		let rows = (0..20).map(|i| row(&format!("row {i}"), i)).collect();
		let list = Listbox::new(rows).keep_focus(true).mount(&mut doc, sheet);
		doc.set_style(list.root(), "height:150px;overflow-y:auto");
		let rest = doc.create(Tag::Div);
		doc.append(sheet, rest);
		doc.set_style(rest, "height:400px");
		doc.update(0.0);
		assert!(doc.user_scrollable(sheet)[1], "the sheet has room to scroll");
		let end = doc.max_scroll(list.root()).y;
		let pointer = Pointer { kind: PointerType::Touch, id: 1, ..Pointer::MOUSE };
		let (button, mods) = (PointerButton::Primary, Modifiers::default());
		let at = doc.rect(list.root()).raw().center();
		let (x, y) = (at.x, at.y + 50.0);
		for (from, to) in [(0.0, 100.0), (end, end)] {
			doc.set_scroll(list.root(), 0.0, from);
			doc.update(doc.now + 2_000.0);
			doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
			doc.handle_input(InputEvent::PointerMove { x, y: y - 100.0, pointer, mods });
			assert!(!doc.gesture_won(sheet), "the sheet does not follow the finger");
			doc.handle_input(InputEvent::PointerCancel { id: 1 });
			assert_eq!(doc.node(list.root()).scroll[1], to);
			assert_eq!(doc.node(sheet).scroll[1], 0.0, "the sheet stays still");
		}
	}

	/// New rows that reorder or stream in keep the highlight, and so Enter,
	/// on the same logical option and its element.
	#[test]
	fn the_highlight_stays_on_its_option_as_rows_reorder() {
		let mut doc = Document::new();
		let body = doc.body();
		let list = Listbox::new(vec![row("a", 1), row("b", 2), row("c", 3)]).mount(&mut doc, body);
		list.select(&mut doc, Some(1), ListboxReveal::None);
		let b = list.shown_nodes(&doc)[1].1;
		list.set_rows(&mut doc, vec![row("d", 4), row("c", 3), row("a", 1), row("b", 2)], "");
		assert_eq!(list.selected(&doc), Some(3));
		assert_eq!(list.selected_source(&doc), Some(3));
		assert_eq!(list.shown_nodes(&doc)[3].1, b, "the option keeps its element");
		list.set_rows(&mut doc, vec![row("a", 1), row("c", 3)], "");
		assert_eq!(list.selected(&doc), Some(1), "gone: the nearest position");
	}

	#[test]
	fn filtering_updates_marks_and_does_not_mix_up_duplicate_keys() {
		let mut doc = Document::new();
		let body = doc.body();
		let list = Listbox::new(vec![row("Alpha", 1), row("Beta", 1)]).mount(&mut doc, body);
		let option = list.shown_nodes(&doc)[0].1;
		for (query, label, marked) in
			[("al", "Alpha", "Al"), ("alp", "Alpha", "Alp"), ("be", "Beta", "Be")]
		{
			list.filter(&mut doc, query);
			assert_eq!(list.shown_nodes(&doc)[0].1, option);
			assert_eq!(doc.text_content(option), label);
			let marks = doc.query_all("mark").unwrap();
			assert_eq!(marks.len(), 1);
			assert_eq!(doc.text_content(marks[0]), marked);
		}
		list.filter(&mut doc, "");
		assert!(doc.query_all("mark").unwrap().is_empty());
		assert_eq!(doc.text_content(option), "Alpha");
	}

	#[test]
	fn eager_filters_keep_unmanaged_children_and_replace_only_owned_empty_content() {
		let mut doc = Document::new();
		let body = doc.body();
		let list = Listbox::new(vec![row("Alpha", 1), row("Beta", 1)])
			.matcher(|query, rows| {
				rows
					.iter()
					.enumerate()
					.filter(|(_, r)| r.label.contains(query))
					.map(|(i, _)| (i, Match { score: 0.0, hits: Vec::new() }))
					.collect()
			})
			.row_slot(|doc, option, index| {
				doc.append_text(option, &format!("slot-{index}"));
			})
			.empty(|doc, parent| {
				doc.append_text(parent, "No results");
				doc.append_text(parent, "Try another query");
			})
			.mount(&mut doc, body);
		let [alpha, beta] = doc.children(list.root).try_into().unwrap();
		let header = doc.append_text(list.root, "Header");
		let note = doc.append_text(list.root, "Note");
		doc.insert_before(list.root, note, Some(beta));

		// Even the same results must follow unmanaged children, in their
		// existing relative order, without rebuilding the results.
		list.filter(&mut doc, "");
		assert_eq!(doc.children(list.root), [note, header, alpha, beta]);

		// Duplicate row keys reuse the first option, now displaying the
		// second source row and its custom slot.
		list.filter(&mut doc, "Beta");
		assert_eq!(doc.children(list.root), [note, header, alpha]);
		assert_eq!(doc.text_content(alpha), "Betaslot-1");
		assert!(!doc.contains(beta));

		list.filter(&mut doc, "missing");
		let [_, _, empty, hint] = doc.children(list.root).try_into().unwrap();
		assert_eq!(doc.children(list.root), [note, header, empty, hint]);
		assert_eq!(doc.text_content(empty), "No results");
		assert_eq!(doc.text_content(hint), "Try another query");
		assert!(!doc.contains(alpha));

		doc.remove(hint);
		let late = doc.append_text(list.root, "Late");
		list.filter(&mut doc, "still missing");
		let [_, _, _, next_empty, next_hint] = doc.children(list.root).try_into().unwrap();
		assert_eq!(doc.children(list.root), [note, header, late, next_empty, next_hint]);
		assert!(!doc.contains(empty) && !doc.contains(hint));

		list.filter(&mut doc, "Beta");
		let option = list.shown_nodes(&doc)[0].1;
		assert_eq!(doc.children(list.root), [note, header, late, option]);
		assert_eq!(doc.text_content(option), "Betaslot-1");
		assert!(!doc.contains(next_empty) && !doc.contains(next_hint));
	}

	/// An eager grouped list reconciles in place: rows that stay keep their
	/// elements and highlight through edits, filters and group reorders, and
	/// the document shows headings and options in display order.
	#[test]
	fn grouped_rows_keep_their_elements_in_display_order_through_edits_and_filters() {
		fn grouped(group: &str, label: &str, key: u64) -> ListboxRow {
			ListboxRow { group: group.to_owned(), ..row(label, key) }
		}
		/// Headings (`# label`) and options in document order, the
		/// highlighted option marked `*`.
		fn shown(doc: &Document, list: ListboxHandle) -> Vec<String> {
			doc.children(list.root)
				.iter()
				.filter_map(|&n| {
					let text = doc.text_content(n);
					if doc.has_class(n, "ck-group") {
						return Some(format!("# {text}"));
					}
					if !doc.has_class(n, "ck-item") {
						return None;
					}
					let sel = doc.has_class(n, "sel");
					let aria = doc
						.attr(n, "aria-selected")
						.and_then(stencil_ui::AttrValue::text)
						.is_some_and(|v| v == "true");
					assert_eq!(aria, sel, "{text}: aria-selected follows the highlight");
					Some(if sel { format!("{text}*") } else { text })
				})
				.collect()
		}
		fn node(doc: &Document, list: ListboxHandle, text: &str) -> NodeId {
			doc.children(list.root)
				.iter()
				.copied()
				.find(|&n| doc.text_content(n) == text)
				.expect("listed")
		}

		let mut doc = Document::new();
		let body = doc.body();
		// Substring filtering in source order keeps the expected order exact.
		let list = Listbox::new(vec![
			grouped("Files", "a", 1),
			grouped("Files", "b", 2),
			grouped("Files", "cx", 3),
			grouped("Cmds", "d", 4),
			grouped("Cmds", "ex", 5),
		])
		.matcher(|query, rows| {
			rows
				.iter()
				.enumerate()
				.filter(|(_, r)| r.label.contains(query))
				.map(|(i, _)| (i, Match { score: 0.0, hits: Vec::new() }))
				.collect()
		})
		.mount(&mut doc, body);
		list.select(&mut doc, Some(2), ListboxReveal::None);
		assert_eq!(shown(&doc, list), ["# Files", "a", "b", "cx*", "# Cmds", "d", "ex"]);
		let [files, a, b, cx, cmds, d, ex] =
			["Files", "a", "b", "cx", "Cmds", "d", "ex"].map(|t| node(&doc, list, t));
		let header = doc.append_text(list.root, "Header");
		list.filter(&mut doc, "");
		assert_eq!(doc.children(list.root), [header, files, a, b, cx, cmds, d, ex]);

		// Groups swap, rows reorder, one goes and two arrive.
		list.set_rows(
			&mut doc,
			vec![
				grouped("Cmds", "ex", 5),
				grouped("Cmds", "d", 4),
				grouped("Cmds", "gx", 6),
				grouped("Files", "a", 1),
				grouped("Files", "cx", 3),
				grouped("Files", "fx", 7),
			],
			"",
		);
		assert_eq!(shown(&doc, list), ["# Cmds", "ex", "d", "gx", "# Files", "a", "cx*", "fx"]);
		assert_eq!(list.selected(&doc), Some(4));
		assert_eq!(
			["Files", "a", "cx", "Cmds", "d", "ex"].map(|t| node(&doc, list, t)),
			[files, a, cx, cmds, d, ex],
			"listed entries keep their elements"
		);
		assert!(!doc.contains(b), "a dropped row's element goes");
		let gx = node(&doc, list, "gx");

		// Filtering restores display order even if a host moved a row,
		// thins both groups, then empties one.
		doc.append(list.root, ex);
		list.filter(&mut doc, "x");
		assert_eq!(shown(&doc, list), ["# Cmds", "ex", "gx", "# Files", "cx*", "fx"]);
		assert_eq!(list.selected_source(&doc), Some(4));
		list.filter(&mut doc, "c");
		assert_eq!(shown(&doc, list), ["# Files", "cx*"]);
		assert!(!doc.contains(cmds), "an emptied group's heading goes");

		// Clearing the filter restores every row around those that stayed.
		list.filter(&mut doc, "");
		assert_eq!(shown(&doc, list), ["# Cmds", "ex", "d", "gx", "# Files", "a", "cx*", "fx"]);
		assert_eq!([node(&doc, list, "Files"), node(&doc, list, "cx")], [files, cx]);
		assert_ne!(node(&doc, list, "gx"), gx, "a filtered-out row rebuilds");

		// No match replaces the managed rows with the empty state;
		// the unmanaged header stays through both transitions.
		list.filter(&mut doc, "q");
		assert_eq!(doc.children(list.root).first().copied(), Some(header));
		assert_eq!(shown(&doc, list), Vec::<String>::new());
		assert_eq!(list.selected(&doc), None);
		assert!(
			doc.children(list.root)
				.iter()
				.any(|&n| doc.has_class(n, "ck-empty"))
		);
		list.filter(&mut doc, "x");
		assert_eq!(doc.children(list.root).first().copied(), Some(header));
		assert_eq!(shown(&doc, list), ["# Cmds", "ex*", "gx", "# Files", "cx", "fx"]);
		assert!(
			!doc
				.children(list.root)
				.iter()
				.any(|&n| doc.has_class(n, "ck-empty"))
		);
	}
}
