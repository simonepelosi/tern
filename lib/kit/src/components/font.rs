//! Font family pickers.
//!
//! [`FontPicker::attach`] makes a text field one: its dropdown lists the
//! families there are ([`FontSystem::families`]), each name drawn in its own
//! face (a symbol font's in the interface's), over a specimen of the
//! highlighted family; [`FontField`] is a picker
//! in the kit's field look, with a chevron. Typing filters the families
//! ([`rank`]); in a field holding a family list (`JetBrains Mono, Symbols
//! Nerd Font`) the filter and a pick work on the family at the caret. A click
//! on the field (or its chevron) or ↓↑ open the list on every family, the
//! field's own highlighted; ↓↑ move through it, ⏎ or a click takes the
//! highlighted family, Esc closes it. A pick edits the field as typing does
//! (one undo step, an `Input` event), so whatever saves the field as it
//! changes saves it. The field draws its text in the families it names.
//!
//! The picker is one Document-level component: [`FontPicker::attach`] stores
//! its [`PickerState`] on the input and binds the same behavior the retained
//! [`FontField`] mounts, and reports a [`FontAction`] the app receives at its
//! boundary ([`Document::on_action`]) rather than a per-instance callback.
//!
//! [`families`] and [`quoted_families`] read a family list as typed, for the
//! pickers and for what applies the setting alike.
//!
//! [`FontSystem::families`]: stencil_ui::text::FontSystem::families

use std::{ops::Range, rc::Rc};

use stencil_i18n::tr;
use stencil_textbuf::fuzzy::{self, Match};
use stencil_ui::{
	Document, Event, EventKind, Handle, Key, NodeId, RetainedComponent, Sheet, Tag,
	css::Property as P,
	sheet,
	text::{FamilyInfo, FontSystem, family_key},
};

use super::{
	Activation, ActivationVia, FieldHandle, Listbox, ListboxAction, ListboxHandle, ListboxQuery,
	ListboxReveal, ListboxRow, Popover, PopoverDismiss, TextField, TextFieldState, select::hang,
};

/// The [`FontField`] component sheet (`:host`/`::part`).
pub const FONT_SHEET: Sheet = sheet!("kit-font.css", "../../styles/font.css");

/// CSS generic family keywords: typed bare, one stays a keyword.
const GENERICS: [&str; 13] = [
	"serif",
	"sans-serif",
	"monospace",
	"cursive",
	"fantasy",
	"system-ui",
	"ui-serif",
	"ui-sans-serif",
	"ui-monospace",
	"ui-rounded",
	"math",
	"emoji",
	"fangsong",
];

/// The families of `list` (a CSS family list, or names separated by
/// commas with or without quotes), each trimmed and unquoted, empty ones
/// dropped; a bare generic keyword comes as its keyword.
pub fn families(list: &str) -> impl Iterator<Item = (&str, Option<&'static str>)> {
	list.split(',').filter_map(|entry| {
		let entry = entry.trim();
		let name = entry.trim_matches(['"', '\'']).trim();
		let bare = name.len() == entry.len();
		let generic = GENERICS
			.into_iter()
			.find(|g| bare && g.eq_ignore_ascii_case(name));
		(!name.is_empty()).then_some((name, generic))
	})
}

/// The families `list` names as a CSS family list, quoted (generics bare);
/// empty when it names none.
pub fn quoted_families(list: &str) -> String {
	let mut css = String::new();
	for (name, generic) in families(list) {
		if !css.is_empty() {
			css.push_str(", ");
		}
		match generic {
			Some(generic) => css.push_str(generic),
			None => quote(&mut css, name),
		}
	}
	css
}

/// Appends family `name` to `css` as a CSS string (what would end it or
/// escape out of it left out).
fn quote(css: &mut String, name: &str) {
	css.push('"');
	css.extend(
		name
			.chars()
			.filter(|&c| !matches!(c, '"' | '\\') && !c.is_control()),
	);
	css.push('"');
}

/// Family `name` alone as a CSS family list.
fn quoted(name: &str) -> String {
	let mut css = String::new();
	quote(&mut css, name);
	css
}

/// Draws `node`'s text in family `name` (a picker's row, a specimen).
pub fn set_family(ui: &mut Document, node: NodeId, name: &str) {
	ui.style(node).text(P::FontFamily, &quoted(name));
}

/// Which families a font picker leads with, and its specimen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FontKind {
	/// Every family alphabetically; a sentence as the specimen: interface
	/// and prose text.
	#[default]
	Text,
	/// The fixed-pitch families first, then the others under a heading of
	/// their own; code as the specimen (look-alike characters, operators a
	/// font may join into ligatures): terminal grids and code.
	Mono,
}

/// A font picker's behavior on a text field ([`FontPicker::attach`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FontPicker {
	/// Which families lead, and the specimen.
	pub kind: FontKind,
	/// The field holds a family list (`JetBrains Mono, Symbols Nerd Font`):
	/// filtering and picking work on the family at the caret.
	pub list: bool,
}

/// What a retained [`FontField`] reports ([`Document::emit`]): the field's
/// text after an edit or a picked family. An app receives it through
/// [`Document::on_action`] at the boundary (or a bare document host drops it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontAction {
	/// The field's text changed (typed, cleared or picked).
	Change(String),
}

/// The specimen of a [`FontKind::Mono`] picker: characters fonts tell apart
/// or not, and operators a coding font may join into ligatures.
const CODE_SPECIMEN: &str = "0O 1lI {} -> <= != =>";

/// The most families [`FontPicker::suggest`] lists: a list showing each in
/// its own face loads every one.
pub const SUGGESTIONS: usize = 40;

/// A picker's state, on its input.
struct PickerState {
	/// What it is.
	picker: FontPicker,
	/// What the list hangs under and the open look (`.open`) goes on: the
	/// field's `.fld`, else the input.
	anchor: NodeId,
	/// The open list.
	open:   Option<Open>,
	/// The next `Input` event reports a pick: it leaves the list closed
	/// rather than filtering it.
	picked: bool,
}

/// An open list: its popover, listbox and specimen, and the families its
/// rows show, in order.
struct Open {
	/// The `.pop.font-pop`.
	pop:             NodeId,
	/// The list of families.
	list:            ListboxHandle,
	/// The specimen under it.
	specimen:        NodeId,
	/// Every family, in the rows' order.
	families:        Rc<[FamilyInfo]>,
	/// The installed fonts `families` lists
	/// ([`FontSystem::installed_generation`]).
	generation:      u64,
	/// Active locale revision when `families` was listed.
	locale_revision: u64,
	/// Which families the rows show.
	which:           Show,
}

impl Clone for Open {
	fn clone(&self) -> Self {
		Self {
			pop:             self.pop,
			list:            self.list,
			specimen:        self.specimen,
			families:        Rc::clone(&self.families),
			generation:      self.generation,
			locale_revision: self.locale_revision,
			which:           self.which,
		}
	}
}

/// Which families [`show`] lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Show {
	/// Every one: a click or an arrow opened the list.
	All,
	/// Those matching the family at the caret: typing.
	Matching,
}

/// The combo root a mounted family list reports to (set on the list root,
/// which the top layer detaches from the input).
#[derive(Clone, Copy)]
struct FontPickerRoot(NodeId);

/// The private binding sites of a picker's input and toggle.
struct FontInput;
struct FontTyped;
struct FontKeys;
struct FontBlur;
struct FontTogglePress;
struct FontToggle;
/// The popover's press-keep (its dismissal is the popover's).
struct FontPopKeep;

impl FontPicker {
	/// Makes text field `input` this picker; `toggle` (a chevron over or
	/// beside it) opens and closes the list. The list hangs under the
	/// input's `.fld` wrapper (or the input); presses on the input's parent
	/// (field, chevron) leave it open.
	pub fn attach(self, doc: &mut Document, input: NodeId, toggle: Option<NodeId>) {
		let anchor = doc
			.parent(input)
			.filter(|&p| doc.has_class(p, "fld"))
			.unwrap_or(input);
		doc.set_attr(input, "role", "combobox");
		doc.set_attr(input, "aria-autocomplete", "list");
		doc.set_attr(input, "aria-expanded", "false");
		doc.set_state(input, PickerState { picker: self, anchor, open: None, picked: false });
		preview(doc, input);
		doc.bind_event::<FontInput, _>(input, EventKind::Click, move |doc, _| {
			show(doc, input, Show::All);
		});
		doc.bind_event::<FontTyped, _>(input, EventKind::Input, move |doc, _| typed(doc, input));
		doc.bind_event::<FontKeys, _>(input, EventKind::KeyDown, move |doc, ev| {
			key(doc, input, ev);
		});
		doc.bind_event::<FontBlur, _>(input, EventKind::Blur, move |doc, _| close(doc, input));
		let Some(toggle) = toggle else {
			return;
		};
		doc.set_attr(toggle, "tabindex", "-1");
		doc.set_attr(toggle, "aria-label", tr!("font.show_fonts"));
		doc.bind_event::<FontTogglePress, _>(toggle, EventKind::PointerDown, |_, ev| ev.prevent());
		doc.bind_event::<FontToggle, _>(toggle, EventKind::Click, move |doc, ev| {
			ev.stop();
			if is_open(doc, input) {
				close(doc, input);
			} else {
				doc.focus(input);
				show(doc, input, Show::All);
			}
		});
	}

	/// The families `fonts` has for the family at byte `caret` of `text`
	/// (all of them, in order, when it names none or one of them), at most
	/// [`SUGGESTIONS`], each with the text a pick of it leaves: a stacked
	/// editor's suggestions, where no dropdown fits.
	pub fn suggest(self, fonts: &FontSystem, text: &str, caret: usize) -> Vec<(FamilyInfo, String)> {
		let families = ordered(fonts.families(), self.kind);
		let (range, name) = entry(text, caret, self.list);
		let rows = rows(&families, self.kind, name);
		rank(name, &rows)
			.into_iter()
			.take(SUGGESTIONS)
			.map(|(i, _)| {
				let family = families[i].clone();
				let mut picked = text.to_owned();
				picked.replace_range(range.clone(), &self.insertion(text, &range, &family.name));
				(family, picked)
			})
			.collect()
	}

	/// What a pick of family `name` writes over `range` of `text`: the name,
	/// after a space when it follows a list's bare comma.
	fn insertion(self, text: &str, range: &Range<usize>, name: &str) -> String {
		if self.list && text[..range.start].ends_with(',') {
			format!(" {name}")
		} else {
			name.to_owned()
		}
	}

	/// The specimen text.
	fn specimen(self) -> String {
		match self.kind {
			FontKind::Mono => CODE_SPECIMEN.to_owned(),
			FontKind::Text => tr!("font.specimen_text").into_owned(),
		}
	}
}

/// The entry of `text` around byte `caret` (a list's, when `list`; else
/// the whole text): its byte range without surrounding spaces and quotes,
/// and the name it holds.
fn entry(text: &str, caret: usize, list: bool) -> (Range<usize>, &str) {
	let caret = caret.min(text.len());
	let (start, end) = if list {
		(
			text[..caret].rfind(',').map_or(0, |i| i + 1),
			text[caret..].find(',').map_or(text.len(), |i| caret + i),
		)
	} else {
		(0, text.len())
	};
	let raw = &text[start..end];
	let lead = raw.len()
		- raw
			.trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'')
			.len();
	let name = raw[lead..].trim_end_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
	let start = start + lead;
	(start..start + name.len(), name)
}

/// `families` in the order a picker lists them: a mono picker's
/// fixed-pitch ones first, and within each group families with a localized
/// display name for the active locale before the rest.
fn ordered(mut families: Vec<FamilyInfo>, kind: FontKind) -> Vec<FamilyInfo> {
	match kind {
		FontKind::Text => families.sort_by_key(|family| family.display_name.is_none()),
		FontKind::Mono => {
			families.sort_by_key(|family| (!family.mono, family.display_name.is_none()));
		},
	}
	families
}

/// The one of `families` that `name` names: by its canonical name, which is
/// what settings store, else by its localized one.
fn named(families: &[FamilyInfo], name: &str) -> Option<usize> {
	let key = family_key(name);
	if key.is_empty() {
		return None;
	}
	families
		.iter()
		.position(|family| family_key(&family.name) == key)
		.or_else(|| {
			families.iter().position(|family| {
				family
					.display_name
					.as_deref()
					.is_some_and(|display| family_key(display) == key)
			})
		})
}

/// `families` (in [`ordered`] order) as rows: a mono picker's grouped,
/// localized names shown with their canonical English name as detail, the
/// app's own marked built in, the one [`named`] `current` checked.
fn rows(families: &[FamilyInfo], kind: FontKind, current: &str) -> Vec<ListboxRow> {
	let current = named(families, current);
	let (mono, other, built_in) =
		(tr!("font.monospaced"), tr!("font.other_fonts"), tr!("font.built_in"));
	families
		.iter()
		.enumerate()
		.map(|(i, family)| ListboxRow {
			group: match kind {
				FontKind::Mono if family.mono => mono.to_string(),
				FontKind::Mono => other.to_string(),
				FontKind::Text => String::new(),
			},
			label: family.display_name().to_owned(),
			detail: if family.registered {
				built_in.to_string()
			} else if family.display_name.is_some() {
				family.name.clone()
			} else {
				String::new()
			},
			selected: current == Some(i),
			..ListboxRow::default()
		})
		.collect()
}

/// Secondary canonical name on a localized font row, ignoring built-in labels.
fn detail_alias<'a>(row: &'a ListboxRow, built_in_key: &str) -> Option<&'a str> {
	(!row.detail.is_empty() && family_key(&row.detail) != built_in_key)
		.then_some(row.detail.as_str())
}

/// Matches `text` against `query` / `needle` using the same tiering as
/// [`rank`].
fn match_text(text: &str, query: &str, needle: &[char]) -> Option<(u8, Match)> {
	match contains(text, needle) {
		Some((tier, hits)) => Some((tier, Match { score: 0.0, hits })),
		None => fuzzy::fuzzy(query, text).map(|m| (3, m)),
	}
}

/// The rows matching `query` (a family's display name or canonical alias,
/// typed in part), in display order, with the characters matched: every row for
/// an empty query or one naming a listed family (to choose another); else,
/// group by group, names starting with it, then those with a word starting with
/// it, then those containing it (spaces, `-`, `_` and case ignored), then
/// those holding its letters in order, best first. Matches via the secondary
/// canonical alias keep empty highlight indices so `label` is never mismarked.
fn rank(query: &str, rows: &[ListboxRow]) -> Vec<(usize, Match)> {
	let key = family_key(query);
	let built_in_key = family_key(&tr!("font.built_in"));
	if key.is_empty()
		|| rows.iter().any(|row| {
			family_key(&row.label) == key
				|| detail_alias(row, &built_in_key).is_some_and(|alias| family_key(alias) == key)
		}) {
		return (0..rows.len()).map(|i| (i, Match::default())).collect();
	}
	let folded: String = query
		.chars()
		.flat_map(stencil_i18n::search_lowercase)
		.collect();
	let needle: Vec<char> = family_key(&folded).chars().collect();
	let mut group = 0;
	let mut found = Vec::new();
	for (i, row) in rows.iter().enumerate() {
		if i > 0 && row.group != rows[i - 1].group {
			group += 1;
		}
		let label_match = match_text(&row.label, query, &needle);
		let alias_match = detail_alias(row, &built_in_key)
			.and_then(|alias| match_text(alias, query, &needle))
			.map(|(tier, m)| (tier, Match { score: m.score, hits: Vec::new() }));
		let (tier, m) = match (label_match, alias_match) {
			(Some(l), Some(a)) if a.0 < l.0 || (a.0 == l.0 && a.0 == 3 && a.1.score > l.1.score) => a,
			(Some(l), _) => l,
			(None, Some(a)) => a,
			(None, None) => continue,
		};
		found.push((group, tier, i, m));
	}
	found.sort_by(|a, b| {
		(a.0, a.1)
			.cmp(&(b.0, b.1))
			.then(b.3.score.total_cmp(&a.3.score))
			.then(a.2.cmp(&b.2))
	});
	found.into_iter().map(|(_, _, i, m)| (i, m)).collect()
}

/// Where `needle` (a [`family_key`] folded for search) occurs in `name`,
/// spaces, `-`, `_` and case ignored: its tier (0 at the start, 1 at a
/// word's, 2 elsewhere) and the characters of `name` it covers.
fn contains(name: &str, needle: &[char]) -> Option<(u8, Vec<usize>)> {
	let chars: Vec<char> = name.chars().collect();
	let separator = |c: char| c.is_whitespace() || matches!(c, '-' | '_');
	let (key, at): (Vec<char>, Vec<usize>) = chars
		.iter()
		.enumerate()
		.filter(|&(_, &c)| !separator(c))
		.flat_map(|(i, &c)| stencil_i18n::search_lowercase(c).map(move |l| (l, i)))
		.unzip();
	let start = key.windows(needle.len()).position(|w| w == needle)?;
	let first = at[start];
	let tier = if first == at[0] {
		0
	} else {
		let (prev, this) = (chars[first - 1], chars[first]);
		if separator(prev) || (prev.is_lowercase() && this.is_uppercase()) {
			1
		} else {
			2
		}
	};
	let mut hits = at[start..start + needle.len()].to_vec();
	hits.dedup();
	Some((tier, hits))
}

/// Whether `input`'s picker list is open.
fn is_open(doc: &Document, input: NodeId) -> bool {
	doc.state::<PickerState>(input)
		.is_some_and(|s| s.open.is_some())
}

/// Draws `input`'s text in the families it names (the interface's after
/// them, for any it lacks).
fn preview(doc: &mut Document, input: NodeId) {
	let Some(list) = doc.state::<PickerState>(input).map(|s| s.picker.list) else {
		return;
	};
	let value = doc.input_value(input);
	let mut css = if list {
		quoted_families(value)
	} else if value.trim().is_empty() {
		String::new()
	} else {
		quoted(value.trim())
	};
	if css.is_empty() {
		doc.style(input).clear(P::FontFamily);
	} else {
		css.push_str(", var(--sans)");
		doc.style(input).text(P::FontFamily, &css);
	}
}

/// The field changed: a pick (the list stays closed) or typing (the list
/// filters for the family at the caret). Reports the text either way.
fn typed(doc: &mut Document, input: NodeId) {
	preview(doc, input);
	let picked = doc
		.state_mut::<PickerState>(input)
		.is_some_and(|s| std::mem::take(&mut s.picked));
	if !picked {
		show(doc, input, Show::Matching);
	}
	let text = doc.input_value(input).to_owned();
	doc.emit(input, FontAction::Change(text));
}

/// Opens or refreshes `input`'s list on `which` families, closing it when
/// none match. The family the field names at the caret is highlighted;
/// failing that, typing highlights the best match and opening nothing.
fn show(doc: &mut Document, input: NodeId, which: Show) {
	let Some(s) = doc.state::<PickerState>(input) else {
		return;
	};
	let (picker, anchor) = (s.picker, s.anchor);
	let open = s.open.clone().filter(|o| doc.contains(o.pop));
	let open = match open {
		Some(open) => open,
		None => mount_list(doc, input, picker, anchor),
	};
	if let Some(open) = doc
		.state_mut::<PickerState>(input)
		.and_then(|s| s.open.as_mut())
	{
		open.which = which;
	}
	let text = doc.input_value(input).to_owned();
	let caret = doc.node(input).input().caret();
	let (_, name) = entry(&text, caret, picker.list);
	let rows = rows(&open.families, picker.kind, name);
	let query = match which {
		Show::All => "",
		Show::Matching => name,
	};
	open.list.clear_selection(doc);
	open.list.set_rows(doc, rows, query);
	if open.list.len(doc) == 0 {
		close(doc, input);
		return;
	}
	match (named(&open.families, name), which) {
		(Some(i), _) => {
			open.list.select_source(doc, i, ListboxReveal::Nearest);
		},
		(None, Show::All) => open.list.clear_selection(doc),
		(None, Show::Matching) => {},
	}
	specimen(doc, input);
	hang(doc, open.pop, anchor);
}

/// Builds `input`'s list (empty) under `anchor` and marks it open.
fn mount_list(doc: &mut Document, input: NodeId, picker: FontPicker, anchor: NodeId) -> Open {
	let generation = doc.fonts.installed_generation();
	let locale_revision = stencil_i18n::revision();
	let families: Rc<[FamilyInfo]> = ordered(doc.fonts.families(), picker.kind).into();
	let body = doc.body();
	let pop = doc.create(Tag::Div);
	doc.add_class(pop, "pop");
	doc.add_class(pop, "font-pop");
	doc.set_attr(pop, "part", "list");
	doc.append(body, pop);
	let list = Listbox::new(Vec::new())
		.class("font-list")
		.input(input)
		.row_class("mi")
		.keep_focus(true)
		.virtual_rows(true)
		.matcher(rank)
		.row_slot(move |doc, node, i| {
			let name = doc
				.state::<PickerState>(input)
				.and_then(|s| s.open.as_ref()?.families.get(i))
				.filter(|family| !family.symbol)
				.map(|family| family.name.clone());
			if let Some(name) = name {
				face(doc, node, &name);
			}
		})
		.mount(doc, pop);
	doc.set_state(list.root, FontPickerRoot(input));
	doc.receive_action::<ListboxAction>(list.root, font_list_action);
	let specimen = doc.create(Tag::Div);
	doc.add_class(specimen, "font-spec");
	doc.toggle_class(specimen, "code", picker.kind == FontKind::Mono);
	doc.set_attr(specimen, "aria-hidden", "true");
	doc.set_attr(specimen, "part", "specimen");
	doc.append_text(specimen, &picker.specimen());
	doc.append(pop, specimen);
	// Presses inside (the specimen, the scrollbar) keep the field's focus.
	doc.bind_event::<FontPopKeep, _>(pop, EventKind::PointerDown, |_, ev| ev.prevent());
	// The list is a document-owned popover: its Escape and outside dismissal,
	// focus return and teardown come from the one core every popover uses.
	let invoker = doc.parent(input).unwrap_or(input);
	Popover::new()
		.dismiss(PopoverDismiss::Light { invoker: Some(invoker) })
		.attach_with(doc, pop, move |doc| dismiss(doc, input, pop));
	doc.add_class(anchor, "open");
	// Checked on every frame while the list stays up; released with `pop`.
	doc.after_work_for(pop, move |doc| {
		relist(doc, input, pop);
		false
	});
	let open = Open { pop, list, specimen, families, generation, locale_revision, which: Show::All };
	if let Some(s) = doc.state_mut::<PickerState>(input) {
		s.open = Some(open.clone());
	}
	open
}

/// Lists the families anew in `input`'s open list `pop` once the installed
/// fonts change: opening the list can be what starts the check that finds a
/// newly installed family, whose listing lands frames later.
fn relist(doc: &mut Document, input: NodeId, pop: NodeId) {
	let generation = doc.fonts.installed_generation();
	let locale_revision = stencil_i18n::revision();
	let Some((kind, which)) = doc.state::<PickerState>(input).and_then(|s| {
		let open = s.open.as_ref().filter(|open| {
			open.pop == pop
				&& (open.generation != generation || open.locale_revision != locale_revision)
		})?;
		Some((s.picker.kind, open.which))
	}) else {
		return;
	};
	let families = ordered(doc.fonts.families(), kind).into();
	if let Some(open) = doc
		.state_mut::<PickerState>(input)
		.and_then(|s| s.open.as_mut())
	{
		open.families = families;
		open.generation = generation;
		open.locale_revision = locale_revision;
	}
	show(doc, input, which);
}

/// Draws a row's name (`row`'s `.ck-label`) in family `name` (not for a
/// symbol font, whose name would read as pictures).
fn face(ui: &mut Document, row: NodeId, name: &str) {
	let label = ui
		.children(row)
		.iter()
		.copied()
		.find(|&n| ui.has_class(n, "ck-label"));
	if let Some(label) = label {
		set_family(ui, label, name);
	}
}

/// Draws `input`'s specimen in the highlighted family, else in the families
/// the field (or its placeholder) names.
fn specimen(ui: &mut Document, input: NodeId) {
	let Some(open) = ui.state::<PickerState>(input).and_then(|s| s.open.clone()) else {
		return;
	};
	let highlighted = open
		.list
		.selected_source(ui)
		.and_then(|i| open.families.get(i));
	let css = if let Some(family) = highlighted {
		quoted(&family.name)
	} else {
		let named = quoted_families(ui.input_value(input));
		if named.is_empty() {
			let placeholder = ui.attr(input, "placeholder").and_then(|p| p.text());
			quoted_families(placeholder.as_deref().unwrap_or_default())
		} else {
			named
		}
	};
	ui.style(open.specimen).text(P::FontFamily, &css);
}

/// The [`ListboxAction`] a mounted family list reports: refresh the specimen
/// on a highlight, take the family on an activate, on the picker recorded on
/// the list root ([`FontPickerRoot`]).
fn font_list_action(doc: &mut Document, node: NodeId, action: &ListboxAction) -> bool {
	let Some(input) = doc.state::<FontPickerRoot>(node).map(|r| r.0) else {
		return false;
	};
	match *action {
		ListboxAction::Select(_) => specimen(doc, input),
		ListboxAction::Activate(i, _) => pick(doc, input, i),
	}
	true
}

/// Takes family `i` of `input`'s list: writes it over the family at the
/// caret as typing would, and closes the list.
fn pick(doc: &mut Document, input: NodeId, i: usize) {
	let Some((picker, name)) = doc.state::<PickerState>(input).and_then(|s| {
		let family = s.open.as_ref()?.families.get(i)?;
		Some((s.picker, family.name.clone()))
	}) else {
		return;
	};
	let text = doc.input_value(input).to_owned();
	let caret = doc.node(input).input().caret();
	let (range, _) = entry(&text, caret, picker.list);
	let insertion = picker.insertion(&text, &range, &name);
	close(doc, input);
	let start = text[..range.start].chars().count();
	let end = start + text[range.clone()].chars().count();
	if text[range] == insertion {
		doc.select_input_range(input, end, end);
		return;
	}
	if let Some(s) = doc.state_mut::<PickerState>(input) {
		s.picked = true;
	}
	doc.select_input_range(input, start, end);
	doc.insert_input_text(input, &insertion);
}

/// Keys on the field: ↓↑ open the list and move through it, Alt+↑ and Esc
/// close it, ⏎ takes the highlighted family.
fn key(doc: &mut Document, input: NodeId, ev: &mut Event) {
	if ev.mods.primary || ev.mods.secondary {
		return;
	}
	let Some(list) = doc
		.state::<PickerState>(input)
		.map(|s| s.open.as_ref().map(|o| o.list))
	else {
		return;
	};
	let handled = match (ev.key, list) {
		(Some(Key::Down | Key::Up), None) if !ev.mods.alt || ev.key == Some(Key::Down) => {
			show(doc, input, Show::All);
			true
		},
		(Some(Key::Up), Some(_)) if ev.mods.alt => {
			close(doc, input);
			true
		},
		(Some(Key::Escape), Some(_)) => {
			close(doc, input);
			true
		},
		(Some(Key::Enter), Some(list)) => {
			if list.selected(doc).is_some() {
				list.activate(doc, &Activation { mods: ev.mods, via: ActivationVia::Key });
			} else {
				close(doc, input);
			}
			true
		},
		(Some(_), Some(list)) if !ev.mods.alt => {
			let query = if doc.input_value(input).is_empty() {
				ListboxQuery::Empty
			} else {
				ListboxQuery::NonEmpty
			};
			list.key(doc, ev, query)
		},
		_ => false,
	};
	if handled {
		ev.prevent();
		ev.stop();
	}
}

/// Closes `input`'s list `pop`, or removes it when the input went with its
/// page (a rebuild) and no blur closed it.
fn dismiss(doc: &mut Document, input: NodeId, pop: NodeId) {
	if doc
		.state::<PickerState>(input)
		.and_then(|s| s.open.as_ref())
		.is_some_and(|o| o.pop == pop)
	{
		close(doc, input);
	} else if doc.contains(pop) {
		doc.hide_top_layer(pop);
		doc.remove(pop);
	}
}

/// Closes `input`'s list.
fn close(doc: &mut Document, input: NodeId) {
	let Some(s) = doc.state_mut::<PickerState>(input) else {
		return;
	};
	let Some(open) = s.open.take() else {
		return;
	};
	let (anchor, pop) = (s.anchor, open.pop);
	doc.retire_top_layer(pop);
	crate::motion::leave(doc, pop, move |doc| {
		if doc.contains(pop) {
			doc.remove(pop);
		}
	});
	doc.set_attr(input, "aria-expanded", "false");
	doc.remove_attr(input, "aria-controls");
	doc.remove_attr(input, "aria-activedescendant");
	doc.remove_class(anchor, "open");
}

/// A font picker in the kit's field look (`.fld.combo.font`): the field, a
/// chevron showing every family, and the picker's list ([`FontPicker`]).
///
/// A retained component: mount it with `ui!(retain …)` or
/// [`Document::mount_component`], and receive its [`FontAction`] at the
/// boundary ([`Document::on_action`]).
#[derive(Default)]
pub struct FontField {
	/// The field's look.
	field:  TextField<()>,
	/// The picker.
	picker: FontPicker,
}

impl FontField {
	/// Sets the initial text.
	#[must_use]
	pub fn value(mut self, value: impl Into<String>) -> Self {
		self.field = self.field.value(value);
		self
	}

	/// Sets the placeholder.
	#[must_use]
	pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
		self.field = self.field.placeholder(placeholder);
		self
	}

	/// Names the field when no form label does.
	#[must_use]
	pub fn label(mut self, label: impl Into<String>) -> Self {
		self.field = self.field.label(label);
		self
	}

	/// Compact (26px) variant.
	#[must_use]
	pub fn sm(mut self, sm: bool) -> Self {
		self.field = self.field.sm(sm);
		self
	}

	/// Mono text.
	#[must_use]
	pub fn mono(mut self, mono: bool) -> Self {
		self.field = self.field.mono(mono);
		self
	}

	/// Sets which families lead, and the specimen.
	#[must_use]
	pub const fn kind(mut self, kind: FontKind) -> Self {
		self.picker.kind = kind;
		self
	}

	/// Holds a family list: filtering and picking work on the family at the
	/// caret.
	#[must_use]
	pub const fn list(mut self, list: bool) -> Self {
		self.picker.list = list;
		self
	}
}

/// A mounted [`FontField`]: its field, whose input carries the picker state.
#[derive(Clone, Copy)]
pub struct FontFieldHandle {
	field: FieldHandle,
}

impl Handle for FontFieldHandle {
	fn root(&self) -> NodeId {
		self.field.root
	}
}

impl FontFieldHandle {
	/// The field mounted at `root`, if it is still live.
	pub fn from_root(doc: &Document, root: NodeId) -> Option<Self> {
		doc.component_state::<FontField>(root)
			.map(|s| Self { field: s.field() })
	}

	/// The field (input, invalid state, focus).
	pub const fn field(self) -> FieldHandle {
		self.field
	}

	/// The text.
	pub fn value(self, doc: &Document) -> String {
		self.field.value(doc)
	}

	/// Replaces the text (no callback runs) and the face it is drawn in.
	pub fn set_value(self, doc: &mut Document, value: &str) {
		self.field.set_value(doc, value);
		preview(doc, self.field.input);
	}

	/// Whether the list is open.
	pub fn is_open(self, doc: &Document) -> bool {
		is_open(doc, self.field.input)
	}
}

impl RetainedComponent for FontField {
	type Action = FontAction;
	type Props<'a> = Self;
	type State = TextFieldState;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("font", &FONT_SHEET));
	const SKINS: &'static [Sheet] = &[super::FIELD_SHEET];

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, TextFieldState) {
		let (root, state) = TextField::<()>::mount(doc, parent, props.field);
		let field = state.field();
		doc.add_class(root, "combo");
		doc.add_class(root, "font");
		let drop = doc.create(Tag::Button);
		doc.add_class(drop, "fld-drop");
		doc.set_attr(drop, "part", "toggle");
		super::decorative_glyph(doc, |g| g.chev, drop);
		doc.append(root, drop);
		props.picker.attach(doc, field.input, Some(drop));
		(root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut TextFieldState, props: Self) {
		TextField::<()>::patch(doc, root, state, props.field);
		let input = state.field().input;
		if let Some(s) = doc.state_mut::<PickerState>(input)
			&& s.picker != props.picker
		{
			s.picker = props.picker;
			close(doc, input);
		}
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut TextFieldState) {
		<TextField<()> as RetainedComponent>::render(doc, root, state);
		preview(doc, state.field().input);
	}
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc};

	use stencil_ui::{Document, InputEvent, Key, Modifiers, NodeId, text::FamilyInfo};

	use super::{
		FontAction, FontField, FontFieldHandle, FontKind, entry, named, ordered, rank, rows,
	};

	/// A font field holding `value`, focused with the caret at its end.
	fn field(value: &str, list: bool) -> (Document, FontFieldHandle, Rc<RefCell<Vec<String>>>) {
		let mut doc = Document::new();
		let got = Rc::new(RefCell::new(Vec::new()));
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let root = doc.mount_component::<FontField>(
			body,
			FontField::default()
				.value(value)
				.kind(FontKind::Text)
				.list(list),
		);
		let log = Rc::clone(&got);
		doc.on_action::<FontAction>(root, move |_, action| {
			let FontAction::Change(v) = action;
			log.borrow_mut().push(v.clone());
			true
		});
		let handle = FontFieldHandle::from_root(&doc, root).expect("a just-mounted font field");
		doc.update(0.0);
		doc.focus(handle.field().input);
		(doc, handle, got)
	}

	fn press(doc: &mut Document, key: Key) {
		doc.handle_input(InputEvent::KeyDown {
			key,
			mods: Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
		doc.update(0.0);
	}

	fn type_text(doc: &mut Document, text: &str) {
		doc.handle_input(InputEvent::Text(text.to_owned()));
		doc.update(0.0);
	}

	/// The elements under `node` with class `class`, in document order.
	fn with_class(doc: &Document, node: NodeId, class: &str) -> Vec<NodeId> {
		let mut found = Vec::new();
		for &child in doc.children(node) {
			if doc.has_class(child, class) {
				found.push(child);
			}
			found.extend(with_class(doc, child, class));
		}
		found
	}

	/// The highlighted family's name.
	fn highlighted(doc: &Document) -> Option<String> {
		let body = doc.body();
		with_class(doc, body, "font-pop")
			.into_iter()
			.flat_map(|pop| with_class(doc, pop, "sel"))
			.flat_map(|row| with_class(doc, row, "ck-label"))
			.map(|label| doc.text_content(label))
			.next()
	}

	fn family(name: &str, mono: bool) -> FamilyInfo {
		FamilyInfo {
			name: name.to_owned(),
			display_name: None,
			mono,
			symbol: false,
			registered: false,
		}
	}

	fn localized_family(name: &str, display: &str, mono: bool) -> FamilyInfo {
		FamilyInfo {
			name: name.to_owned(),
			display_name: Some(display.to_owned()),
			mono,
			symbol: false,
			registered: false,
		}
	}

	#[test]
	fn names_starting_with_the_query_come_first_then_words_then_inside_then_letters() {
		let families = ordered(
			vec![
				family("Andale Mono", true),
				family("JetBrainsMono Nerd Font", true),
				family("Menlo", true),
				family("Monaco", true),
				family("Monotype Corsiva", false),
				family("Simonetta", false),
			],
			FontKind::Text,
		);
		let names = |kind, query| {
			let families = ordered(families.clone(), kind);
			let rows = rows(&families, kind, "");
			rank(query, &rows)
				.into_iter()
				.map(|(i, _)| families[i].name.clone())
				.collect::<Vec<_>>()
		};
		assert_eq!(names(FontKind::Text, "mon"), [
			"Monaco",
			"Monotype Corsiva",
			"Andale Mono",
			"JetBrainsMono Nerd Font",
			"Simonetta"
		]);
		assert_eq!(
			names(FontKind::Mono, "mon"),
			["Monaco", "Andale Mono", "JetBrainsMono Nerd Font", "Monotype Corsiva", "Simonetta"],
			"a mono picker lists every fixed-pitch match before the others"
		);
		assert_eq!(names(FontKind::Text, "jetbrains mono"), ["JetBrainsMono Nerd Font"]);
		assert_eq!(names(FontKind::Text, "jbm"), ["JetBrainsMono Nerd Font"], "letters in order");
		assert_eq!(names(FontKind::Text, "menlo").len(), 6, "a listed name lists every family");
		assert!(names(FontKind::Text, "zz").is_empty());
	}

	#[test]
	fn a_list_edits_the_family_at_the_caret() {
		let text = "JetBrains Mono, 'Fira Code',Sym";
		assert_eq!(entry(text, 3, true), (0..14, "JetBrains Mono"));
		assert_eq!(entry(text, 20, true), (17..26, "Fira Code"), "quotes stay out");
		assert_eq!(entry(text, text.len(), true), (28..31, "Sym"));
		assert_eq!(entry("Menlo, ", 7, true), (7..7, ""));
		assert_eq!(
			entry("Menlo, Monaco", 3, false),
			(0..13, "Menlo, Monaco"),
			"no list: the whole text"
		);
	}

	#[test]
	fn typing_filters_and_enter_completes_the_family_being_typed() {
		let (mut doc, field, got) = field("Menlo, ", true);
		type_text(&mut doc, "Ioskel");
		assert!(field.is_open(&doc));
		assert_eq!(highlighted(&doc).as_deref(), Some("Ioskeley Mono Term"), "the best match");
		press(&mut doc, Key::Enter);
		assert!(!field.is_open(&doc));
		assert_eq!(field.value(&doc), "Menlo, Ioskeley Mono Term");
		assert_eq!(got.borrow().last().map(String::as_str), Some("Menlo, Ioskeley Mono Term"));
		type_text(&mut doc, ", ");
		assert!(field.is_open(&doc), "typing after a pick filters again");
	}

	#[test]
	fn arrows_open_on_the_current_family_and_picking_it_again_changes_nothing() {
		let (mut doc, field, got) = field("Geist", true);
		press(&mut doc, Key::Down);
		assert!(field.is_open(&doc));
		assert_eq!(highlighted(&doc).as_deref(), Some("Geist"));
		let changes = got.borrow().len();
		press(&mut doc, Key::Enter);
		assert!(!field.is_open(&doc));
		assert_eq!(field.value(&doc), "Geist");
		assert_eq!(got.borrow().len(), changes, "the same family is no edit");
		type_text(&mut doc, ",");
		assert!(field.is_open(&doc), "the next keystroke still filters");
		press(&mut doc, Key::Escape);
		assert!(!field.is_open(&doc));
		assert_eq!(field.value(&doc), "Geist,");
	}

	#[test]
	fn a_canonical_name_wins_over_another_familys_localized_one() {
		let families = ordered(
			vec![family("Song", false), localized_family("Old Song", "Song", false)],
			FontKind::Text,
		);
		assert_eq!(families[0].name, "Old Song", "the localized family lists first");
		assert_eq!(named(&families, "song"), Some(1));
		let checked: Vec<bool> = rows(&families, FontKind::Text, "Song")
			.iter()
			.map(|row| row.selected)
			.collect();
		assert_eq!(checked, [false, true]);
	}

	#[test]
	fn localized_families_sort_first_and_search_by_either_name() {
		let list = vec![
			family("Arial", false),
			localized_family("Microsoft YaHei", "微软雅黑", false),
			family("JetBrains Mono", true),
			localized_family("Sarasa Mono SC", "更纱黑体", true),
			FamilyInfo {
				name:         "BuiltIn Mono".to_owned(),
				display_name: None,
				mono:         true,
				symbol:       false,
				registered:   true,
			},
		];

		let text_order = ordered(list.clone(), FontKind::Text);
		assert_eq!(
			text_order
				.iter()
				.map(|f| f.display_name())
				.collect::<Vec<_>>(),
			["微软雅黑", "更纱黑体", "Arial", "JetBrains Mono", "BuiltIn Mono"]
		);

		let mono_order = ordered(list, FontKind::Mono);
		assert_eq!(
			mono_order
				.iter()
				.map(|f| f.display_name())
				.collect::<Vec<_>>(),
			["更纱黑体", "JetBrains Mono", "BuiltIn Mono", "微软雅黑", "Arial"]
		);

		let mono_rows = rows(&mono_order, FontKind::Mono, "微软雅黑");
		assert!(mono_rows[3].selected, "localized name selects canonical family");
		assert_eq!(mono_rows[3].detail, "Microsoft YaHei");

		let zh_hits = rank("微软", &mono_rows);
		assert_eq!(zh_hits.len(), 1);
		assert_eq!(mono_rows[zh_hits[0].0].label, "微软雅黑");
		assert!(!zh_hits[0].1.hits.is_empty(), "label match highlights label chars");

		let en_hits = rank("yahei", &mono_rows);
		assert_eq!(en_hits.len(), 1);
		assert_eq!(mono_rows[en_hits[0].0].label, "微软雅黑");
		assert!(en_hits[0].1.hits.is_empty(), "alias match must not highlight label indices");

		assert_eq!(rank("Microsoft YaHei", &mono_rows).len(), mono_rows.len());
		assert_eq!(rank("微软雅黑", &mono_rows).len(), mono_rows.len());

		// Built-in badge detail must never match as a font name alias.
		assert!(rank("built-in", &mono_rows).iter().all(|(i, _)| {
			mono_rows[*i].label != "BuiltIn Mono"
				|| mono_rows[*i].label.to_lowercase().contains("built")
		}));
		let built_in_label = stencil_i18n::tr!("font.built_in").into_owned();
		let badge_only = vec![FamilyInfo {
			name:         "Geist".to_owned(),
			display_name: None,
			mono:         false,
			symbol:       false,
			registered:   true,
		}];
		let badge_rows = rows(&badge_only, FontKind::Text, "");
		assert!(rank(&built_in_label, &badge_rows).is_empty());
	}

	#[test]
	fn turkish_font_search_ranks_a_name_s_start_first_in_any_case() {
		stencil_i18n::with_locale(stencil_i18n::Locale::parse("tr").unwrap(), || {
			let families = ["Kaışık", "Işık Sans"].map(|name| FamilyInfo {
				name:         name.to_owned(),
				display_name: None,
				mono:         false,
				symbol:       false,
				registered:   false,
			});
			let rows = rows(&families, FontKind::Text, "");
			for query in ["ışık", "IŞIK", "işik"] {
				let hits = rank(query, &rows);
				assert_eq!(rows[hits[0].0].label, "Işık Sans", "{query}");
			}
		});
	}

	#[test]
	fn a_match_from_inside_a_name_s_first_character_ranks_as_its_start() {
		// `İ` lowercases to `i` and a combining dot, which the query starts with.
		let families = ["Mİsk", "İsk Sans"].map(|name| family(name, false));
		let rows = rows(&families, FontKind::Text, "");
		let hits: Vec<_> = rank("\u{307}s", &rows)
			.into_iter()
			.map(|(i, m)| (rows[i].label.as_str(), m.hits))
			.collect();
		assert_eq!(hits, [("İsk Sans", vec![0, 1]), ("Mİsk", vec![1, 2])]);
	}
}
