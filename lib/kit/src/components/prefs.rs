//! The preferences page (`.pf`, `styles/prefs.css`) in one of two [`Form`]s.
//!
//! A full page over an app's panel has the page nav on the left and the
//! document on the right; a sheet docked beside the app's main surface
//! (`.pf.sheet`) has a header with the title, search and close, the pages
//! as an icon tab strip, and the document under it.
//!
//! A sheet can be stacked at runtime ([`set_stacked`], a phone): the pages
//! become a full-screen list (icon, title, headline, chevron) under the
//! search pill, a row pushes its page over it with a back button in the
//! header (`.pf.sheet.stack`, `.listing` while the list shows, `.searching`
//! while results do). [`back`] (and Esc) clears a search, else returns from
//! a page to the list, else closes; [`list`] opens at the list and [`show`]
//! pushes a page directly.
//!
//! A sheet with room is wide ([`set_wide`], a desktop settings window;
//! `.pf.sheet.wide`): its pages are a labeled column beside the document
//! instead of the icon strip, a page's header is its name alone, and text
//! fields sit beside their labels. Stacking wins over it.
//!
//! The nav lists the app's pages in [`Group`]s (a group may be off, with the
//! reason as its rows' title) under a brand line and, optionally, a search
//! field. The document is a headline and a lead, then sections of rows,
//! each a label, a hint and a control: [`switch`], [`stepper`], [`text`],
//! [`segmented`], [`keys`] (a command's shortcuts, to
//! remove, record — a chord, a sequence of them, or a modifier's taps — or
//! reset) or any control the app mounts into [`row`]'s slot (the bare
//! [`text_input`], [`stepper_input`] and [`switch_input`] among them). Every
//! change lands in the app's settings and goes through its persistence hook
//! ([`PrefsModel::save_settings`]): discrete controls save at once, text
//! fields shortly after the last keystroke ([`save_soon`]).
//!
//! Search lists every page's rows whose label, hint (or keys) contain each
//! word of the query, under their page's heading (a click or ⏎ opens that
//! page); a section whose title matches shows whole. Every page is built
//! once when a search starts, and each new query hides and shows what was
//! built; a result section far from view skips its style and layout
//! (`content-visibility: auto`) until scrolled near or focused.
//!
//! The page rebuilds only when its structure changes: the page, a search
//! starting or ending, the app's [`PrefsModel::Key`] or an explicit
//! [`refresh`]. The key is read after the build, so what building itself
//! opened (a repository a page reads) doesn't rebuild the page again.
//! Controls update in place, and a rebuild of the same page keeps the
//! scroll position and puts focus back on the same row and control.
//!
//! Keys (a settings page, natively). The page holds focus: Tab and ⇧Tab
//! cycle through its controls and never leave it. The page tabs are one Tab
//! stop whose arrows open the previous or next page. The document's stops —
//! its rows, list items (`.pf-item`), search result headings and any other
//! block of controls in a section (a gallery, a form) — take a focus ring:
//!
//! | keys | on a stop |
//! |---|---|
//! | ↑ ↓ | previous / next stop (↑ from the first: the search field; ↓ from the search field or the page tabs: the first) |
//! | ← → | previous / next page |
//! | `PgUp` `PgDn`, Home End | previous / next section, first / last stop |
//! | ⏎ Space | a switch flips, a segmented choice takes its next option, a shortcut row records; otherwise focus enters the stop's first control |
//! | letters | search (typed into the search field) |
//! | Esc | clears the search, else closes the page (a stacked page: back to the list) |
//!
//! Inside a stop, a control's own keys apply (←→ choose a segment, step a
//! stepper), ↑↓ still move between stops (a text area keeps them) and Esc
//! goes back to the stop. Custom content that takes arrows itself (a tile
//! gallery) stops the keys it uses and lets ↑↓ through at its edges.
//!
//! ```ignore
//! impl PrefsModel for MyModel {
//! 	type Page = Page;
//! 	type Settings = Settings;
//! 	type Place = ();
//! 	type Key = ();
//! 	const OWN: () = ();
//! 	fn settings(&mut self, (): ()) -> &mut Settings { &mut self.settings }
//! 	fn save_settings(&mut self, _doc: &mut Document, (): ()) { let _ = self.settings.save(); }
//! 	fn place(&mut self, _doc: &mut Document, _: NodeId, _: &dyn Fn(&mut Settings)) {}
//! 	fn key(&self, _doc: &Document, _prefs: Prefs) {}
//! 	fn groups(&self) -> Vec<Group<Page>> { vec![Group::new("App", Page::ALL.to_vec())] }
//! 	fn build(&mut self, doc: &mut Document, prefs: Prefs, page: Page) {
//! 		let sec = section(doc, prefs, "Text");
//! 		switch(doc, prefs, self, sec, "Wrap lines", "Soft-wrap long lines.", |s| s.wrap, |s, v| s.wrap = v);
//! 	}
//! }
//! ```

use std::{any::Any, borrow::Cow, cell::RefCell, fmt, rc::Rc};

use stencil_hash::HashMap;
use stencil_icons::{AnyIcon, Icon, IconHandle, IconSet};
use stencil_ui::{
	Document, Event, EventKind, Flip, FlipTravel, Key, KeyPress, Modifiers, NodeId,
	RetainedComponent, ScrollBehavior, ScrollBlock, Sheet, Shortcut, Tag,
	anim::{AnimId, Keyframe},
	css::{InsetRect, Length, Property, Value},
	gfx::Rect,
	sheet,
	text::FamilyInfo,
	top_layer::{InputTrap, LayerTier},
	ui,
};

use super::{
	FieldAction, FieldHandle, FontPicker, Kbds, Menu, MenuItemSpec, MenuProps, MenuRow, MenuSpec,
	PopupAction, SearchField,
};
use crate::focus::{self, Axis};

/// How long a text field waits after the last keystroke before saving (ms).
const SAVE_DELAY_MS: f64 = 450.0;

/// How long a sequence recorder ([`KeyEdit::then`]) waits after a chord for
/// the next before it adds what it has (ms).
pub const THEN_MS: f64 = 1_000.0;

/// Height a search result section stands in by until first laid out (px;
/// about the median section).
const RESULT_SECTION_PX: f32 = 280.0;

/// Height a font suggestion's name stands in by until first laid out (px;
/// one line at a finger's size).
const FONT_NAME_PX: f32 = 20.0;

/// Shared skin boundary for standalone and embedded preferences.
pub const PREFS_HOST: &str = "prefs";

/// The [`Prefs`] component host stylesheet (`:host`/`::part`).
pub const PREFS_HOST_SHEET: Sheet = sheet!("kit-prefs.css", "../../styles/kit-prefs.css");

/// A preferences page of an app: its nav row and document header.
pub trait Page: Copy + Eq + 'static {
	/// The app's icon set, which [`Page::icon`] draws from.
	type Icon: IconSet;

	/// The nav label (and a wide sheet's header).
	fn title(self) -> Cow<'static, str>;
	/// The nav icon.
	fn icon(self) -> Self::Icon;
	/// The document's headline.
	fn headline(self) -> Cow<'static, str>;
	/// The lead paragraph under it.
	fn lead(self) -> Cow<'static, str>;
}

/// What a preferences view reports to its host, emitted from its root
/// ([`Document::emit`]; hosts receive it with [`Document::receive_action`]
/// or [`Document::on_action`](stencil_ui::Document::on_action)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefsAction {
	/// Settings changed and saved.
	Save,
	/// About to show page `id` (the opaque [`PageMeta::id`]).
	Showing(u64),
	/// About to rebuild the document (drop handles into the old DOM).
	Clearing,
	/// The page closed (after sync; restore focus to the host surface).
	Closed,
	/// Back from a host-owned subpage on a stacked sheet.
	LeaveSubpage,
	/// A control changed in a way a finger feels ([`Feel`]).
	Feel(Feel),
	/// The search query changed.
	Query(String),
}

/// Behavioral policy provided on a [`Prefs`] root via [`Document::provide`].
#[derive(Clone, Default)]
pub struct PrefsPolicy {
	/// Localized title override for the sheet/page nav header.
	pub title:            Option<Cow<'static, str>>,
	/// Label for Back on a stacked sheet's root list (where closing returns).
	pub exit_label:       String,
	/// Whether a sheet uses the stacked (phone) presentation.
	pub stacked:          bool,
	/// Whether an unstacked sheet uses the wide (labeled column) presentation.
	pub wide:             bool,
	/// Suggestions for a stacked text setting editor `(label, value)`.
	pub suggest:          Option<Rc<dyn Fn(&str, &str) -> Vec<String>>>,
	/// The host calls [`sync`] after every [`PrefsAction::Query`]: [`set_query`]
	/// only records the query, so the results build once, from the host's
	/// refreshed model.
	pub host_syncs_query: bool,
}

impl fmt::Debug for PrefsPolicy {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("PrefsPolicy")
			.field("title", &self.title)
			.field("exit_label", &self.exit_label)
			.field("stacked", &self.stacked)
			.field("wide", &self.wide)
			.field("suggest", &self.suggest.as_ref().map(|_| ".."))
			.field("host_syncs_query", &self.host_syncs_query)
			.finish()
	}
}

impl PartialEq for PrefsPolicy {
	fn eq(&self, other: &Self) -> bool {
		self.title == other.title
			&& self.exit_label == other.exit_label
			&& self.stacked == other.stacked
			&& self.wide == other.wide
			&& self.host_syncs_query == other.host_syncs_query
			&& match (&self.suggest, &other.suggest) {
				(Some(a), Some(b)) => Rc::ptr_eq(a, b),
				(None, None) => true,
				_ => false,
			}
	}
}

impl Eq for PrefsPolicy {}

/// What a control's change feels like ([`PrefsModel::feel`],
/// [`PrefsAction::Feel`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feel {
	/// A discrete value changed: a switch flipped, a choice or a step taken.
	Tick,
	/// A stepper hit its bound and stayed.
	Bound,
}

/// A labeled group of pages in the nav.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group<P> {
	/// The group's heading.
	pub label: Cow<'static, str>,
	/// A dim note after the heading (the open repository).
	pub meta:  Option<String>,
	/// Its pages, in order.
	pub pages: Vec<P>,
	/// Why its pages can't open now (their rows dim and say so), or `None`.
	pub off:   Option<Cow<'static, str>>,
}

impl<P> Group<P> {
	/// An enabled group without a note.
	pub fn new(label: impl Into<Cow<'static, str>>, pages: Vec<P>) -> Self {
		Self { label: label.into(), meta: None, pages, off: None }
	}
}

/// How the preferences sit in the app ([`Options::form`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Form {
	/// A full page over the app's panel: the page nav down the left, the
	/// document beside it, Done at the top right.
	#[default]
	Page,
	/// A sheet docked beside the main surface, which stays live: a
	/// header with the title, close and search, the pages as an icon tab
	/// strip (`role=tablist`, each titled), a narrow document whose text
	/// fields sit under their labels. The app places and sizes `.pf.sheet`;
	/// [`set_stacked`] turns it into a phone's list-and-push stack and
	/// [`set_wide`] its strip into a labeled column of pages.
	Sheet,
}

/// What [`mount`] builds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
	/// Heads the nav and names it.
	pub title:  Cow<'static, str>,
	/// Adds the search field over every page's rows.
	pub search: bool,
	/// Page or sheet.
	pub form:   Form,
}

/// Type-erased page descriptor passed between [`Prefs`] and [`PrefsData`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageMeta {
	/// Opaque page identifier assigned by [`PrefsData`].
	pub id:       u64,
	/// The nav label (and a wide sheet's header).
	pub title:    Cow<'static, str>,
	/// The nav icon.
	pub icon:     AnyIcon,
	/// The document's headline.
	pub headline: Cow<'static, str>,
	/// The lead paragraph under it.
	pub lead:     Cow<'static, str>,
}

/// Type-erased equality token for [`PrefsModel::Key`].
pub trait PrefsKey: Any + 'static {
	/// Whether `self` equals `other` when both share the same concrete type.
	fn eq_key(&self, other: &dyn PrefsKey) -> bool;
}

impl<T: PartialEq + 'static> PrefsKey for T {
	fn eq_key(&self, other: &dyn PrefsKey) -> bool {
		(other as &dyn Any)
			.downcast_ref::<T>()
			.is_some_and(|o| self == o)
	}
}

/// Type-erased equality token for [`PrefsModel::Place`].
pub trait PrefsPlace: Any + 'static {
	/// Whether `self` equals `other` when both share the same concrete type.
	fn eq_place(&self, other: &dyn PrefsPlace) -> bool;
}

impl<T: PartialEq + 'static> PrefsPlace for T {
	fn eq_place(&self, other: &dyn PrefsPlace) -> bool {
		(other as &dyn Any)
			.downcast_ref::<T>()
			.is_some_and(|o| self == o)
	}
}

/// Type-erased preferences data source stored on a [`Prefs`] root.
pub trait PrefsData: Any + 'static {
	/// Maps a typed `P: Page` (via `&dyn Any`) to its opaque `u64` id.
	fn page_id(&self, page: &dyn Any) -> Option<u64>;
	/// Writes the typed `P: Page` for `id` into `out` (`&mut Option<P>` via
	/// `&mut dyn Any`).
	fn write_page(&self, id: u64, out: &mut dyn Any) -> bool;
	/// The nav's groups, in order.
	fn groups(&self) -> Vec<Group<PageMeta>>;
	/// Current structural rebuild key.
	fn key(&self, doc: &Document, prefs: Prefs) -> Box<dyn PrefsKey>;
	/// Builds `page`'s sections into `prefs`.
	fn build(&self, doc: &mut Document, prefs: Prefs, page: u64);
	/// About to show `page`.
	fn showing(&self, _doc: &mut Document, _page: u64) {}
	/// About to rebuild the document (drop handles into the old DOM).
	fn clearing(&self, _doc: &mut Document) {}
	/// The page closed (after sync; give focus back).
	fn closed(&self, _doc: &mut Document) {}
	/// Localized title for the sheet/page nav header.
	fn title(&self) -> Option<Cow<'static, str>> {
		None
	}
	/// The app's own level inside the open page on a stacked sheet.
	fn subpage(&self) -> Option<String> {
		None
	}
	/// Back from [`Self::subpage`] to the page.
	fn leave_subpage(&self, _doc: &mut Document) {}
	/// Stacked list row hook for `page`.
	fn nav_row(&self, _doc: &mut Document, _page: u64, _row: NodeId) {}
	/// Stacked list group hook for `label`.
	fn nav_group(&self, _doc: &mut Document, _label: &str, _items: NodeId) {}
	/// Suggestions for a stacked text setting editor.
	fn suggest(&self, _label: &str, _value: &str) -> Vec<String> {
		Vec::new()
	}
	/// Tactile feedback for a control change.
	fn feel(&self, _doc: &mut Document, _feel: Feel) {}
}

/// A preferences view's data source ([`PrefsData`]).
pub type PrefsSource = Rc<dyn PrefsData>;

/// A typed preferences host model, analogous to
/// [`GridModel`](super::GridModel).
///
/// Hosts wrap an `Rc<RefCell<M>>` via [`source`] or [`Prefs::mount_model`].
pub trait PrefsModel: 'static {
	/// The app's page type.
	type Page: Page;
	/// The settings the controls read and write.
	type Settings: 'static;
	/// Which copy of the settings a control reads and writes: `()` for an
	/// app with one, else its own and others' (another machine's).
	type Place: Copy + PartialEq + 'static;
	/// Everything besides the page and the query the pages' structure
	/// depends on (open repository, hosts, …); the page rebuilds when it
	/// changes.
	type Key: PartialEq + 'static;

	/// The app's own settings: where rows editing through [`keys`] save.
	const OWN: Self::Place;

	/// The settings at `place`.
	fn settings(&mut self, place: Self::Place) -> &mut Self::Settings;
	/// Persists (and applies) the settings at `place`.
	fn save_settings(&mut self, doc: &mut Document, place: Self::Place);
	/// Where the control in row slot `ctl` reads and writes, told by what
	/// its setter changes.
	fn place(
		&mut self,
		doc: &mut Document,
		ctl: NodeId,
		probe: &dyn Fn(&mut Self::Settings),
	) -> Self::Place;
	/// The current [`Self::Key`].
	fn key(&self, doc: &Document, prefs: Prefs) -> Self::Key;
	/// The nav's groups, in order.
	fn groups(&self) -> Vec<Group<Self::Page>>;
	/// Builds `page`'s sections with [`section`] and the controls.
	fn build(&mut self, doc: &mut Document, prefs: Prefs, page: Self::Page);
	/// About to show `page` (load what it needs).
	fn showing(&mut self, _doc: &mut Document, _page: Self::Page) {}
	/// About to rebuild the document (drop handles into the old one).
	fn clearing(&mut self, _doc: &mut Document) {}
	/// The page closed (after sync; give focus back).
	fn closed(&mut self, _doc: &mut Document) {}
	/// Localized title for the sheet/page nav header; when `Some`, updates the
	/// mounted title and nav label whenever the active locale changes.
	fn title(&self) -> Option<Cow<'static, str>> {
		None
	}
	/// The app's own level inside the open page on a stacked sheet, by its
	/// title; `None` at the page.
	fn subpage(&self) -> Option<String> {
		None
	}
	/// Back from [`Self::subpage`] to the page.
	fn leave_subpage(&mut self, _doc: &mut Document) {}
	/// A stacked list's row for `page` was built (`row`, its `.nav-row`).
	fn nav_row(&mut self, _doc: &mut Document, _page: Self::Page, _row: NodeId) {}
	/// A stacked list's group labeled `label` was built (`items`, its rows'
	/// container).
	fn nav_group(&mut self, _doc: &mut Document, _label: &str, _items: NodeId) {}
	/// Suggestions for a stacked sheet's editor for `label` holding `value`.
	fn suggest(&mut self, _label: &str, _value: &str) -> Vec<String> {
		Vec::new()
	}
	/// A control changed in a way a finger feels ([`Feel`]).
	fn feel(&mut self, _doc: &mut Document, _feel: Feel) {}
}

/// Adapts a typed `Rc<RefCell<M>>` into a type-erased [`PrefsSource`].
struct PrefsAdapter<M: PrefsModel> {
	cell:  Rc<RefCell<M>>,
	pages: RefCell<Vec<M::Page>>,
}

impl<M: PrefsModel> PrefsAdapter<M> {
	fn id_of(&self, page: M::Page) -> u64 {
		let mut pages = self.pages.borrow_mut();
		if let Some(i) = pages.iter().position(|&p| p == page) {
			i as u64
		} else {
			pages.push(page);
			(pages.len() - 1) as u64
		}
	}

	fn page_of(&self, id: u64) -> Option<M::Page> {
		self.pages.borrow().get(id as usize).copied()
	}
}

impl<M: PrefsModel> PrefsData for PrefsAdapter<M> {
	fn page_id(&self, page: &dyn Any) -> Option<u64> {
		page.downcast_ref::<M::Page>().map(|&p| self.id_of(p))
	}

	fn write_page(&self, id: u64, out: &mut dyn Any) -> bool {
		let Some(page) = self.page_of(id) else {
			return false;
		};
		let Some(slot) = out.downcast_mut::<Option<M::Page>>() else {
			return false;
		};
		*slot = Some(page);
		true
	}

	fn groups(&self) -> Vec<Group<PageMeta>> {
		let groups = self.cell.borrow().groups();
		groups
			.into_iter()
			.map(|g| Group {
				label: g.label,
				meta:  g.meta,
				pages: g
					.pages
					.into_iter()
					.map(|p| PageMeta {
						id:       self.id_of(p),
						title:    p.title(),
						icon:     p.icon().any(),
						headline: p.headline(),
						lead:     p.lead(),
					})
					.collect(),
				off:   g.off,
			})
			.collect()
	}

	fn key(&self, doc: &Document, prefs: Prefs) -> Box<dyn PrefsKey> {
		Box::new(self.cell.borrow().key(doc, prefs))
	}

	fn build(&self, doc: &mut Document, prefs: Prefs, page: u64) {
		let Some(page) = self.page_of(page) else {
			return;
		};
		self.cell.borrow_mut().build(doc, prefs, page);
	}

	fn showing(&self, doc: &mut Document, page: u64) {
		if let Some(page) = self.page_of(page) {
			self.cell.borrow_mut().showing(doc, page);
		}
	}

	fn clearing(&self, doc: &mut Document) {
		self.cell.borrow_mut().clearing(doc);
	}

	fn closed(&self, doc: &mut Document) {
		self.cell.borrow_mut().closed(doc);
	}

	fn title(&self) -> Option<Cow<'static, str>> {
		self.cell.borrow().title()
	}

	fn subpage(&self) -> Option<String> {
		self.cell.borrow().subpage()
	}

	fn leave_subpage(&self, doc: &mut Document) {
		self.cell.borrow_mut().leave_subpage(doc);
	}

	fn nav_row(&self, doc: &mut Document, page: u64, row: NodeId) {
		if let Some(page) = self.page_of(page) {
			self.cell.borrow_mut().nav_row(doc, page, row);
		}
	}

	fn nav_group(&self, doc: &mut Document, label: &str, items: NodeId) {
		self.cell.borrow_mut().nav_group(doc, label, items);
	}

	fn suggest(&self, label: &str, value: &str) -> Vec<String> {
		self.cell.borrow_mut().suggest(label, value)
	}

	fn feel(&self, doc: &mut Document, feel: Feel) {
		self.cell.borrow_mut().feel(doc, feel);
	}
}

/// Wraps a typed `Rc<RefCell<M>>` as a type-erased [`PrefsSource`].
pub fn source<M: PrefsModel>(model: Rc<RefCell<M>>) -> PrefsSource {
	Rc::new(PrefsAdapter { cell: model, pages: RefCell::new(Vec::new()) })
}

/// Extracts the typed `Rc<RefCell<M>>` from `root`'s [`PrefsSource`].
fn model_cell<M: PrefsModel>(doc: &Document, root: NodeId) -> Option<Rc<RefCell<M>>> {
	let src = doc.state::<PrefsSource>(root)?;
	(src.as_ref() as &dyn Any)
		.downcast_ref::<PrefsAdapter<M>>()
		.map(|adapter| Rc::clone(&adapter.cell))
}

/// What the document last showed: page id, key (as the build left it),
/// whether it lists search results, revision, and the level inside the page
/// a stacked sheet showed ([`level`]).
struct Shown {
	page:      u64,
	key:       Box<dyn PrefsKey>,
	searching: bool,
	rev:       u64,
	level:     Option<String>,
}

/// A stacked sheet's editor for a text setting ([`text`]): the page pushed
/// over its row, with the field and what it might hold.
#[derive(Clone)]
struct Editor {
	/// The row's label: the editor's title.
	label:       String,
	/// The field's placeholder.
	placeholder: String,
	/// Reads the setting.
	read:        Rc<dyn Fn(&Document) -> String>,
	/// Writes it (`immediate = true` saves and pops back; `false` debounces).
	write:       Rc<dyn Fn(&mut Document, String, bool)>,
	/// The suggestions' list, once built.
	list:        NodeId,
	/// The setting names fonts: the suggestions are families, each in its
	/// own face ([`FontPicker::suggest`]), not [`PrefsModel::suggest`]'s.
	fonts:       Option<FontPicker>,
}

/// Where a stacked page opened from a search result lands ([`show_at`]):
/// the section (its `data-q`) and the query's words, whose rows flash.
struct Land {
	/// The section's `data-q`.
	section: String,
	/// The query's words.
	terms:   Vec<String>,
}

/// What a stacked sheet shows ([`face`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Face {
	/// The page list.
	List,
	/// A page pushed over it.
	Page,
	/// Search results.
	Search,
}

/// The search results' parts that follow the query, and the query they
/// show ([`show_matches`]).
struct Found {
	/// `Search · n settings`.
	eyebrow:    NodeId,
	/// `Settings matching “…”`.
	title:      NodeId,
	/// The note shown when nothing matches.
	none:       NodeId,
	/// Its title.
	none_title: NodeId,
	/// The query the results show.
	query:      String,
}

/// Per-node state stored on the `.pf` root.
struct PrefsInner {
	/// The open page id.
	page:           Option<u64>,
	/// Page or sheet.
	form:           Form,
	/// Whether the sheet is stacked ([`set_stacked`]).
	stacked:        bool,
	/// Whether the sheet has room for its pages as a labeled column
	/// ([`set_wide`]; [`Prefs::wide`] says whether it shows so).
	wide:           bool,
	/// Whether a stacked sheet shows its page list rather than the page.
	listing:        bool,
	/// What the stacked sheet showed at the last [`sync`] (`None` unstacked).
	face:           Option<Face>,
	/// Base title from [`Options::title`].
	base_title:     Cow<'static, str>,
	/// Title override from [`PrefsPolicy`].
	policy_title:   Option<Cow<'static, str>>,
	/// Suggest hook from [`PrefsPolicy`].
	policy_suggest: Option<Rc<dyn Fn(&str, &str) -> Vec<String>>>,
	/// Last [`PrefsPolicy`] applied from context.
	last_policy:    Option<PrefsPolicy>,
	/// Effective title, what the header says outside a pushed page.
	title:          Cow<'static, str>,
	/// The locale and catalog revision last applied.
	language:       Option<(stencil_i18n::Locale, u64)>,
	/// Done on the page or Close on the sheet.
	dismiss:        NodeId,
	/// The header's title.
	name:           NodeId,
	/// The sheet's back button.
	back:           Option<NodeId>,
	/// Its label: where it goes.
	back_label:     NodeId,
	/// What Back on a stacked list says (where closing returns to).
	exit:           String,
	/// A stacked sheet's editor pushed over a text row.
	edit:           Option<Editor>,
	/// The page's scroll when a level inside it was pushed over it.
	under:          f32,
	/// Where the next build of a page opened from search lands.
	land:           Option<Land>,
	/// Bumped by each press on a stepper's button and each release: a
	/// pending repeat whose count is stale is dropped.
	hold_seq:       u64,
	/// A held stepper button repeated: the click its release makes is
	/// not another step.
	held:           bool,
	/// The nav's groups.
	groups:         NodeId,
	/// The open page's card in a vertical nav ([`place_plate`]).
	plate:          NodeId,
	/// The clicked row's tint while the plate is on its way ([`wipe`]).
	wake:           NodeId,
	/// Generation counter for `nav` group reconciliation.
	nav_gen:        u64,
	/// The groups the nav's rows were built from and whether they were built
	/// as a wide sheet's column (`None` for a stacked list, always rebuilt).
	nav_built:      Option<(Vec<Group<PageMeta>>, bool)>,
	/// The search field, when the page has one.
	search:         Option<NodeId>,
	/// The search field's wrapper and clear control.
	search_field:   Option<FieldHandle>,
	/// The document scroller.
	scroll:         NodeId,
	/// The document.
	doc:            NodeId,
	/// Where [`section`] appends (the document, or a search result's page).
	into:           NodeId,
	/// The search query.
	query:          String,
	/// What the document last showed.
	shown:          Option<Shown>,
	/// The search results, while the document lists them.
	found:          Option<Found>,
	/// Bumped to force a rebuild.
	rev:            u64,
	/// Where settings changed but are not yet saved.
	pending:        Option<(Box<dyn PrefsPlace>, Box<dyn FnOnce(&mut Document)>)>,
	/// The chords a sequence recorder has so far.
	chords:         Vec<KeyPress>,
	/// The modifier key pressed alone on a recorder: a tap if it goes up
	/// before anything else goes down.
	tap:            Option<KeyPress>,
	/// Bumped by each recorded chord and each start or stop of a recorder:
	/// a pending add whose count is stale is dropped.
	chord_seq:      u64,
}

/// Inputs to mount or patch a [`Prefs`] component.
#[derive(Clone, Default)]
pub struct PrefsProps {
	/// Title, search field toggle, and page/sheet form.
	pub options: Options,
	/// Host data source ([`PrefsData`] / [`PrefsModel`]).
	pub source:  Option<PrefsSource>,
}

/// The mounted preferences page (`Copy` handle to `.pf`, implementing
/// [`RetainedComponent`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Prefs {
	root: NodeId,
}

impl RetainedComponent for Prefs {
	// PrefsAction is output for the host, including while rendering. Receiving
	// it here would borrow the rendering component again on every rebuild.
	type Action = std::convert::Infallible;
	type Props<'a> = PrefsProps;
	type State = Self;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some((PREFS_HOST, &PREFS_HOST_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: PrefsProps) -> (NodeId, Self) {
		let root = mount_dom(doc, parent, props.options, props.source);
		(root, Self { root })
	}

	fn patch(doc: &mut Document, root: NodeId, _state: &mut Self, props: PrefsProps) {
		if let Some(src) = props.source {
			doc.set_state(root, src);
		}
		if let Some(p) = doc.state_mut::<PrefsInner>(root)
			&& p.base_title != props.options.title
		{
			p.base_title = props.options.title;
			p.title = p.base_title.clone();
			p.language = None;
		}
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut Self) {
		doc.use_context::<PrefsPolicy>(root);
		sync(doc, *state);
	}
}

impl Prefs {
	/// Wraps an existing `.pf` root node.
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// Mounts the page, closed, into `parent` with a type-erased
	/// [`PrefsSource`].
	pub fn mount(doc: &mut Document, parent: NodeId, options: Options, source: PrefsSource) -> Self {
		let root = doc.mount_component::<Self>(parent, PrefsProps { options, source: Some(source) });
		Self { root }
	}

	/// Mounts the page, closed, into `parent` backed by a typed [`PrefsModel`].
	pub fn mount_model<M: PrefsModel>(
		doc: &mut Document,
		parent: NodeId,
		options: Options,
		model: Rc<RefCell<M>>,
	) -> Self {
		Self::mount(doc, parent, options, source(model))
	}

	/// Whether the page shows.
	pub fn is_open(self, doc: &Document) -> bool {
		doc.state::<PrefsInner>(self.root)
			.is_some_and(|p| p.page.is_some())
	}

	/// The open page id.
	pub fn page_id(self, doc: &Document) -> Option<u64> {
		doc.state::<PrefsInner>(self.root).and_then(|p| p.page)
	}

	/// The open page.
	pub fn page<P: Page>(self, doc: &Document) -> Option<P> {
		let id = self.page_id(doc)?;
		let src = doc.state::<PrefsSource>(self.root)?;
		let mut out: Option<P> = None;
		src.write_page(id, &mut out);
		out
	}

	/// Switches the open page without side effects (an app correcting a page
	/// that can't show, before [`sync`]); no-op while closed.
	pub fn redirect<P: Page>(self, doc: &mut Document, page: P) {
		let Some(id) = page_id_of(doc, self.root, &page) else {
			return;
		};
		self.redirect_id(doc, id);
	}

	/// Switches the open page by opaque id without side effects; no-op while
	/// closed.
	pub fn redirect_id(self, doc: &mut Document, id: u64) {
		if let Some(p) = doc.state_mut::<PrefsInner>(self.root)
			&& p.page.is_some()
		{
			p.page = Some(id);
		}
	}

	/// Whether the sheet is stacked (the app's phone shell reads it to
	/// route its own back gestures).
	pub fn stacked(self, doc: &Document) -> bool {
		doc.state::<PrefsInner>(self.root)
			.is_some_and(|p| p.stacked)
	}

	/// Whether the sheet shows its pages as a labeled column beside the
	/// document ([`set_wide`]; a stacked sheet never does).
	pub fn wide(self, doc: &Document) -> bool {
		doc.state::<PrefsInner>(self.root)
			.is_some_and(|p| p.wide && !p.stacked)
	}

	/// Whether a stacked sheet shows its page list rather than a page (the
	/// app's phone shell reads it to label its back affordance).
	pub fn listing(self, doc: &Document) -> bool {
		doc.state::<PrefsInner>(self.root)
			.is_some_and(|p| p.listing)
	}

	/// The search query.
	pub fn query(self, doc: &Document) -> &str {
		doc.state::<PrefsInner>(self.root)
			.map_or("", |p| p.query.as_str())
	}

	/// Where [`section`] appends: while [`PrefsModel::build`] runs, the
	/// element off the document its page builds into, else the document.
	pub fn target(self, doc: &Document) -> NodeId {
		doc.state::<PrefsInner>(self.root)
			.map_or(NodeId::default(), |p| p.into)
	}

	/// `.pf`, the page root.
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// Whether keyboard focus is inside the page (a sheet shares the window
	/// with a live surface, whose keys win while it has focus).
	pub fn has_focus(self, doc: &Document) -> bool {
		self.is_open(doc) && doc.focused_within(self.root).is_some()
	}

	/// The document (what [`section`]s go into outside search).
	pub fn doc(self, doc: &Document) -> NodeId {
		doc.state::<PrefsInner>(self.root)
			.map_or(NodeId::default(), |p| p.doc)
	}

	/// The nav groups container.
	pub fn groups(self, doc: &Document) -> NodeId {
		doc.state::<PrefsInner>(self.root)
			.map_or(NodeId::default(), |p| p.groups)
	}

	/// The search input node, if the page has search enabled.
	pub fn search(self, doc: &Document) -> Option<NodeId> {
		doc.state::<PrefsInner>(self.root).and_then(|p| p.search)
	}

	/// The document scroller.
	pub fn scroll(self, doc: &Document) -> NodeId {
		doc.state::<PrefsInner>(self.root)
			.map_or(NodeId::default(), |p| p.scroll)
	}

	/// Shows `page` (clearing a search; a stacked sheet pushes it, leaving the
	/// list) and syncs.
	pub fn show<P: Page>(self, doc: &mut Document, page: P) {
		show(doc, self, page);
	}

	/// Shows page `id` and syncs.
	pub fn show_id(self, doc: &mut Document, id: u64) {
		show_id(doc, self, id);
	}

	/// Opens `page` from search results at `section`.
	pub fn show_at<P: Page>(self, doc: &mut Document, page: P, section: &str) {
		show_at(doc, self, page, section);
	}

	/// Closes the page (saving pending edits); no-op while closed.
	pub fn close(self, doc: &mut Document) {
		close(doc, self);
	}

	/// Esc while the page shows: goes [`back`]; `false` while closed.
	pub fn escape(self, doc: &mut Document) -> bool {
		escape(doc, self)
	}

	/// Switches a sheet's stacked presentation (a phone).
	pub fn set_stacked(self, doc: &mut Document, on: bool) {
		set_stacked(doc, self, on);
	}

	/// Gives a sheet room for its pages as a labeled column, or takes it back.
	pub fn set_wide(self, doc: &mut Document, on: bool) {
		set_wide(doc, self, on);
	}

	/// Sets what Back says on a stacked sheet's list.
	pub fn set_exit(self, doc: &mut Document, label: &str) {
		set_exit(doc, self, label);
	}

	/// Opens the stack at its page list, or goes back to it.
	pub fn list(self, doc: &mut Document) {
		list(doc, self);
	}

	/// Goes back one level.
	pub fn back(self, doc: &mut Document) {
		back(doc, self);
	}

	/// Whether a stacked sheet shows a level pushed inside its page.
	pub fn deep(self, doc: &Document) -> bool {
		deep(doc, self)
	}

	/// Focuses what the sheet shows.
	pub fn focus(self, doc: &mut Document) {
		focus(doc, self);
	}

	/// Focuses the search field (`false` without one or while closed).
	pub fn focus_search(self, doc: &mut Document) -> bool {
		focus_search(doc, self)
	}

	/// Searches for `query`.
	pub fn set_query(self, doc: &mut Document, query: &str) {
		set_query(doc, self, query);
	}

	/// Shows or hides the page, applies a stacked sheet's face and rebuilds
	/// the page when its structure changed.
	pub fn sync(self, doc: &mut Document) {
		sync(doc, self);
	}

	/// Saves edits still waiting for their debounce.
	pub fn flush(self, doc: &mut Document) {
		flush(doc, self);
	}

	/// Forces the page to rebuild on the next [`sync`].
	pub fn refresh(self, doc: &mut Document) {
		refresh(doc, self);
	}
}

/// Site marker for `EventKind::Dismiss` binding on `.pf` root.
struct PrefsDismiss;

/// Site marker for `Prefs` search action owner.
struct PrefsOwner(NodeId);

/// Per-row page id stored on `.nav-row` tabs.
#[derive(Clone, Copy)]
struct NavPage(u64);

/// Type-erased activation closure stored on keyboard-activatable controls.
#[derive(Clone)]
struct ActivateFn(Rc<dyn Fn(&mut Document)>);

/// Type-erased switch state change closure stored on `.pf-ctl`.
#[derive(Clone)]
struct SwitchApply(Rc<dyn Fn(&mut Document, bool)>);

/// Type-erased menu choice handler stored on `menu_row`'s `Menu<()>`.
#[derive(Clone)]
struct ChoiceMenuHandler(Rc<dyn Fn(&mut Document, &PopupAction) -> bool>);

/// Whether `node` is `root` or inside it.
fn within(doc: &Document, node: NodeId, root: NodeId) -> bool {
	doc.contains(node) && (node == root || doc.ancestors(node).any(|a| a == root))
}

/// Resolves a typed `P: Page` to its opaque `u64` id via `root`'s source.
fn page_id_of<P: Page>(doc: &Document, root: NodeId, page: &P) -> Option<u64> {
	doc.state::<PrefsSource>(root)?.page_id(page)
}

/// A row's keyboard activation and the button's click share one callback.
fn bind_activation(doc: &mut Document, button: NodeId, callback: impl Fn(&mut Document) + 'static) {
	doc.set_state(button, ActivateFn(Rc::new(callback)));
	doc.on_event(button, EventKind::Click, |doc, ev| activate_node(doc, ev.current));
}

fn activate_node(doc: &mut Document, node: NodeId) {
	if let Some(f) = doc.state::<ActivateFn>(node).cloned() {
		(f.0)(doc);
	} else if doc.has_class(node, "pf-sw") {
		// Let Switch update its retained state and emit SwitchAction.
		doc.click(node);
	}
}

/// Structural slots of a preferences page.
pub struct PageFrame {
	/// Page root.
	pub root:   NodeId,
	/// Navigation container.
	pub nav:    NodeId,
	/// Branding and navigation actions.
	pub brand:  NodeId,
	/// Navigation groups.
	pub groups: NodeId,
	/// Document scroller.
	pub scroll: NodeId,
	/// Document content.
	pub doc:    NodeId,
}

/// Mounts the shared page structure, leaving branding and contents to the
/// caller.
pub fn page_frame(ui: &mut Document, parent: NodeId) -> PageFrame {
	let root = ui.create(Tag::Div);
	ui.append(parent, root);
	// Embedded pages supply their own chrome rather than mounting Prefs,
	// but share its host and any application skins registered for it.
	ui.attach_component_sheets(root, PREFS_HOST, [&PREFS_HOST_SHEET]);
	let mut nav = NodeId::default();
	let mut brand = NodeId::default();
	let mut groups = NodeId::default();
	let mut scroll = NodeId::default();
	let mut doc = NodeId::default();
	ui!(patch ui, root =>
		<div class="pf">
			<nav ref={&mut nav} class="pf-nav" part="nav">
				<div ref={&mut brand} class="pf-brand"/>
				<div ref={&mut groups} class="pf-groups"/>
			</nav>
			<div ref={&mut scroll} class="pf-scroll" part="scroll">
				<div ref={&mut doc} class="pf-doc" part="doc"/>
			</div>
		</div>
	);
	let _ = crate::Scrollbar::attach(ui, root, scroll).observe_content(ui, doc);
	PageFrame { root, nav, brand, groups, scroll, doc }
}

/// Mounts the page, closed, into `parent` with `source`.
pub fn mount(doc: &mut Document, parent: NodeId, options: Options, source: PrefsSource) -> Prefs {
	Prefs::mount(doc, parent, options, source)
}

/// Mounts the page, closed, into `parent` backed by a typed [`PrefsModel`].
pub fn mount_model<M: PrefsModel>(
	doc: &mut Document,
	parent: NodeId,
	options: Options,
	model: Rc<RefCell<M>>,
) -> Prefs {
	Prefs::mount_model(doc, parent, options, model)
}

/// Builds the `.pf` DOM and attaches state/listeners on `Document`.
fn mount_dom(
	doc: &mut Document,
	parent: NodeId,
	options: Options,
	source: Option<PrefsSource>,
) -> NodeId {
	let Options { title, search, form } = options;
	let root = doc.create(Tag::Div);
	doc.append(parent, root);
	let mut nav = NodeId::default();
	let mut brand = NodeId::default();
	let mut mark = NodeId::default();
	let mut name = NodeId::default();
	let mut groups = NodeId::default();
	let mut plate = NodeId::default();
	let mut wake = NodeId::default();
	let mut scroll = NodeId::default();
	let mut doc_node = NodeId::default();
	// The wake and the plate are the groups' unmanaged children: [`nav`]'s
	// groups go before them, so they paint under their rows.
	ui!(patch doc, root =>
		<div class="pf" class:sheet={form == Form::Sheet}>
			<nav ref={&mut nav} class="pf-nav" part="nav" aria-label={title.clone()}>
				<div ref={&mut brand} class="pf-brand">
					<span ref={&mut mark} class="pf-mark"/>
					<span ref={&mut name} class="pf-name"/>
				</div>
				<div ref={&mut groups} class="pf-groups">
					<i ref={&mut wake} class="pf-wake" aria-hidden="true"/>
					<i ref={&mut plate} class="pf-plate" aria-hidden="true"/>
				</div>
			</nav>
			<div ref={&mut scroll} class="pf-scroll" part="scroll">
				<div ref={&mut doc_node} class="pf-doc" part="doc"/>
			</div>
		</div>
	);
	let _ = crate::Scrollbar::attach(doc, root, scroll).observe_content(doc, doc_node);
	IconHandle::mount(Icon::Sliders, doc, mark);
	doc.set_text(name, &title);
	doc.set_attr(groups, "role", "tablist");
	let mut wiping = None;
	doc.on_flip_travel(plate, move |doc, travel| {
		// A new travel ends the last one's wipe: the wake has moved on.
		if let Some(last) = wiping.take() {
			doc.anim_cancel(last);
		}
		wiping = wipe(doc, groups, wake, travel);
	});
	doc.set_attr(groups, "aria-orientation", match form {
		Form::Page => "vertical",
		Form::Sheet => "horizontal",
	});
	doc.on_event(groups, EventKind::KeyDown, move |doc, ev| nav_key(doc, root, ev));
	doc.on_event(groups, EventKind::Click, move |doc, _| {
		if doc.contains(groups) {
			focus::rove(doc, groups);
		}
	});
	doc.set_focus_boundary(root, true);
	doc.on_event(root, EventKind::KeyDown, move |doc, ev| page_key(doc, root, ev));
	doc.bind_event::<PrefsDismiss, _>(root, EventKind::Dismiss, move |doc, ev| {
		if ev.target == root && Prefs::from_root(root).is_open(doc) {
			ev.prevent();
			back(doc, Prefs { root });
		}
	});

	let (dismiss, back_button) = match form {
		Form::Page => {
			let done = doc.create(Tag::Div);
			doc.append(root, done);
			let mut button = NodeId::default();
			ui!(patch doc, done =>
				<div class="pf-top">
					<span class="kbd">"esc"</span>
					<button ref={&mut button} class="btn sm"/>
				</div>
			);
			IconHandle::mount(Icon::Check, doc, button);
			doc.on_event(button, EventKind::Click, move |doc, _| close(doc, Prefs { root }));
			(doc.append_text(button, ""), None)
		},
		Form::Sheet => {
			let close_btn = doc.create(Tag::Button);
			doc.add_class(close_btn, "icon-btn");
			doc.add_class(close_btn, "pf-close");
			doc.append(brand, close_btn);
			IconHandle::mount(Icon::X, doc, close_btn);
			doc.on_event(close_btn, EventKind::Click, move |doc, _| close(doc, Prefs { root }));
			// Shown only while stacked (CSS): first in the header, named for
			// where it goes ([`face`]).
			let b_root = doc.create(Tag::Button);
			doc.append(brand, b_root);
			let mut b_label = NodeId::default();
			ui!(patch doc, b_root =>
				<button class="icon-btn pf-back"><span ref={&mut b_label} class="pf-back-l"/></button>
			);
			let ico = IconHandle::mount(Icon::Back, doc, b_root).root;
			doc.insert_before(b_root, ico, Some(b_label));
			doc.on_event(b_root, EventKind::Click, move |doc, _| back(doc, Prefs { root }));
			let first = doc.children(brand).first().copied();
			doc.insert_before(brand, b_root, first);
			(close_btn, Some((b_root, b_label)))
		},
	};
	let (back_button, back_label) = back_button.unzip();
	let search = search.then(|| {
		let s_root = doc.mount_component::<SearchField<()>>(
			nav,
			SearchField::<()>::default().claim_empty_escape(true),
		);
		let s = doc
			.component_state::<SearchField<()>>(s_root)
			.map(|st| st.field())
			.expect("a just-mounted search field has state");
		doc.add_class(s.root, "pf-search");
		doc.insert_before(nav, s.root, Some(groups));
		doc.set_state(s_root, PrefsOwner(root));
		doc.receive_action::<FieldAction>(s_root, on_search_action);
		doc.on_event(s.input, EventKind::KeyDown, move |doc, ev| search_key(doc, root, ev));
		s
	});
	if let Some(src) = source {
		doc.set_state(root, src);
	}
	doc.set_state(root, PrefsInner {
		page: None,
		form,
		stacked: false,
		wide: false,
		listing: false,
		face: None,
		base_title: title.clone(),
		policy_title: None,
		policy_suggest: None,
		last_policy: None,
		title,
		language: None,
		dismiss,
		name,
		back: back_button,
		back_label: back_label.unwrap_or_default(),
		exit: String::new(),
		edit: None,
		under: 0.0,
		land: None,
		hold_seq: 0,
		held: false,
		groups,
		plate,
		wake,
		nav_gen: 0,
		nav_built: None,
		search: search.map(|s| s.input),
		search_field: search,
		scroll,
		doc: doc_node,
		into: doc_node,
		query: String::new(),
		shown: None,
		found: None,
		rev: 0,
		pending: None,
		chords: Vec::new(),
		tap: None,
		chord_seq: 0,
	});
	localize(doc, root);
	root
}

/// Routes `SearchField` actions (`Input`, `Escape`) back to the owning `Prefs`.
fn on_search_action(doc: &mut Document, node: NodeId, action: &FieldAction) -> bool {
	let Some(root) = doc.state::<PrefsOwner>(node).map(|o| o.0) else {
		return false;
	};
	match action {
		FieldAction::Input(query) => {
			set_query(doc, Prefs { root }, query);
			true
		},
		FieldAction::Escape => {
			back(doc, Prefs { root });
			true
		},
		FieldAction::Submit(_) => false,
	}
}

/// Applies [`PrefsPolicy`] provided through [`Document::provide`] when it
/// changes.
fn apply_policy(doc: &mut Document, root: NodeId) {
	let Some(policy) = doc.context::<PrefsPolicy>(root) else {
		return;
	};
	if doc
		.state::<PrefsInner>(root)
		.and_then(|p| p.last_policy.as_ref())
		== Some(policy)
	{
		return;
	}
	let policy = policy.clone();
	let Some(p) = doc.state_mut::<PrefsInner>(root) else {
		return;
	};
	if p.form == Form::Sheet {
		if p.stacked != policy.stacked {
			p.stacked = policy.stacked;
			p.edit = None;
			p.rev += 1;
		}
		if p.wide != policy.wide {
			p.wide = policy.wide;
			p.rev += 1;
		}
	}
	policy.exit_label.clone_into(&mut p.exit);
	p.policy_title.clone_from(&policy.title);
	p.policy_suggest.clone_from(&policy.suggest);
	p.last_policy = Some(policy);
	p.language = None;
}

/// Updates the mounted scaffold and invalidates the open document when the
/// language changes.
fn localize(doc: &mut Document, root: NodeId) {
	let language = (stencil_i18n::active_locale(), stencil_i18n::revision());
	let unchanged = doc
		.state::<PrefsInner>(root)
		.is_some_and(|p| p.language.as_ref() == Some(&language));
	if unchanged {
		return;
	}
	let updated_title = doc.state::<PrefsSource>(root).and_then(|s| s.title());
	let Some(p) = doc.state_mut::<PrefsInner>(root) else {
		return;
	};
	p.language = Some(language);
	p.rev += 1;
	if let Some(title) = updated_title.or_else(|| p.policy_title.clone()) {
		p.title = title;
	} else {
		p.title = p.base_title.clone();
	}
	let (form, dismiss, back, groups, search, name) =
		(p.form, p.dismiss, p.back, p.groups, p.search_field, p.name);
	let title_text = p.title.clone();
	let lower_title = (form == Form::Sheet).then(|| p.title.to_lowercase());
	doc.set_text(name, &title_text);
	if let Some(nav) = doc.parent(groups) {
		doc.set_attr(nav, "aria-label", title_text);
	}
	doc.set_attr(groups, "aria-label", stencil_i18n::tr!("prefs.pages"));
	if let Some(title) = lower_title {
		let close = stencil_i18n::tr!("prefs.close", title = title);
		doc.set_attr(dismiss, "title", format!("{close}  esc"));
		doc.set_attr(dismiss, "aria-label", close);
	} else {
		doc.set_text(dismiss, &stencil_i18n::tr!("prefs.done"));
	}
	if let Some(back) = back {
		let label = stencil_i18n::tr!("navigation.back");
		doc.set_attr(back, "title", format!("{label}  esc"));
		doc.set_attr(back, "aria-label", label);
	}
	if let Some(search) = search {
		let label = stencil_i18n::tr!("prefs.search");
		doc.set_attr(search.input, "title", format!("{label}  {}", super::primary_chord("F")));
		doc.set_attr(search.input, "placeholder", label.clone());
		doc.set_attr(search.input, "aria-label", label);
		if let Some(clear) = search.clear {
			let label = stencil_i18n::tr!("field.clear");
			doc.set_attr(clear, "title", label.clone());
			doc.set_attr(clear, "aria-label", label);
		}
	}
}

/// The search field's keys: Esc clears a query (else goes [`back`]), ⏎
/// opens the first result's page, ↓ moves to the document's first stop.
fn search_key(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
		return;
	}
	match ev.key {
		Some(Key::Down) => {
			ev.prevent();
			ev.stop();
			land_at(doc, root, 0);
		},
		Some(Key::Enter) => {
			ev.prevent();
			let Some(doc_node) = doc.state::<PrefsInner>(root).map(|p| p.doc) else {
				return;
			};
			let part = doc
				.children(doc_node)
				.iter()
				.copied()
				.find(|&n| doc.has_class(n, "pf-part") && doc.attr(n, "hidden").is_none());
			let heading = part.and_then(|p| doc.children(p).first().copied());
			if let Some(page) = heading.and_then(|h| part_page(doc, root, h)) {
				show_id(doc, Prefs { root }, page.id);
			}
		},
		_ => {},
	}
}

/// The page a search result heading opens (its index in the nav).
fn part_page(doc: &Document, root: NodeId, heading: NodeId) -> Option<PageMeta> {
	let index: usize = doc.attr(heading, "data-i")?.text()?.parse().ok()?;
	pages(doc, root).into_iter().nth(index)
}

/// Every page that can open, in nav order.
fn pages(doc: &Document, root: NodeId) -> Vec<PageMeta> {
	let Some(src) = doc.state::<PrefsSource>(root) else {
		return Vec::new();
	};
	src.groups()
		.into_iter()
		.filter(|g| g.off.is_none())
		.flat_map(|g| g.pages)
		.collect()
}

/// Shows `page` (clearing a search; a stacked sheet pushes it, leaving the
/// list) and syncs.
pub fn show<P: Page>(doc: &mut Document, prefs: Prefs, page: P) {
	let Some(id) = page_id_of(doc, prefs.root, &page) else {
		return;
	};
	show_id(doc, prefs, id);
}

/// Release the previous exit's clock, inertness and completion before
/// handing the sheet's layer to a new presentation.
fn present(doc: &mut Document, root: NodeId) {
	doc.cancel_exit(root);
	doc.show_top_layer(root, LayerTier::Sheet, InputTrap::None);
}

/// Shows page `id` (clearing a search; a stacked sheet pushes it, leaving the
/// list) and syncs.
pub fn show_id(doc: &mut Document, prefs: Prefs, id: u64) {
	let root = prefs.root;
	if let Some(src) = doc.state::<PrefsSource>(root).cloned() {
		src.showing(doc, id);
	}
	doc.emit(root, PrefsAction::Showing(id));
	if !prefs.is_open(doc) {
		present(doc, root);
	}
	let search_field = {
		let Some(p) = doc.state_mut::<PrefsInner>(root) else {
			return;
		};
		p.page = Some(id);
		p.listing = false;
		p.edit = None;
		p.query.clear();
		p.search_field
	};
	if let Some(field) = search_field {
		field.set_value(doc, "");
	}
	sync(doc, prefs);
}

/// Closes the page (saving pending edits); no-op while closed. Focus inside
/// it is dropped before [`PrefsModel::closed`] / [`PrefsAction::Closed`] places
/// it.
pub fn close(doc: &mut Document, prefs: Prefs) {
	let root = prefs.root;
	let Some(p) = doc.state_mut::<PrefsInner>(root) else {
		return;
	};
	if p.page.take().is_none() {
		return;
	}
	p.listing = false;
	p.edit = None;
	doc.retire_top_layer(root);
	if doc.focused_within(root).is_some() {
		doc.blur();
	}
	flush(doc, prefs);
	sync(doc, prefs);
	if let Some(src) = doc.state::<PrefsSource>(root).cloned() {
		src.closed(doc);
	}
	doc.emit(root, PrefsAction::Closed);
}

/// Esc while the page shows (the app's key handler calls it): goes
/// [`back`]; `false` while closed.
pub fn escape(doc: &mut Document, prefs: Prefs) -> bool {
	if !prefs.is_open(doc) {
		return false;
	}
	back(doc, prefs);
	true
}

/// Switches a sheet's stacked presentation (a phone).
///
/// The pages show as a list, each page pushed over it with a back button.
/// The app's shell calls it as its width crosses the phone breakpoint. Sheet
/// form only (no-op for [`Form::Page`]); applied by the next [`sync`].
pub fn set_stacked(doc: &mut Document, prefs: Prefs, on: bool) {
	if let Some(p) = doc.state_mut::<PrefsInner>(prefs.root)
		&& p.form == Form::Sheet
		&& p.stacked != on
	{
		p.stacked = on;
		p.edit = None;
		// Rows build differently stacked (text rows push an editor, wide
		// choices become menus).
		p.rev += 1;
	}
}

/// Gives a sheet room for its pages as a labeled column (a desktop settings
/// window), or takes it back (the icon strip).
///
/// The app calls it as the box it gives the sheet crosses its own
/// breakpoint. Sheet form only (no-op for [`Form::Page`]); a stacked sheet
/// stays stacked; applied by the next [`sync`].
pub fn set_wide(doc: &mut Document, prefs: Prefs, on: bool) {
	if let Some(p) = doc.state_mut::<PrefsInner>(prefs.root)
		&& p.form == Form::Sheet
		&& p.wide != on
	{
		p.wide = on;
		// The nav's rows, a page's header and its text rows build
		// differently.
		p.rev += 1;
	}
}

/// What Back says on a stacked sheet's list: where closing returns to (the
/// tab the phone came from). Applied by the next [`sync`].
pub fn set_exit(doc: &mut Document, prefs: Prefs, label: &str) {
	if let Some(p) = doc.state_mut::<PrefsInner>(prefs.root) {
		label.clone_into(&mut p.exit);
	}
}

/// Opens `page` from a stacked sheet's search results at the section whose
/// `data-q` is `section`: the page pushes in scrolled to it, and its rows
/// matching the query flash once.
pub fn show_at<P: Page>(doc: &mut Document, prefs: Prefs, page: P, section: &str) {
	let Some(id) = page_id_of(doc, prefs.root, &page) else {
		return;
	};
	show_at_id(doc, prefs, id, section);
}

/// Opens page `id` from a stacked sheet's search results at `section`.
fn show_at_id(doc: &mut Document, prefs: Prefs, id: u64, section: &str) {
	if let Some(p) = doc.state_mut::<PrefsInner>(prefs.root) {
		let terms = terms(&p.query);
		p.land = Some(Land { section: section.to_owned(), terms });
	}
	show_id(doc, prefs, id);
}

/// Opens the stack at its page list, or goes back to it.
///
/// The open page (else the first that can open) stays selected underneath;
/// a search clears; syncs. The app's phone shell calls it to open settings.
pub fn list(doc: &mut Document, prefs: Prefs) {
	let root = prefs.root;
	if !prefs.is_open(doc) {
		let Some(first) = pages(doc, root).into_iter().next() else {
			return;
		};
		if let Some(src) = doc.state::<PrefsSource>(root).cloned() {
			src.showing(doc, first.id);
		}
		doc.emit(root, PrefsAction::Showing(first.id));
		present(doc, root);
		if let Some(p) = doc.state_mut::<PrefsInner>(root) {
			p.page = Some(first.id);
		}
	}
	let search_field = {
		let Some(p) = doc.state_mut::<PrefsInner>(root) else {
			return;
		};
		p.listing = true;
		p.edit = None;
		p.query.clear();
		p.search_field
	};
	if let Some(field) = search_field {
		field.set_value(doc, "");
	}
	sync(doc, prefs);
}

/// The back button (and Esc, [`escape`]): goes back one level.
///
/// A search clears first; stacked on a page, an editor or the app's level
/// inside it goes back to the page, else the page back to the list; otherwise
/// closes. No-op while closed.
pub fn back(doc: &mut Document, prefs: Prefs) {
	let root = prefs.root;
	let (open, has_query, stacked_page, had_edit) = {
		let Some(p) = doc.state_mut::<PrefsInner>(root) else {
			return;
		};
		(
			p.page.is_some(),
			!p.query.is_empty(),
			p.stacked && !p.listing,
			if p.stacked && !p.listing && p.query.is_empty() {
				p.edit.take().is_some()
			} else {
				false
			},
		)
	};
	if !open {
		return;
	}
	if has_query {
		set_query(doc, prefs, "");
	} else if stacked_page {
		if had_edit {
			flush(doc, prefs);
		} else if doc
			.state::<PrefsSource>(root)
			.and_then(|s| s.subpage())
			.is_some()
		{
			if let Some(src) = doc.state::<PrefsSource>(root).cloned() {
				src.leave_subpage(doc);
			}
			doc.emit(root, PrefsAction::LeaveSubpage);
		} else if let Some(p) = doc.state_mut::<PrefsInner>(root) {
			p.listing = true;
		}
		sync(doc, prefs);
	} else {
		close(doc, prefs);
	}
}

/// Whether a stacked sheet shows a level pushed inside its page: an editor
/// or the app's [`PrefsModel::subpage`] (the phone shell's edge swipe goes
/// back from it as from a page).
pub fn deep(doc: &Document, prefs: Prefs) -> bool {
	level(doc, prefs.root).is_some()
}

/// The level inside the open page a stacked sheet shows, by its title: an
/// editor, else the app's [`PrefsModel::subpage`]; `None` at the page.
fn level(doc: &Document, root: NodeId) -> Option<String> {
	let p = doc.state::<PrefsInner>(root)?;
	if !p.stacked || p.listing || !p.query.is_empty() || p.page.is_none() {
		return None;
	}
	match &p.edit {
		Some(e) => Some(e.label.clone()),
		None => doc.state::<PrefsSource>(root).and_then(|s| s.subpage()),
	}
}

/// Focuses what the sheet shows, never the search field unless results show.
///
/// A stacked sheet's first row on the list, its back button on a page (the
/// app's phone shell opens settings so: focus in a search field would raise
/// the software keyboard). No-op while closed.
pub fn focus(doc: &mut Document, prefs: Prefs) {
	if prefs.is_open(doc) {
		refocus(doc, prefs.root);
	}
}

/// Focuses the search field (⌘F); `false` without one or while closed.
pub fn focus_search(doc: &mut Document, prefs: Prefs) -> bool {
	let Some(p) = doc.state::<PrefsInner>(prefs.root) else {
		return false;
	};
	let Some(input) = p.search.filter(|_| p.page.is_some()) else {
		return false;
	};
	doc.focus(input);
	true
}

/// Searches for `query` (automation types it; the field calls this). Shows
/// the results now unless the host syncs ([`PrefsPolicy::host_syncs_query`]).
pub fn set_query(doc: &mut Document, prefs: Prefs, query: &str) {
	let root = prefs.root;
	let search_field = {
		let Some(p) = doc.state_mut::<PrefsInner>(root) else {
			return;
		};
		query.trim().clone_into(&mut p.query);
		p.search_field
	};
	if let Some(field) = search_field
		&& doc.input_value(field.input) != query
	{
		field.set_value(doc, query);
	}
	doc.emit(root, PrefsAction::Query(query.trim().to_owned()));
	if !doc
		.context::<PrefsPolicy>(root)
		.is_some_and(|p| p.host_syncs_query)
	{
		sync(doc, prefs);
	}
}

/// Shows or hides the page, applies a stacked sheet's face and rebuilds the
/// page when its structure changed.
pub fn sync(doc: &mut Document, prefs: Prefs) {
	let root = prefs.root;
	// A host can provide the policy and open the sheet in the same turn,
	// before the subscribed render runs. Build the right layout the first time.
	apply_policy(doc, root);
	let Some(page) = doc.state::<PrefsInner>(root).and_then(|p| p.page) else {
		// Just closed: `leaving` marks the root for a host that fades its
		// sheet out (it must keep the sheet's box itself; unstyled, the
		// page is simply gone).
		if doc.has_class(root, "on") {
			doc.remove_class(root, "on");
			// The retired layer keeps its paint order, not its keys or
			// focus. Reopening cancels this completion with the exit.
			doc.exit_then(root, stencil_ui::ExitTransition::class("leaving"), move |doc| {
				doc.hide_top_layer(root);
			});
		}
		if let Some(p) = doc.state_mut::<PrefsInner>(root) {
			p.shown = None;
		}
		// Reopened, the plate lands on the open page rather than gliding
		// there from the last one.
		place_plate(doc, root, None);
		return;
	};
	doc.add_class(root, "on");
	localize(doc, root);
	let moved = face(doc, root, page);
	rebuild(doc, root, page);
	// The list, a page or the results took the sheet: focus left on what
	// just hid moves to what shows (the search field keeps it while shown).
	let Some((search, face)) = doc.state::<PrefsInner>(root).map(|p| (p.search, p.face)) else {
		return;
	};
	let kept = doc
		.focused_within(root)
		.map(|f| Some(f) == search && face != Some(Face::Page));
	if moved && kept == Some(false) {
		refocus(doc, root);
	}
}

/// Applies a stacked sheet's face: the root's `stack`, `listing` and
/// `searching` classes, and the header naming a pushed page (else the
/// sheet's title). `true` when the face changed since the last [`sync`].
fn face(doc: &mut Document, root: NodeId, page_id: u64) -> bool {
	let page_title = pages(doc, root)
		.into_iter()
		.find(|m| m.id == page_id)
		.map(|m| m.title)
		.unwrap_or_default();
	let level = level(doc, root);
	let Some(p) = doc.state_mut::<PrefsInner>(root) else {
		return false;
	};
	let face = p.stacked.then_some(if !p.query.is_empty() {
		Face::Search
	} else if p.listing {
		Face::List
	} else {
		Face::Page
	});
	let moved = std::mem::replace(&mut p.face, face) != face;
	let (sheet, exit) = (p.title.clone(), p.exit.clone());
	// The header names what shows; Back names where it goes.
	let (title, to) = match (face, level) {
		(Some(Face::Page), Some(level)) => (Cow::Owned(level), page_title),
		(Some(Face::Page), None) => (page_title, sheet),
		(Some(Face::Search), _) => (sheet.clone(), sheet),
		_ => (sheet, Cow::Owned(exit)),
	};
	let wide = p.wide && !p.stacked;
	let (name, label, back, groups) = (p.name, p.back_label, p.back, p.groups);
	doc.toggle_class(root, "stack", face.is_some());
	doc.toggle_class(root, "listing", face == Some(Face::List));
	doc.toggle_class(root, "searching", face == Some(Face::Search));
	if doc.has_class(root, "wide") != wide {
		doc.toggle_class(root, "wide", wide);
		let orientation = if wide { "vertical" } else { "horizontal" };
		doc.set_attr(groups, "aria-orientation", orientation);
	}
	doc.set_text(name, &title);
	if face.is_some() {
		doc.set_text(label, &to);
		if let Some(back) = back {
			let named = if to.is_empty() {
				stencil_i18n::tr!("navigation.back")
			} else {
				Cow::Owned(stencil_i18n::tr!("prefs.back_to", title = to))
			};
			doc.set_attr(back, "aria-label", named);
		}
	}
	moved
}

/// Rebuilds the open `page` (or the search results) when the structure
/// changed, keeping scroll and focus on the same page.
fn rebuild(doc: &mut Document, root: NodeId, page: u64) {
	let src = doc.state::<PrefsSource>(root).cloned();
	let key = src.as_ref().map(|s| s.key(doc, Prefs { root }));
	let level = level(doc, root);
	let (searching, rev, same_page, was, unchanged) = {
		let Some(p) = doc.state::<PrefsInner>(root) else {
			return;
		};
		let searching = !p.query.is_empty();
		let rev = p.rev;
		let unchanged = p.shown.as_ref().is_some_and(|s| {
			s.page == page
				&& s.searching == searching
				&& s.rev == rev
				&& s.level == level
				&& key.as_ref().is_some_and(|k| s.key.eq_key(k.as_ref()))
		});
		let same_page = p
			.shown
			.as_ref()
			.is_some_and(|s| s.page == page && s.searching == searching);
		let was = p.shown.as_ref().and_then(|s| s.level.clone());
		(searching, rev, same_page, was, unchanged)
	};
	if unchanged {
		if searching {
			show_matches(doc, root);
		}
		return;
	}
	// A level pushed inside the page (an editor, the app's own) starts at
	// its top, and the page under it comes back where it was.
	let (pushed, popped) = if same_page {
		(level.is_some() && was != level, was.is_some() && level.is_none())
	} else {
		(false, false)
	};
	let same = same_page && was == level;
	let Some((scroll, doc_node)) = doc.state::<PrefsInner>(root).map(|p| (p.scroll, p.doc)) else {
		return;
	};
	let focused = doc.focused_within(root);
	let spot = same.then(|| spot(doc, doc_node)).flatten();
	let at = doc.node(scroll).scroll[1];
	let top = if pushed {
		if was.is_none()
			&& let Some(p) = doc.state_mut::<PrefsInner>(root)
		{
			p.under = at;
		}
		0.0
	} else if popped {
		doc.state::<PrefsInner>(root).map_or(0.0, |p| p.under)
	} else if same_page {
		at
	} else {
		0.0
	};
	if let Some(src) = &src {
		src.clearing(doc);
	}
	doc.emit(root, PrefsAction::Clearing);
	nav(doc, root, (!searching).then_some(page));
	// The replacement is built below in this frame: drop the old page's
	// storage over the following frames instead of inside this one.
	for child in doc.children(doc_node).to_vec() {
		doc.discard(child);
	}
	doc.toggle_class(doc_node, "arrive", !same_page);
	doc.toggle_class(doc_node, "pf-push", pushed);
	doc.toggle_class(doc_node, "pf-pop", popped);
	let editing = doc
		.state::<PrefsInner>(root)
		.is_some_and(|p| p.edit.is_some())
		&& level.is_some();
	if searching {
		results(doc, root);
	} else if editing {
		if let Some(p) = doc.state_mut::<PrefsInner>(root) {
			p.found = None;
		}
		editor(doc, root);
	} else {
		if let Some(p) = doc.state_mut::<PrefsInner>(root) {
			p.found = None;
		}
		header(doc, root, page);
		let off = doc.create(Tag::Div);
		build_off(doc, root, page, off);
		for child in doc.children(off).to_vec() {
			doc.append(doc_node, child);
		}
		// Empty by now: nothing for `discard` to spread.
		doc.remove(off);
	}
	// Publish the completed build before scrolling: a geometry request can
	// run the pending context render, which must see this page as current.
	let key = src.as_ref().map(|s| s.key(doc, Prefs { root }));
	let land = if let Some(p) = doc.state_mut::<PrefsInner>(root) {
		if let Some(key) = key {
			p.shown = Some(Shown { page, key, searching, rev, level });
		}
		if !searching { p.land.take() } else { None }
	} else {
		None
	};
	doc.scroll_to(scroll, 0.0, top, ScrollBehavior::Instant);
	reveal_tab(doc, root);
	if let Some(land) = land {
		land_on(doc, root, &land);
	}
	// Rows kept across pages keep their focus too: it follows the open page.
	let groups = doc.state::<PrefsInner>(root).map(|p| p.groups);
	if focused.is_some_and(|f| !doc.contains(f) || groups.is_some_and(|g| within(doc, f, g))) {
		match spot {
			Some(spot) => restore(doc, root, &spot),
			None => refocus(doc, root),
		}
	}
}

/// Brings the open page's icon into view in a sheet's strip, which a host
/// may let scroll sideways when it is too narrow for every page. The
/// stacked list keeps its own offset.
fn reveal_tab(doc: &mut Document, root: NodeId) {
	let Some(groups) = doc
		.state::<PrefsInner>(root)
		.filter(|p| p.form == Form::Sheet && !p.stacked)
		.map(|p| p.groups)
	else {
		return;
	};
	let on = nav_rows(doc, groups)
		.into_iter()
		.find(|&n| doc.has_class(n, "on"));
	if let Some(on) = on {
		doc.scroll_into_view(on, ScrollBlock::Nearest);
	}
}

/// The nav's page rows in order
/// (`.pf-groups > .pf-group > .pf-items > .nav-row`).
fn nav_rows(doc: &Document, groups: NodeId) -> Vec<NodeId> {
	doc.children(groups)
		.iter()
		.filter_map(|&g| doc.children(g).last().copied())
		.flat_map(|items| doc.children(items).to_vec())
		.collect()
}

/// How long a landed-on row's flash lasts (ms; `pfFlash` in `prefs.css`).
const FLASH_MS: f64 = 700.0;

/// Scrolls a page opened from search to the section `land` names and
/// flashes its rows matching the query (all of them when its title
/// matched).
fn land_on(doc: &mut Document, root: NodeId, land: &Land) {
	let Some(doc_node) = doc.state::<PrefsInner>(root).map(|p| p.doc) else {
		return;
	};
	let Some(sec) = doc
		.query_all_in(doc_node, ".pf-sec")
		.unwrap_or_default()
		.into_iter()
		.find(|&s| search_text(doc, s) == land.section)
	else {
		return;
	};
	doc.scroll_into_view(sec, ScrollBlock::Start);
	let whole = matches(&land.section, &land.terms);
	let rows: Vec<NodeId> = doc
		.children(sec)
		.iter()
		.copied()
		.filter(|&n| doc.has_class(n, "pf-rows"))
		.flat_map(|rows| doc.children(rows).to_vec())
		.filter(|&r| {
			doc.has_class(r, "pf-row") && (whole || matches(&search_text(doc, r), &land.terms))
		})
		.collect();
	for &row in &rows {
		doc.add_class(row, "pf-flash");
	}
	doc.after_for(doc_node, FLASH_MS, move |doc| {
		for &row in &rows {
			if doc.contains(row) {
				doc.remove_class(row, "pf-flash");
			}
		}
	});
}

/// Puts focus back into the page after a rebuild dropped the focused
/// control: on the open page's nav row, else the search field. A stacked
/// sheet focuses what shows: the first nav row on the list, the search
/// field over results, the back button on a page.
fn refocus(doc: &mut Document, root: NodeId) {
	let Some((groups, search, back, face)) = doc
		.state::<PrefsInner>(root)
		.map(|p| (p.groups, p.search, p.back, p.face))
	else {
		return;
	};
	let rows = nav_rows(doc, groups);
	let target = match face {
		None => rows
			.into_iter()
			.find(|&n| doc.has_class(n, "on"))
			.or(search),
		Some(Face::List) => rows.into_iter().find(|&n| !doc.has_class(n, "off")),
		Some(Face::Search) => search,
		Some(Face::Page) => back,
	};
	if let Some(target) = target {
		doc.focus(target);
	}
}

// --------------------------------------------------------------- keyboard

/// Whether `n` is a stop that takes focus itself (a row, a list item, a
/// search result heading); other stops are blocks focus enters.
fn holds(doc: &Document, n: NodeId) -> bool {
	doc.has_class(n, "pf-row") || doc.has_class(n, "pf-item") || doc.has_class(n, "pf-part-h")
}

/// The document's stops in order (see the module docs): rows, list items
/// with controls, search result headings, and the other children of a
/// section's rows that hold controls. Unrendered ones are left out.
///
/// A search result section far from view has no boxes inside: its rows
/// count unless the search hid them (landing on one lays it out), its
/// other stops only once it is laid out.
fn stops(doc: &mut Document, doc_node: NodeId) -> Vec<NodeId> {
	/// `skipped`: under an element whose contents skip layout.
	fn walk(doc: &mut Document, node: NodeId, rows: bool, skipped: bool, out: &mut Vec<NodeId>) {
		for n in doc.children(node).to_vec() {
			if doc.node(n).tag().is_none() {
				continue;
			}
			let shown = if skipped {
				doc.attr(n, "hidden").is_none()
			} else {
				let r = doc.rect(n).raw();
				r.w > 0.0 || r.h > 0.0
			};
			if !shown {
				continue;
			}
			if doc.has_class(n, "pf-row") || doc.has_class(n, "pf-part-h") {
				out.push(n);
			} else if doc.has_class(n, "pf-item") || (rows && !doc.has_class(n, "pf-list")) {
				if !skipped && !doc.tab_stops(n).is_empty() {
					out.push(n);
				}
			} else {
				let rows = doc.has_class(n, "pf-rows");
				let skipped = skipped || doc.skips_contents(n);
				walk(doc, n, rows, skipped, out);
			}
		}
	}
	let mut out = Vec::new();
	walk(doc, doc_node, false, false, &mut out);
	out
}

/// The index of the stop `node` is (or is in).
fn stop_of(doc: &Document, stops: &[NodeId], node: NodeId) -> Option<usize> {
	stops
		.iter()
		.position(|&s| s == node || doc.ancestors(node).any(|a| a == s))
}

/// Moves focus to a stop (see [`landing`]) and scrolls it into view.
fn land(doc: &mut Document, stop: NodeId) {
	if let Some(target) = landing(doc, stop) {
		focus::focus_doc(doc, target);
	}
}

/// Where focus goes when it moves to a stop. A row takes focus itself (it
/// is made focusable first); any other stop passes it to its first control.
fn landing(doc: &mut Document, stop: NodeId) -> Option<NodeId> {
	if holds(doc, stop) {
		if doc.attr(stop, "tabindex").is_none() {
			doc.set_attr(stop, "tabindex", "-1");
		}
		return Some(stop);
	}
	doc.tab_stops(stop).first().copied()
}

/// Focuses the document's stop `index` (clamped); `false` when it has none.
fn land_at(doc: &mut Document, root: NodeId, index: usize) -> bool {
	let Some(doc_node) = doc.state::<PrefsInner>(root).map(|p| p.doc) else {
		return false;
	};
	let stops = stops(doc, doc_node);
	let Some(&stop) = stops.get(index.min(stops.len().saturating_sub(1))) else {
		return false;
	};
	land(doc, stop);
	true
}

/// Where focus is in the document, to put it back after a rebuild of the
/// same page: its stop's search text and index, and the control within it.
struct Spot {
	/// The stop's `data-q` (its label and hint), empty for blocks.
	q:     String,
	/// The stop's index.
	stop:  usize,
	/// The focused control's index among the stop's, `None` on the stop.
	inner: Option<usize>,
}

/// Where focus is in `doc_node`, if it is there.
fn spot(doc: &mut Document, doc_node: NodeId) -> Option<Spot> {
	let focused = doc.focused_within(doc_node)?;
	let stops = stops(doc, doc_node);
	let stop = stop_of(doc, &stops, focused)?;
	let inner = (stops[stop] != focused)
		.then(|| {
			doc.tab_stops(stops[stop])
				.iter()
				.position(|&n| n == focused)
		})
		.flatten();
	Some(Spot { q: search_text(doc, stops[stop]), stop, inner })
}

/// Puts focus back where `spot` was after a rebuild: the stop with the same
/// search text (else at the same index), the same control within it.
fn restore(doc: &mut Document, root: NodeId, spot: &Spot) {
	let Some(doc_node) = doc.state::<PrefsInner>(root).map(|p| p.doc) else {
		return;
	};
	let stops = stops(doc, doc_node);
	let same = (!spot.q.is_empty())
		.then(|| stops.iter().position(|&s| search_text(doc, s) == spot.q))
		.flatten();
	let Some(&stop) = same
		.or_else(|| stops.len().checked_sub(1).map(|last| spot.stop.min(last)))
		.and_then(|i| stops.get(i))
	else {
		refocus(doc, root);
		return;
	};
	let control = spot
		.inner
		.and_then(|i| doc.tab_stops(stop).get(i).copied())
		.or_else(|| landing(doc, stop));
	// Without scrolling: the rebuild kept the page's scroll, and the reader
	// may have scrolled the control out of view since it took focus.
	// Nor does it select a text field's value, as `focus_doc` would: the
	// next keystroke edits the value instead of replacing it.
	if let Some(control) = control {
		doc.focus(control);
	}
}

/// The first descendant of `root` with `class`.
fn find(doc: &Document, root: NodeId, class: &str) -> Option<NodeId> {
	doc.children(root).iter().find_map(|&n| {
		if doc.has_class(n, class) {
			Some(n)
		} else {
			find(doc, n, class)
		}
	})
}

/// The switch `row` is about, which a tap or ⏎ on the row flips: not one
/// beside another control ([`switch_input`]).
fn row_switch(doc: &Document, row: NodeId) -> Option<NodeId> {
	find(doc, row, "pf-sw").filter(|&sw| !doc.has_class(sw, "beside"))
}

/// ⏎ / Space on stop `stop`: flips its switch, chooses its segmented
/// control's next option, records its shortcut, presses its only button
/// (a popup choice, an action), else moves focus to its first control. A
/// dimmed (`.off`) row does nothing.
fn activate(doc: &mut Document, stop: NodeId) {
	if doc.has_class(stop, "off") {
		return;
	}
	let click = if let Some(sw) = row_switch(doc, stop) {
		Some(sw)
	} else if let Some(seg) = find(doc, stop, "pf-seg") {
		let options: Vec<NodeId> = doc
			.children(seg)
			.iter()
			.copied()
			.filter(|&o| !doc.has_class(o, "mthumb"))
			.collect();
		let at = options.iter().position(|&o| doc.has_class(o, "on"));
		at.map_or_else(|| options.first(), |i| options.get((i + 1) % options.len()))
			.copied()
	} else {
		find(doc, stop, "pf-add")
	};
	let controls = doc.tab_stops(stop);
	// A plain button; a group's one Tab stop (a radio, a tab) is entered.
	let only = match controls[..] {
		[button]
			if doc.node(button).tag() == Some(Tag::Button) && doc.attr(button, "role").is_none() =>
		{
			Some(button)
		},
		_ => None,
	};
	match click.or(only) {
		Some(node) => {
			doc.click(node);
		},
		None => {
			if let Some(&first) = controls.first() {
				focus::focus_doc(doc, first);
			}
		},
	}
}

/// Opens the page `step` away from the open one in nav order (wrapping)
/// and focuses its first stop.
fn turn(doc: &mut Document, root: NodeId, step: isize) {
	let pages = pages(doc, root);
	let current = doc.state::<PrefsInner>(root).and_then(|p| p.page);
	let Some(at) = current.and_then(|id| pages.iter().position(|q| q.id == id)) else {
		return;
	};
	let n = pages.len().cast_signed();
	let next = (at.cast_signed() + step).rem_euclid(n).cast_unsigned();
	show_id(doc, Prefs { root }, pages[next].id);
	if !land_at(doc, root, 0) {
		refocus(doc, root);
	}
}

/// The stop `PgUp` (`back`) or `PgDn` moves to from stop `at`: the first stop
/// of the previous section (of this one when `at` is inside it) or the next.
fn section_step(doc: &Document, stops: &[NodeId], at: usize, back: bool) -> usize {
	let sec = |i: usize| doc.closest(stops[i], ".pf-sec");
	let first_of = |i: usize| {
		let s = sec(i);
		(0..=i)
			.rev()
			.take_while(|&j| sec(j) == s)
			.last()
			.unwrap_or(i)
	};
	if back {
		let start = first_of(at);
		if start < at || start == 0 {
			start
		} else {
			first_of(start - 1)
		}
	} else {
		let s = sec(at);
		(at + 1..stops.len())
			.find(|&j| sec(j) != s)
			.unwrap_or(stops.len() - 1)
	}
}

/// Roving arrow/Home/End navigation inside `r.groups` (`role="tablist"`).
fn nav_key(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let m = ev.mods;
	if m.primary || m.secondary || m.alt {
		return;
	}
	let Some(groups) = doc.state::<PrefsInner>(root).map(|p| p.groups) else {
		return;
	};
	let mut items = Vec::new();
	let mut stack: Vec<NodeId> = doc.children(groups).iter().rev().copied().collect();
	while let Some(n) = stack.pop() {
		let is_tab = doc
			.attr(n, "role")
			.and_then(|v| v.text().map(|t| t == "tab"))
			.unwrap_or(false);
		if is_tab {
			if doc.attr(n, "disabled").is_none() && !doc.has_class(n, "off") {
				items.push(n);
			}
			continue;
		}
		let children: Vec<NodeId> = doc.children(n).iter().rev().copied().collect();
		stack.extend(children);
	}
	let Some(at) = doc
		.focused()
		.and_then(|f| items.iter().position(|&n| n == f))
	else {
		return;
	};
	let vertical = doc
		.attr(groups, "aria-orientation")
		.and_then(|v| v.text().map(|t| t == "vertical"))
		.unwrap_or(false);
	let next = match ev.key {
		Some(Key::Left) if !vertical => at.checked_sub(1),
		Some(Key::Right) if !vertical => Some(at + 1).filter(|&n| n < items.len()),
		Some(Key::Up) if vertical => at.checked_sub(1),
		Some(Key::Down) if vertical => Some(at + 1).filter(|&n| n < items.len()),
		Some(Key::Home) if !items.is_empty() => Some(0),
		Some(Key::End) if !items.is_empty() => Some(items.len() - 1),
		_ => None,
	};
	let Some(next) = next else {
		return;
	};
	ev.prevent();
	ev.stop();
	let target = items[next];
	focus::focus_doc(doc, target);
	if let Some(id) = doc.state::<NavPage>(target).map(|n| n.0) {
		show_id(doc, Prefs { root }, id);
	}
	focus::rove(doc, groups);
}

/// The page's keys (see the module docs), after its controls' own.
fn page_key(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let m = ev.mods;
	if m.primary || m.secondary || m.alt {
		return;
	}
	let Some(key) = ev.key else {
		return;
	};
	let Some((doc_node, groups, search, searching)) = doc
		.state::<PrefsInner>(root)
		.map(|p| (p.doc, p.groups, p.search, !p.query.is_empty()))
	else {
		return;
	};
	let Some(focused) = doc.focused() else {
		return;
	};
	// Typing in the search field (or the nav) stands on no stop: no walk
	// over every result.
	let stops = if within(doc, focused, doc_node) {
		stops(doc, doc_node)
	} else {
		Vec::new()
	};
	let at = stop_of(doc, &stops, focused);
	let on_stop = at.is_some_and(|i| stops[i] == focused);
	let in_nav = within(doc, focused, groups);
	let tag = doc.node(focused).tag();
	let text = tag == Some(Tag::Input) || tag == Some(Tag::Textarea);
	// Multi-line text keeps its arrows.
	let lines = tag == Some(Tag::Textarea) || doc.edit_context(focused).is_some();
	match key {
		Key::Up | Key::Down if !lines => {
			let down = key == Key::Down;
			match at {
				Some(0) if !down => {
					// The search field, else the open page's tab.
					if let Some(back) = search.or_else(|| find(doc, groups, "on")) {
						focus::focus_doc(doc, back);
					}
				},
				Some(i) => {
					let next = if down {
						(i + 1).min(stops.len() - 1)
					} else {
						i - 1
					};
					land(doc, stops[next]);
				},
				None if down && in_nav => {
					land_at(doc, root, 0);
				},
				None => return,
			}
		},
		Key::Left | Key::Right if on_stop && !searching => {
			turn(doc, root, if key == Key::Left { -1 } else { 1 });
		},
		Key::Home | Key::End if on_stop => {
			let i = if key == Key::Home { 0 } else { stops.len() - 1 };
			land(doc, stops[i]);
		},
		Key::PageUp | Key::PageDown if at.is_some() && !text => {
			let i = section_step(doc, &stops, at.unwrap_or(0), key == Key::PageUp);
			land(doc, stops[i]);
		},
		Key::Enter | Key::Space if on_stop && !doc.has_class(focused, "pf-part-h") => {
			activate(doc, focused);
		},
		Key::Escape => match at {
			Some(i) if !on_stop => land(doc, stops[i]),
			_ => {
				escape(doc, Prefs { root });
				// A cleared search leaves focus in its field, as a web settings
				// page does.
				if searching {
					focus_search(doc, Prefs { root });
				}
			},
		},
		Key::Char(c) if on_stop && !c.is_control() => {
			let Some(input) = search else {
				return;
			};
			let query = format!("{}{c}", doc.input_value(input));
			set_query(doc, Prefs { root }, &query);
			doc.focus(input);
			let end = doc.input_value(input).len();
			doc.select_input_range(input, end, end);
		},
		_ => return,
	}
	ev.prevent();
	ev.stop();
}

/// Highlights `page` in the nav, rebuilding its groups when they changed.
/// Rows that stay keep their state, so the inks of both rows ease while the
/// plate travels.
fn nav(doc: &mut Document, root: NodeId, page: Option<u64>) {
	let Some(src) = doc.state::<PrefsSource>(root).cloned() else {
		return;
	};
	let groups = src.groups();
	let Some((into, sheet, wide, same)) = doc.state_mut::<PrefsInner>(root).map(|p| {
		let wide = p.wide && !p.stacked;
		// The app adds to a stacked list's rows as they are built.
		let same = !p.stacked
			&& p
				.nav_built
				.as_ref()
				.is_some_and(|(built, was_wide)| *was_wide == wide && *built == groups);
		if !same {
			p.nav_built = (!p.stacked).then(|| (groups.clone(), wide));
		}
		(p.groups, p.form == Form::Sheet, wide, same)
	}) else {
		return;
	};
	if same {
		let pages = groups.iter().flat_map(|g| &g.pages);
		for (row, meta) in nav_rows(doc, into).into_iter().zip(pages) {
			let on = Some(meta.id) == page;
			doc.toggle_class(row, "on", on);
			doc.set_attr(row, "aria-selected", on.to_string());
		}
	} else {
		build_nav(doc, root, &src, groups, page);
	}
	// The strip underlines its open tab and the stacked list marks none.
	let on = (!sheet || wide).then(|| find(doc, into, "on")).flatten();
	place_plate(doc, root, on);
	focus::rove(doc, into);
}

/// Builds the nav's `groups` anew with `page` highlighted.
fn build_nav(
	doc: &mut Document,
	root: NodeId,
	src: &PrefsSource,
	groups: Vec<Group<PageMeta>>,
	page: Option<u64>,
) {
	let Some((into, sheet, stacked, wide, nav_gen)) = doc.state_mut::<PrefsInner>(root).map(|p| {
		p.nav_gen += 1;
		(p.groups, p.form == Form::Sheet, p.stacked, p.wide && !p.stacked, p.nav_gen)
	}) else {
		return;
	};
	let entries: Vec<(NodeId, (u64, usize), Group<PageMeta>)> = groups
		.into_iter()
		.enumerate()
		.map(|(i, group)| (into, (nav_gen, i), group))
		.collect();
	doc.reconcile_children(
		into,
		entries,
		|doc, parent, _key, group| {
			let r_root = doc.create(Tag::Div);
			doc.append(parent, r_root);
			let mut head = NodeId::default();
			let mut items = NodeId::default();
			ui!(patch doc, r_root =>
				<div class="nav-group pf-group">
					<div ref={&mut head} class="nav-head"/>
					<div ref={&mut items} class="pf-items"/>
				</div>
			);
			doc.append_text(head, &group.label);
			if let Some(meta) = &group.meta {
				let span = doc.create(Tag::Span);
				doc.add_class(span, "n");
				doc.append(head, span);
				doc.set_text(span, meta);
			}
			let enabled = group.off.is_none();
			let mut built = Vec::new();
			for p in &group.pages {
				let pid = p.id;
				let row = doc.create(Tag::Button);
				doc.append(items, row);
				ui!(patch doc, row =>
					<button class="nav-row" class:on={Some(pid) == page} class:off={!enabled}
						title={group.off.clone().unwrap_or_default()} role="tab"
						aria-selected={(Some(pid) == page).to_string()}/>
				);
				if enabled {
					doc.set_state(row, NavPage(pid));
				}
				doc.on_event(row, EventKind::Click, move |doc, _| {
					if enabled {
						show_id(doc, Prefs { root }, pid);
					}
				});
				IconHandle::mount(p.icon, doc, row);
				if sheet {
					let txt_root = doc.create(Tag::Span);
					doc.append(row, txt_root);
					let mut lbl = NodeId::default();
					let mut sub = NodeId::default();
					ui!(patch doc, txt_root =>
						<span class="pf-txt"><span ref={&mut lbl} class="lbl"/><span ref={&mut sub} class="pf-sub"/></span>
					);
					doc.set_text(lbl, &p.title);
					doc.set_text(sub, &p.headline);
					let chev = doc.create(Tag::Span);
					doc.add_class(chev, "pf-chev");
					doc.set_attr(chev, "aria-hidden", "true");
					doc.append(row, chev);
					IconHandle::mount(Icon::ChevR, doc, chev);
					// The sheet's strip shows icons only: the title is the tooltip
					// (stacked, the list spells out the title and headline; wide,
					// the column shows the title).
					if wide {
						doc.set_attr(row, "title", p.headline.clone());
					} else {
						let title = match &group.off {
							None => p.title.clone(),
							Some(why) => Cow::Owned(stencil_i18n::tr!(
								"prefs.disabled_page",
								title = p.title.as_ref(),
								reason = why.as_ref()
							)),
						};
						doc.set_attr(row, "title", title);
					}
					doc.set_attr(row, "aria-label", p.title.clone());
				} else {
					let lbl = doc.create(Tag::Span);
					doc.add_class(lbl, "lbl");
					doc.append(row, lbl);
					doc.set_text(lbl, &p.title);
				}
				built.push((pid, row));
			}
			if stacked {
				for (pid, row) in built {
					src.nav_row(doc, pid, row);
				}
				src.nav_group(doc, &group.label, items);
			}
			r_root
		},
		|_, _, _, _| {},
	);
}

/// Glides the nav's plate (`.pf-plate`, the open page's card) to `row` on
/// the snappy spring, turning mid-flight from where it shows; a rebuilt row
/// in the same place keeps it still. `None` releases it (hidden, the row
/// wears its own card), so the next placement lands without travel.
///
/// macOS 27's own sidebars move their selection in one frame; this follows
/// its segmented controls and tab bars, whose selection travels.
fn place_plate(doc: &mut Document, root: NodeId, row: Option<NodeId>) {
	let Some((groups, plate, wake)) = doc
		.state::<PrefsInner>(root)
		.map(|p| (p.groups, p.plate, p.wake))
	else {
		return;
	};
	doc.toggle_class(groups, "plated", row.is_some());
	doc.glide_to(wake, row, Flip::spring(0.0, 0.0));
	doc.glide_to(plate, row, Flip::spring(500.0, 0.15));
}

/// Keeps the pointer's tint on the row the plate sets off to, and lets the
/// plate's leading edge wipe it away as it passes: `wake`, over that row, is
/// cropped at the edge on the plate's own spring, so the two never overlap
/// and the row is never bare, however far the plate comes from. A page
/// chosen from the keyboard had no tint to keep.
fn wipe(doc: &mut Document, groups: NodeId, wake: NodeId, travel: FlipTravel) -> Option<AnimId> {
	let FlipTravel { from, to, flip, .. } = travel;
	let clicked = find(doc, groups, "on").is_some_and(|row| doc.hovered_within(row).is_some());
	if !clicked || from.y == to.y {
		return None;
	}
	let zoom = doc.node(wake).style().computed.zoom();
	let down = to.y > from.y;
	// Negative while the plate is still short of the row.
	let crop = |plate: Rect| {
		let cut = if down {
			plate.bottom() - to.y
		} else {
			to.bottom() - plate.y
		};
		let cut = Length::Px(cut / zoom);
		let (top, bottom) = if down {
			(cut, Length::ZERO)
		} else {
			(Length::ZERO, cut)
		};
		let clip = InsetRect {
			top,
			right: Length::ZERO,
			bottom,
			left: Length::ZERO,
			radii: InsetRect::SQUARE,
		};
		Keyframe::new().set(Property::ClipPath, Value::from(clip))
	};
	Some(doc.animate(wake, vec![crop(from), crop(to)], flip.timing()))
}

/// Builds `page` ([`PrefsModel::build`]) into `into`, an element off the
/// document no style pass reached yet, for the caller to insert: the
/// elements a page adds there skip the `:has()` search each change in the
/// document costs, and inserting them matches them once.
fn build_off(doc: &mut Document, root: NodeId, page: u64, into: NodeId) {
	if let Some(p) = doc.state_mut::<PrefsInner>(root) {
		p.into = into;
	}
	if let Some(src) = doc.state::<PrefsSource>(root).cloned() {
		src.build(doc, Prefs { root }, page);
	}
	if let Some(p) = doc.state_mut::<PrefsInner>(root) {
		p.into = p.doc;
	}
}

/// The headline and lead; in a wide sheet the page's name alone (its column
/// of pages already says where this is).
fn header(doc: &mut Document, root: NodeId, page_id: u64) {
	let Some((doc_node, wide)) = doc
		.state::<PrefsInner>(root)
		.map(|p| (p.doc, p.wide && !p.stacked))
	else {
		return;
	};
	let Some(page) = pages(doc, root).into_iter().find(|m| m.id == page_id) else {
		return;
	};
	if wide {
		let h_root = doc.create(Tag::Header);
		doc.append(doc_node, h_root);
		let mut title = NodeId::default();
		ui!(patch doc, h_root => <header class="pf-head"><h1 ref={&mut title} class="pf-title"/></header>);
		doc.set_text(title, &page.title);
		return;
	}
	let h_root = doc.create(Tag::Header);
	doc.append(doc_node, h_root);
	let mut title = NodeId::default();
	let mut lead = NodeId::default();
	ui!(patch doc, h_root =>
		<header class="pf-head">
			<h1 ref={&mut title} class="pf-title"/>
			<p ref={&mut lead} class="pf-lead"/>
		</header>
	);
	doc.set_text(title, &page.headline);
	doc.set_text(lead, &page.lead);
}

// ----------------------------------------------------------------- search

/// Builds every page into the document, each under its heading, and shows
/// what matches the query ([`show_matches`]). Each section stands in by
/// [`RESULT_SECTION_PX`] until it comes near the view.
fn results(doc: &mut Document, root: NodeId) {
	let Some(doc_node) = doc.state::<PrefsInner>(root).map(|p| p.doc) else {
		return;
	};
	let head_root = doc.create(Tag::Header);
	doc.append(doc_node, head_root);
	let mut head_eyebrow = NodeId::default();
	let mut head_title = NodeId::default();
	ui!(patch doc, head_root =>
		<header class="pf-head pf-found">
			<div ref={&mut head_eyebrow} class="pf-eyebrow"/>
			<h1 ref={&mut head_title} class="pf-title"/>
		</header>
	);
	for (i, page) in pages(doc, root).into_iter().enumerate() {
		let pid = page.id;
		let r_root = doc.create(Tag::Section);
		doc.append(doc_node, r_root);
		let mut heading = NodeId::default();
		let mut t = NodeId::default();
		let mut body = NodeId::default();
		ui!(patch doc, r_root =>
			<section class="pf-part">
				<button ref={&mut heading} class="pf-part-h" data-i={i.to_string()}>
					<span ref={&mut t} class="t"/>
				</button>
				<div ref={&mut body} class="pf-part-b"/>
			</section>
		);
		let ico = IconHandle::mount(page.icon, doc, heading).root;
		doc.insert_before(heading, ico, Some(t));
		doc.set_text(t, &page.title);
		IconHandle::mount(Icon::ChevR, doc, heading);
		doc.on_event(heading, EventKind::Click, move |doc, _| {
			show_id(doc, Prefs { root }, pid);
		});
		// Off the document while its page builds ([`build_off`]).
		doc.detach(r_root);
		build_off(doc, root, pid, body);
		let stacked = doc.state::<PrefsInner>(root).is_some_and(|p| p.stacked);
		for sec in doc.children(body).to_vec() {
			if !doc.has_class(sec, "pf-sec") {
				continue;
			}
			super::lazy_box(doc, sec, RESULT_SECTION_PX);
			// Stacked, each section says where it lives (`General › Saving`)
			// and goes there: the page pushes in scrolled to it.
			if stacked {
				let q = search_text(doc, sec);
				let name = doc
					.children(sec)
					.iter()
					.copied()
					.find(|&n| doc.has_class(n, "pf-sec-t"))
					.map_or_default(|t| doc.text_content(t));
				let crumb_root = doc.create(Tag::Button);
				doc.append(sec, crumb_root);
				let mut p = NodeId::default();
				ui!(patch doc, crumb_root =>
					<button class="pf-crumb" title={stencil_i18n::tr!("prefs.open_section", page = page.title.as_ref(), section = name.as_str())}>
						<span ref={&mut p} class="p"/><span class="s">" › "</span>
					</button>
				);
				doc.set_text(p, &page.title);
				doc.append_text(crumb_root, &name);
				IconHandle::mount(Icon::ChevR, doc, crumb_root);
				doc.on_event(crumb_root, EventKind::Click, move |doc, _| {
					show_at_id(doc, Prefs { root }, pid, &q);
				});
				let first = doc.children(sec).first().copied();
				doc.insert_before(sec, crumb_root, first);
			}
		}
		doc.append(doc_node, r_root);
	}
	let none_root = doc.create(Tag::Div);
	doc.append(doc_node, none_root);
	let mut none_ic = NodeId::default();
	let mut none_title = NodeId::default();
	let mut none_hint = NodeId::default();
	ui!(patch doc, none_root =>
		<div class="pf-none">
			<span ref={&mut none_ic} class="pf-none-ic"/>
			<div ref={&mut none_title} class="t"/>
			<div ref={&mut none_hint} class="s"/>
		</div>
	);
	IconHandle::mount(Icon::Search, doc, none_ic);
	doc.set_text(none_hint, &stencil_i18n::tr!("prefs.search_hint"));
	if let Some(p) = doc.state_mut::<PrefsInner>(root) {
		p.found = Some(Found {
			eyebrow: head_eyebrow,
			title: head_title,
			none: none_root,
			none_title,
			query: String::new(),
		});
	}
	show_matches(doc, root);
}

/// Shows the search results matching the query and hides the rest
/// ([`filter`]), heading them with the query and their count; nothing to
/// do while they show this query already.
fn show_matches(doc: &mut Document, root: NodeId) {
	let Some((doc_node, query, eyebrow, title, none, none_title)) =
		doc.state_mut::<PrefsInner>(root).and_then(|p| {
			let found = p.found.as_mut().filter(|f| f.query != p.query)?;
			found.query.clone_from(&p.query);
			Some((p.doc, p.query.clone(), found.eyebrow, found.title, found.none, found.none_title))
		})
	else {
		return;
	};
	let hits = filter(doc, doc_node, &terms(&query));
	doc.set_text(eyebrow, &stencil_i18n::tr!("prefs.search_count", count = hits));
	doc.set_text(title, &stencil_i18n::tr!("prefs.search_matches", query = query.as_str()));
	doc.set_text(none_title, &stencil_i18n::tr!("prefs.search_none", query = query.as_str()));
	doc.set_attr(none, "hidden", hits > 0);
}

/// The query's words, lowercased.
fn terms(query: &str) -> Vec<String> {
	query
		.split_whitespace()
		.map(stencil_i18n::search_key)
		.collect()
}

/// Whether `text` contains every term.
fn matches(text: &str, terms: &[String]) -> bool {
	terms.iter().all(|t| text.contains(t.as_str()))
}

/// A node's `data-q` search text.
fn search_text(doc: &Document, node: NodeId) -> String {
	doc.attr(node, "data-q")
		.and_then(|v| v.text())
		.map_or_default(|t| t.into_owned())
}

/// Hides what doesn't match `terms` in the search results in `doc_node` and
/// shows what does, whatever an earlier query hid: rows (and anything else
/// in a section) unless the section's title matches, sections left empty,
/// pages left empty. Returns the rows shown (a whole section counts its
/// rows, at least one).
fn filter(doc: &mut Document, doc_node: NodeId, terms: &[String]) -> usize {
	let mut total = 0;
	for part in doc.children(doc_node).to_vec() {
		if !doc.has_class(part, "pf-part") {
			continue;
		}
		let Some(&body) = doc
			.children(part)
			.iter()
			.find(|&&n| doc.has_class(n, "pf-part-b"))
		else {
			continue;
		};
		let mut kept = 0;
		for sec in doc.children(body).to_vec() {
			let rows = doc
				.children(sec)
				.iter()
				.copied()
				.find(|&n| doc.has_class(n, "pf-rows"));
			let Some(rows) = rows.filter(|_| doc.has_class(sec, "pf-sec")) else {
				doc.set_attr(sec, "hidden", true);
				continue;
			};
			let whole = matches(&search_text(doc, sec), terms);
			let mut hits = 0;
			for item in doc.children(rows).to_vec() {
				let row = doc.has_class(item, "pf-row");
				let shown = whole || (row && matches(&search_text(doc, item), terms));
				doc.set_attr(item, "hidden", !shown);
				hits += usize::from(shown && row);
			}
			if whole {
				hits = hits.max(1);
			}
			// A footnote's paragraphs show with their rows, the note
			// with any of them.
			if let Some(note) = doc
				.children(sec)
				.iter()
				.copied()
				.find(|&n| doc.has_class(n, "pf-fn"))
			{
				let mut any = false;
				for para in doc.children(note).to_vec() {
					let shown = whole || matches(&search_text(doc, para), terms);
					doc.set_attr(para, "hidden", !shown);
					any |= shown;
				}
				doc.set_attr(note, "hidden", !any);
			}
			doc.set_attr(sec, "hidden", hits == 0);
			kept += hits;
		}
		doc.set_attr(part, "hidden", kept == 0);
		total += kept;
	}
	total
}

// ------------------------------------------------------------ persistence

/// Saves the settings at `place` now (with edits elsewhere still waiting)
/// using a borrowed `model` and syncs (for callers already holding `&mut M`).
pub fn save<M: PrefsModel>(doc: &mut Document, prefs: Prefs, model: &mut M, place: M::Place) {
	let other = doc.state_mut::<PrefsInner>(prefs.root).and_then(|p| {
		p.pending
			.take()
			.filter(|(other, _)| !other.eq_place(&place))
			.map(|(_, f)| f)
	});
	if let Some(other_fn) = other {
		other_fn(doc);
	}
	model.save_settings(doc, place);
	doc.emit(prefs.root, PrefsAction::Save);
	sync(doc, prefs);
}

/// Saves the settings at `place` now via `prefs`'s [`PrefsSource`] (with edits
/// elsewhere still waiting) and syncs (discrete controls).
pub fn save_with<M: PrefsModel>(doc: &mut Document, prefs: Prefs, place: M::Place) {
	let other = doc.state_mut::<PrefsInner>(prefs.root).and_then(|p| {
		p.pending
			.take()
			.filter(|(other, _)| !other.eq_place(&place))
			.map(|(_, f)| f)
	});
	if let Some(other_fn) = other {
		other_fn(doc);
	}
	if let Some(cell) = model_cell::<M>(doc, prefs.root) {
		cell.borrow_mut().save_settings(doc, place);
	}
	doc.emit(prefs.root, PrefsAction::Save);
	sync(doc, prefs);
}

/// Saves the settings at `place` shortly after the last keystroke (text
/// fields); edits waiting elsewhere save at once.
pub fn save_soon<M: PrefsModel>(doc: &mut Document, prefs: Prefs, place: M::Place) {
	let root = prefs.root;
	let Some(p) = doc.state_mut::<PrefsInner>(root) else {
		return;
	};
	let save_fn = Box::new(move |doc: &mut Document| {
		if let Some(cell) = model_cell::<M>(doc, root) {
			cell.borrow_mut().save_settings(doc, place);
		}
		doc.emit(root, PrefsAction::Save);
	});
	let other = p.pending.replace((Box::new(place), save_fn));
	doc.debounce(root, SAVE_DELAY_MS, move |doc| {
		if doc
			.state::<PrefsInner>(root)
			.is_some_and(|p| p.pending.is_some())
		{
			flush(doc, prefs);
			sync(doc, prefs);
		}
	});
	if let Some((other, save)) = other
		&& !other.eq_place(&place)
	{
		save(doc);
	}
}

/// Saves edits still waiting for their debounce.
pub fn flush(doc: &mut Document, prefs: Prefs) {
	let pending = doc
		.state_mut::<PrefsInner>(prefs.root)
		.and_then(|p| p.pending.take());
	if let Some((_, save_fn)) = pending {
		save_fn(doc);
	}
}

/// Forces the page to rebuild on the next [`sync`].
pub fn refresh(doc: &mut Document, prefs: Prefs) {
	if let Some(p) = doc.state_mut::<PrefsInner>(prefs.root) {
		p.rev += 1;
	}
}

/// Plays tactile feedback via the host source and emits [`PrefsAction::Feel`].
fn feel(doc: &mut Document, root: NodeId, feel: Feel) {
	if let Some(src) = doc.state::<PrefsSource>(root).cloned() {
		src.feel(doc, feel);
	}
	doc.emit(root, PrefsAction::Feel(feel));
}

// --------------------------------------------------------------- controls

/// Reads a setting.
pub type Get<S, T> = fn(&S) -> T;
/// Writes a setting.
pub type Set<S, T> = fn(&mut S, T);
/// The line under a switch for its value.
pub type Footnote = fn(bool) -> Cow<'static, str>;

/// Builds a titled section (detached), leaving its contents to the caller.
pub fn section_frame(ui: &mut Document, title: &str) -> NodeId {
	let section = ui.create(Tag::Section);
	ui.add_class(section, "pf-sec");
	let heading = ui.create(Tag::H2);
	ui.add_class(heading, "pf-sec-t");
	ui.append_text(heading, title);
	ui.append(section, heading);
	section
}

/// Appends a section's row container.
pub fn section_rows(ui: &mut Document, section: NodeId) -> NodeId {
	let rows = ui.create(Tag::Div);
	ui.add_class(rows, "pf-rows");
	ui.append(section, rows);
	rows
}

/// Builds an empty row (detached), whose contents can be built with
/// [`row_slots`].
pub fn row_frame(ui: &mut Document) -> NodeId {
	let row = ui.create(Tag::Div);
	ui.add_class(row, "pf-row");
	row
}

/// Appends a row's label, title and control slots, returning them in that
/// order.
pub fn row_slots(ui: &mut Document, row: NodeId) -> (NodeId, NodeId, NodeId) {
	let label = ui.create(Tag::Div);
	ui.add_class(label, "pf-lbl");
	ui.append(row, label);
	let title = ui.create(Tag::Div);
	ui.add_class(title, "t");
	ui.append(label, title);
	let control = ui.create(Tag::Div);
	ui.add_class(control, "pf-ctl");
	ui.append(row, control);
	(label, title, control)
}

/// A titled group of rows; returns the rows' container (rows and other
/// content go in it).
pub fn section(doc: &mut Document, prefs: Prefs, title: &str) -> NodeId {
	let into = prefs.target(doc);
	let root = doc.create(Tag::Section);
	doc.append(into, root);
	let mut heading = NodeId::default();
	let mut rows = NodeId::default();
	ui!(patch doc, root =>
		<section class="pf-sec" data-q={stencil_i18n::search_key(title)}>
			<h2 ref={&mut heading} class="pf-sec-t"/>
			<div ref={&mut rows} class="pf-rows"/>
		</section>
	);
	doc.set_text(heading, title);
	rows
}

/// A row with `label` and `hint` (what search matches); returns the
/// control slot. The row is a keyboard stop (focusable, out of Tab order).
///
/// Stacked (a phone), the hint's first sentence is the row's subtitle and
/// the rest a footnote under its group, and a tap anywhere on a row
/// holding a switch flips it.
pub fn row(doc: &mut Document, prefs: Prefs, sec: NodeId, label: &str, hint: &str) -> NodeId {
	searched_row(
		doc,
		prefs,
		sec,
		label,
		hint,
		stencil_i18n::search_key(&format!("{label} {hint}")),
		&[],
	)
}

/// A [`row`] whose search text is `q` (lowercase) and which carries
/// `classes` besides `pf-row`; returns the control slot. Built once and
/// never re-patched, so each element is made directly, its classes and
/// attributes set before it joins the row.
fn searched_row(
	doc: &mut Document,
	prefs: Prefs,
	sec: NodeId,
	label: &str,
	hint: &str,
	q: String,
	classes: &[&str],
) -> NodeId {
	let stacked = prefs.stacked(doc);
	// One line of help under the title (its first sentence, the full hint
	// the row's tooltip); the rest goes to the section's footnote.
	let (sub, rest) = split_hint(hint);
	if !rest.is_empty() {
		footnote(doc, sec, label, &q, rest);
	}
	let row_root = doc.create(Tag::Div);
	doc.add_class(row_root, "pf-row");
	for &class in classes {
		doc.add_class(row_root, class);
	}
	doc.set_attr(row_root, "data-q", q);
	doc.set_attr(row_root, "tabindex", "-1");
	if !rest.is_empty() {
		doc.set_attr(row_root, "title", hint.trim().to_owned());
	}
	doc.append(sec, row_root);
	let lbl = doc.create(Tag::Div);
	doc.add_class(lbl, "pf-lbl");
	doc.append(row_root, lbl);
	let t = doc.create(Tag::Div);
	doc.add_class(t, "t");
	if !label.is_empty() {
		doc.append_text(t, label);
	}
	doc.append(lbl, t);
	if !sub.is_empty() {
		let h = doc.create(Tag::Div);
		doc.add_class(h, "h");
		doc.append_text(h, sub);
		doc.append(lbl, h);
	}
	let ctl = doc.create(Tag::Div);
	doc.add_class(ctl, "pf-ctl");
	doc.append(row_root, ctl);
	if stacked {
		let root = prefs.root;
		doc.on_event(row_root, EventKind::Click, move |doc, ev| tap_row(doc, root, ev));
	}
	ctl
}

/// A hint's first sentence and the rest (either may be empty): a row's
/// help line and its section's footnote.
fn split_hint(hint: &str) -> (&str, &str) {
	let hint = hint.trim();
	let bytes = hint.as_bytes();
	for (i, _) in hint.match_indices(". ") {
		// A sentence ends where the next one starts with a capital; not
		// after an initial or an abbreviation (`e.g. this`).
		let next = bytes.get(i + 2).copied().unwrap_or(b' ');
		let word = hint[..i].rsplit(' ').next().unwrap_or("");
		if next.is_ascii_uppercase() && word.len() > 2 && !word.contains('.') {
			return (&hint[..=i], hint[i + 2..].trim_start());
		}
	}
	(hint, "")
}

/// Adds `text` to the footnote under the rows `rows` (`.pf-fn`, made the
/// first time).
///
/// Each paragraph leads with its row's `label` (`.pf-fn-row`, `--t2`), so
/// it reads on its own, and carries the row's search text `q`: search shows
/// it with its row only ([`filter`]).
fn footnote(doc: &mut Document, rows: NodeId, label: &str, q: &str, text: &str) -> Option<NodeId> {
	let sec = doc.parent(rows)?;
	let note = match doc
		.children(sec)
		.iter()
		.copied()
		.find(|&n| doc.has_class(n, "pf-fn"))
	{
		Some(note) => note,
		None => {
			let note = doc.create(Tag::Div);
			doc.add_class(note, "pf-fn");
			doc.append(sec, note);
			note
		},
	};
	let p_root = doc.create(Tag::P);
	doc.append(note, p_root);
	let mut row = NodeId::default();
	ui!(patch doc, p_root =>
		<p data-q={q.to_owned()}><span ref={&mut row} class="pf-fn-row"/></p>
	);
	doc.set_text(row, label);
	doc.append_text(p_root, ": ");
	Some(doc.append_text(p_root, text))
}

/// A tap on a stacked row: off its controls, a row holding a switch flips
/// it; a tap that flipped one is felt ([`Feel::Tick`]).
fn tap_row(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let row = ev.current;
	let Some(sw) = row_switch(doc, row) else {
		return;
	};
	if doc.has_class(row, "off") {
		return;
	}
	if within(doc, ev.target, sw) {
		// The row already accounts for the click it forwards to the switch.
		if ev.clicks != 0 {
			feel(doc, root, Feel::Tick);
		}
		return;
	}
	if doc
		.closest(ev.target, "button,input,textarea,a,select")
		.is_some_and(|c| within(doc, c, row) && c != row)
	{
		return;
	}
	activate_node(doc, sw);
	feel(doc, root, Feel::Tick);
}

/// Slots for a preferences page's brand, search, close actions and overlay.
pub struct PageChrome {
	/// Branding icon slot.
	pub mark:   NodeId,
	/// Branding title slot.
	pub title:  NodeId,
	/// Compact close action.
	pub close:  NodeId,
	/// Search icon and query container.
	pub search: NodeId,
	/// Search query slot.
	pub query:  NodeId,
	/// Overlay content slot.
	pub editor: NodeId,
}

/// Mounts optional page chrome around an existing page frame.
pub fn page_chrome(ui: &mut Document, frame: &PageFrame) -> PageChrome {
	let mark = ui.create(Tag::Span);
	ui.add_class(mark, "pf-mark");
	ui.append(frame.brand, mark);
	let title = ui.create(Tag::Span);
	ui.add_class(title, "pf-brand-t");
	ui.append(frame.brand, title);
	let close = ui.create(Tag::Button);
	ui.add_class(close, "icon-btn");
	ui.add_class(close, "pf-close");
	ui.append(frame.brand, close);
	let search = ui.create(Tag::Div);
	ui.add_class(search, "pf-search");
	ui.insert_before(frame.nav, search, Some(frame.groups));
	let query = ui.create(Tag::Span);
	ui.add_class(query, "q");
	let editor = ui.create(Tag::Div);
	ui.add_class(editor, "pf-editor");
	ui.append(frame.root, editor);
	PageChrome { mark, title, close, search, query, editor }
}

/// Builds a document heading (detached) with optional lead text; `eyebrow` is
/// the line over the title (a search's match count), which a page leaves out.
pub fn page_heading(
	ui: &mut Document,
	eyebrow: Option<&str>,
	title: &str,
	lead: Option<&str>,
	found: bool,
) -> NodeId {
	let head = ui.create(Tag::Header);
	ui.add_class(head, "pf-head");
	ui.toggle_class(head, "pf-found", found);
	if let Some(eyebrow) = eyebrow {
		let overline = ui.create(Tag::Div);
		ui.add_class(overline, "pf-eyebrow");
		ui.append_text(overline, eyebrow);
		ui.append(head, overline);
	}
	let heading = ui.create(Tag::H1);
	ui.add_class(heading, "pf-title");
	ui.append_text(heading, title);
	ui.append(head, heading);
	if let Some(lead) = lead {
		let paragraph = ui.create(Tag::P);
		ui.add_class(paragraph, "pf-lead");
		ui.append_text(paragraph, lead);
		ui.append(head, paragraph);
	}
	head
}

/// Builds a result page (detached) and returns it, its heading button and
/// its content slot.
pub fn result_part(
	ui: &mut Document,
	label: &str,
	icon: impl FnOnce(&mut Document, NodeId),
	trailing: impl FnOnce(&mut Document, NodeId),
) -> (NodeId, NodeId, NodeId) {
	let section = ui.create(Tag::Section);
	ui.add_class(section, "pf-part");
	let heading = ui.create(Tag::Button);
	ui.add_class(heading, "pf-part-h");
	icon(ui, heading);
	let title = ui.create(Tag::Span);
	ui.add_class(title, "t");
	ui.append_text(title, label);
	ui.append(heading, title);
	trailing(ui, heading);
	ui.append(section, heading);
	let body = ui.create(Tag::Div);
	ui.add_class(body, "pf-part-b");
	ui.append(section, body);
	(section, heading, body)
}

/// Builds a preferences empty state (detached) with a host-supplied icon.
pub fn empty_frame(
	ui: &mut Document,
	title: &str,
	hint: &str,
	icon: impl FnOnce(&mut Document, NodeId),
) -> NodeId {
	let root = ui.create(Tag::Div);
	ui.add_class(root, "pf-none");
	let icon_slot = ui.create(Tag::Span);
	ui.add_class(icon_slot, "pf-none-ic");
	ui.append(root, icon_slot);
	icon(ui, icon_slot);
	for (class, text) in [("t", title), ("s", hint)] {
		let node = ui.create(Tag::Div);
		ui.add_class(node, class);
		ui.append_text(node, text);
		ui.append(root, node);
	}
	root
}

/// Builds a navigation group (detached; its `title` heading over its item
/// slot) and returns it and the slot.
pub fn nav_group(ui: &mut Document, title: Option<&str>) -> (NodeId, NodeId) {
	let group = ui.create(Tag::Div);
	ui.add_class(group, "nav-group");
	ui.add_class(group, "pf-group");
	if let Some(title) = title {
		let head = ui.create(Tag::Div);
		ui.add_class(head, "nav-head");
		ui.append_text(head, title);
		ui.append(group, head);
	}
	let items = ui.create(Tag::Div);
	ui.add_class(items, "pf-items");
	ui.append(group, items);
	(group, items)
}

/// Builds a navigation item (detached) with a host-provided leading icon,
/// then its label (`span.lbl`, [`set_nav_label`]).
pub fn nav_item(
	ui: &mut Document,
	label: &str,
	icon: impl FnOnce(&mut Document, NodeId),
) -> NodeId {
	let row = ui.create(Tag::Button);
	ui.add_class(row, "nav-row");
	icon(ui, row);
	let text = ui.create(Tag::Span);
	ui.add_class(text, "lbl");
	ui.append_text(text, label);
	ui.append(row, text);
	row
}

/// Writes navigation item `row`'s label.
pub fn set_nav_label(ui: &mut Document, row: NodeId, label: &str) {
	if let Some(text) = ui
		.children(row)
		.iter()
		.copied()
		.find(|&c| ui.has_class(c, "lbl"))
	{
		ui.set_text(text, label);
	}
}

/// Shows `count` as navigation item `row`'s changed-count indicator, or
/// none for 0.
pub fn set_nav_changed(ui: &mut Document, row: NodeId, count: usize) {
	let meta = ui
		.children(row)
		.iter()
		.copied()
		.find(|&c| ui.has_class(c, "pf-changed"));
	let meta = match (meta, count) {
		(Some(meta), 0) => {
			ui.remove(meta);
			return;
		},
		(None, 0) => return,
		(Some(meta), _) => meta,
		(None, _) => {
			let meta = ui.create(Tag::Span);
			ui.add_class(meta, "meta");
			ui.add_class(meta, "pf-changed");
			ui.append(row, meta);
			meta
		},
	};
	ui.set_attr(meta, "title", stencil_i18n::tr!("prefs.changed_count", count = count));
	ui.set_text(meta, count.format_into(&mut std::fmt::NumBuffer::new()));
}

/// Auxiliary preferences content slot.
pub enum ContentSlot {
	/// A section preview.
	Preview,
	/// Content following the document.
	Extra,
}

/// Appends an auxiliary content slot.
pub fn content_slot(ui: &mut Document, parent: NodeId, kind: ContentSlot) -> NodeId {
	let node = ui.create(Tag::Div);
	ui.add_class(node, match kind {
		ContentSlot::Preview => "pf-preview",
		ContentSlot::Extra => "pf-extra",
	});
	ui.append(parent, node);
	node
}

/// Kind of additional text beneath a setting label.
pub enum RowHint {
	/// Ordinary descriptive text.
	Description,
	/// Warning text.
	Warning,
	/// Reason the setting is disabled.
	Disabled,
}

/// Appends a setting label's hint slot.
pub fn row_hint(ui: &mut Document, label: NodeId, kind: RowHint) -> NodeId {
	let node = ui.create(Tag::Div);
	ui.add_class(node, "h");
	match kind {
		RowHint::Description => {},
		RowHint::Warning => ui.add_class(node, "pf-warn"),
		RowHint::Disabled => ui.add_class(node, "pf-why"),
	}
	ui.append(label, node);
	node
}

/// Adds a warning icon to a preference label.
pub fn row_warning(
	ui: &mut Document,
	title: NodeId,
	icon: impl FnOnce(&mut Document, NodeId) -> NodeId,
) {
	let node = icon(ui, title);
	ui.add_class(node, "pf-warn-ic");
}

/// Mounts a setting action button for host wiring.
pub fn action_frame(ui: &mut Document, parent: NodeId, label: &str) -> NodeId {
	let button = ui.create(Tag::Button);
	ui.add_class(button, "btn");
	ui.add_class(button, "sm");
	ui.append_text(button, label);
	ui.append(parent, button);
	button
}

/// Sets the display of a controlled text field outside editing mode.
pub fn text_value(ui: &mut Document, field: NodeId, value: &str, placeholder: &str, secret: bool) {
	let text = ui.create(Tag::Span);
	if value.is_empty() {
		ui.add_class(text, "ph");
		ui.append_text(text, placeholder);
	} else if secret {
		ui.add_class(text, "v");
		ui.add_class(text, "secret");
		ui.append_text(text, "••••••••");
		ui.set_attr(field, "title", stencil_i18n::tr!("prefs.hidden"));
	} else {
		ui.add_class(text, "v");
		ui.append_text(text, value);
		ui.set_attr(field, "title", value.to_owned());
	}
	ui.append(field, text);
}

/// Marks a row as a shortcut preference.
pub fn key_row(ui: &mut Document, row: NodeId) {
	ui.add_class(row, "pf-key");
}

/// Renders a controlled field's text around its caret.
pub fn caret_frame(ui: &mut Document, parent: NodeId, before: &str, after: &str) {
	for (class, text) in [("pre", before), ("pf-caret", ""), ("post", after)] {
		let node = ui.create(Tag::Span);
		ui.add_class(node, class);
		if !text.is_empty() {
			ui.append_text(node, text);
		}
		ui.append(parent, node);
	}
}

/// Appends a search match to a label.
pub fn match_frame(ui: &mut Document, parent: NodeId, text: &str) {
	let mark = ui.create(Tag::Mark);
	ui.add_class(mark, "pf-hit");
	ui.append_text(mark, text);
	ui.append(parent, mark);
}

/// An option in a controlled preferences choice.
pub struct ChoiceOption<'a> {
	/// The option's value.
	pub value:  &'a str,
	/// Visible label.
	pub label:  &'a str,
	/// Optional explanatory text.
	pub detail: Option<&'a str>,
}

/// A node in a controlled preferences choice that the host can wire.
pub enum ChoiceTarget<'a> {
	/// A segmented option.
	Segment(&'a str),
	/// The menu-opening button.
	Picker,
	/// An option in the open menu.
	Option(&'a str),
}

/// Icons used by a controlled preferences choice.
pub enum ChoiceIcon {
	/// Opens the options menu.
	Chevron,
	/// Indicates the selected option.
	Check,
}

/// Data for a segmented or menu preferences choice.
pub struct ChoiceData<'a> {
	/// Accessible label.
	pub label:     &'a str,
	/// Currently selected value.
	pub value:     &'a str,
	/// Available options.
	pub options:   &'a [ChoiceOption<'a>],
	/// Use segments instead of a menu.
	pub segmented: bool,
	/// The highlighted option while the menu is open.
	pub highlight: Option<&'a str>,
	/// Identifier values (a model, a size): tabular figures in the UI face.
	pub tabular:   bool,
}

/// Mounts a controlled choice with host-provided icon and action hooks.
pub fn choice_frame<'a>(
	ui: &mut Document,
	parent: NodeId,
	data: ChoiceData<'a>,
	mut icon: impl FnMut(&mut Document, NodeId, ChoiceIcon),
	mut target: impl FnMut(&mut Document, NodeId, ChoiceTarget<'a>),
) {
	fn part(ui: &mut Document, parent: NodeId, tag: Tag, classes: &str) -> NodeId {
		let n = ui.create(tag);
		for class in classes.split_whitespace() {
			ui.add_class(n, class);
		}
		ui.append(parent, n);
		n
	}
	if data.segmented {
		let group = part(ui, parent, Tag::Div, "pf-seg");
		ui.set_attr(group, "role", "radiogroup");
		ui.set_attr(group, "aria-label", data.label.to_owned());
		for option in data.options {
			let button = part(ui, group, Tag::Button, "");
			let on = option.value == data.value;
			ui.toggle_class(button, "on", on);
			ui.set_attr(button, "role", "radio");
			ui.set_attr(button, "aria-checked", on.to_string());
			if let Some(detail) = option.detail {
				ui.set_attr(button, "title", detail.to_owned());
			}
			ui.append_text(button, option.label);
			target(ui, button, ChoiceTarget::Segment(option.value));
		}
		super::slide_thumb(ui, group);
		return;
	}
	let wrap = part(ui, parent, Tag::Div, "pf-pop");
	let button = part(ui, wrap, Tag::Button, "btn sm pf-pick");
	ui.toggle_class(button, "on", data.highlight.is_some());
	ui.set_attr(button, "aria-haspopup", "menu");
	ui.set_attr(button, "aria-expanded", data.highlight.is_some().to_string());
	let value = part(ui, button, Tag::Span, if data.tabular { "v num" } else { "v" });
	ui.append_text(
		value,
		data
			.options
			.iter()
			.find(|o| o.value == data.value)
			.map_or(data.value, |o| o.label),
	);
	icon(ui, button, ChoiceIcon::Chevron);
	target(ui, button, ChoiceTarget::Picker);
	let Some(highlight) = data.highlight else {
		return;
	};
	let menu = part(ui, wrap, Tag::Div, "pop pf-menu");
	ui.set_attr(menu, "role", "menu");
	for option in data.options {
		let item = part(ui, menu, Tag::Button, "mi");
		ui.toggle_class(item, "cur", option.value == data.value);
		ui.toggle_class(item, "sel", option.value == highlight);
		ui.toggle_class(item, "two", option.detail.is_some());
		ui.set_attr(item, "role", "menuitemradio");
		ui.set_attr(item, "aria-checked", (option.value == data.value).to_string());
		target(ui, item, ChoiceTarget::Option(option.value));
		let check = part(ui, item, Tag::Span, "pf-check");
		if option.value == data.value {
			icon(ui, check, ChoiceIcon::Check);
		}
		let label = part(ui, item, Tag::Span, "pf-ml");
		let title = part(ui, label, Tag::Span, if data.tabular { "t num" } else { "t" });
		ui.append_text(title, option.label);
		if let Some(detail) = option.detail {
			let description = part(ui, label, Tag::Span, "d");
			ui.append_text(description, detail);
		}
	}
}

/// Icons in a multi-choice preference.
pub enum MultiIcon {
	/// Selected option.
	Check,
	/// Reordering grip.
	Grip,
}

/// Mounts a controlled multi-choice list with icon and action hooks.
pub fn multi_frame<'a>(
	ui: &mut Document,
	parent: NodeId,
	options: &[ChoiceOption<'a>],
	values: &[&str],
	highlight: Option<&str>,
	ordered: bool,
	mut icon: impl FnMut(&mut Document, NodeId, MultiIcon),
	mut target: impl FnMut(&mut Document, NodeId, &'a str),
) {
	fn part(ui: &mut Document, parent: NodeId, tag: Tag, classes: &str) -> NodeId {
		let node = ui.create(tag);
		for class in classes.split_whitespace() {
			ui.add_class(node, class);
		}
		ui.append(parent, node);
		node
	}
	if !ordered {
		let group = part(ui, parent, Tag::Div, "pf-chips");
		for option in options {
			let on = values.contains(&option.value);
			let button = part(ui, group, Tag::Button, "kit-chip pf-chip");
			ui.toggle_class(button, "on", on);
			ui.toggle_class(button, "sel", highlight == Some(option.value));
			ui.set_attr(button, "role", "checkbox");
			ui.set_attr(button, "aria-checked", on.to_string());
			target(ui, button, option.value);
			if let Some(detail) = option.detail {
				ui.set_attr(button, "title", detail.to_owned());
			}
			if on {
				icon(ui, button, MultiIcon::Check);
			}
			ui.append_text(button, option.label);
		}
		return;
	}
	let mut sorted: Vec<_> = values
		.iter()
		.filter_map(|value| options.iter().find(|option| option.value == *value))
		.collect();
	sorted.extend(
		options
			.iter()
			.filter(|option| !values.contains(&option.value)),
	);
	let list = part(ui, parent, Tag::Div, "pf-order");
	for (i, option) in sorted.iter().enumerate() {
		let on = values.contains(&option.value);
		let item = part(ui, list, Tag::Div, "pf-oi");
		ui.toggle_class(item, "on", on);
		ui.toggle_class(item, "sel", highlight == Some(option.value));
		ui.set_attr(item, "data-v", option.value.to_owned());
		let grip = part(ui, item, Tag::Span, "pf-grip");
		ui.set_attr(grip, "title", stencil_i18n::tr!("prefs.reorder"));
		icon(ui, grip, MultiIcon::Grip);
		let number = part(ui, item, Tag::Span, "n");
		ui.append_text(
			number,
			&if on {
				(i + 1).to_string()
			} else {
				"–".to_owned()
			},
		);
		let label = part(ui, item, Tag::Span, "pf-ml");
		let title = part(ui, label, Tag::Span, "t");
		ui.append_text(title, option.label);
		if let Some(detail) = option.detail {
			let description = part(ui, label, Tag::Span, "d");
			ui.append_text(description, detail);
		}
		let switch = switch_frame(ui, item, on, option.label);
		ui.add_class(switch, "sm");
		target(ui, switch, option.value);
	}
}

/// A stepper direction.
#[derive(Clone, Copy)]
pub enum StepDirection {
	/// Decrease the value.
	Decrease,
	/// Increase the value.
	Increase,
}

/// Mounts a stepper, delegating each button's icon and behavior to the host.
pub fn stepper_frame(
	ui: &mut Document,
	parent: NodeId,
	label: &str,
	value: &str,
	mut button: impl FnMut(&mut Document, NodeId, StepDirection),
) {
	let stepper = ui.create(Tag::Div);
	ui.add_class(stepper, "pf-step");
	ui.append(parent, stepper);
	for direction in [StepDirection::Decrease, StepDirection::Increase] {
		let node = ui.create(Tag::Button);
		let name = match direction {
			StepDirection::Decrease => stencil_i18n::tr!("prefs.decrease", label = label),
			StepDirection::Increase => stencil_i18n::tr!("prefs.increase", label = label),
		};
		ui.set_attr(node, "aria-label", name.clone());
		ui.set_attr(node, "title", name);
		let first = matches!(direction, StepDirection::Decrease);
		button(ui, node, direction);
		ui.append(stepper, node);
		if first {
			let text = ui.create(Tag::Span);
			ui.add_class(text, "v");
			ui.append_text(text, value);
			ui.append(stepper, text);
		}
	}
}

/// Mounts a controlled text display; its children are a host-owned value slot.
pub fn text_frame(
	ui: &mut Document,
	parent: NodeId,
	label: &str,
	tabular: bool,
	editing: bool,
) -> NodeId {
	let field = ui.create(Tag::Div);
	ui.add_class(field, "pf-in");
	ui.toggle_class(field, "num", tabular);
	ui.toggle_class(field, "editing", editing);
	ui.set_attr(field, "role", "textbox");
	ui.set_attr(field, "aria-label", label.to_owned());
	ui.append(parent, field);
	field
}

/// Appends a shortcut chord slot to a preference row.
pub fn chord_frame(ui: &mut Document, row: NodeId, parent: NodeId) -> NodeId {
	ui.add_class(row, "pf-key");
	let chord = ui.create(Tag::Span);
	ui.add_class(chord, "pf-chord");
	ui.append(parent, chord);
	chord
}

/// Updates a preference row's changed marker and optional reset action.
pub fn changed_frame(
	ui: &mut Document,
	row: NodeId,
	changed: bool,
	resettable: bool,
	default: &str,
	wire_reset: impl FnOnce(&mut Document, NodeId),
) {
	ui.toggle_class(row, "changed", changed);
	let dot = ui
		.children(row)
		.iter()
		.copied()
		.find(|&n| !ui.node(n).is_text() && ui.has_class(n, "pf-dot"));
	let slot = ui
		.children(row)
		.iter()
		.copied()
		.find(|&n| !ui.node(n).is_text() && ui.has_class(n, "pf-ctl"));
	let reset = slot
		.and_then(|s| ui.children(s).first().copied())
		.filter(|&n| ui.has_class(n, "pf-reset"));
	match (changed, dot) {
		(true, None) => {
			let dot = ui.create(Tag::Span);
			ui.add_class(dot, "pf-dot");
			let first = ui.children(row).first().copied();
			ui.insert_before(row, dot, first);
			let title = if default.is_empty() {
				stencil_i18n::tr!("prefs.changed")
			} else {
				Cow::Owned(stencil_i18n::tr!("prefs.changed_default", default = default))
			};
			ui.set_attr(dot, "title", title);
		},
		(false, Some(dot)) => ui.remove(dot),
		_ => {},
	}
	match (changed && resettable, reset, slot) {
		(true, None, Some(slot)) => {
			let reset = ui.create(Tag::Button);
			ui.add_class(reset, "pf-reset");
			ui.set_attr(reset, "title", stencil_i18n::tr!("prefs.reset_default"));
			ui.append_text(reset, &stencil_i18n::tr!("prefs.reset"));
			wire_reset(ui, reset);
			let first = ui.children(slot).first().copied();
			ui.insert_before(slot, reset, first);
		},
		(false, Some(reset), _) => ui.remove(reset),
		_ => {},
	}
}

/// Mounts a controlled switch; the host owns interaction and state updates.
pub fn switch_frame(ui: &mut Document, parent: NodeId, checked: bool, label: &str) -> NodeId {
	let button = ui.create(Tag::Button);
	ui.add_class(button, "pf-sw");
	ui.toggle_class(button, "on", checked);
	ui.set_attr(button, "role", "switch");
	ui.set_attr(button, "aria-checked", checked.to_string());
	ui.set_attr(button, "aria-label", label.to_owned());
	let knob = ui.create(Tag::I);
	ui.add_class(knob, "knob");
	ui.append(button, knob);
	ui.append(parent, button);
	button
}

/// Puts a row's control under its label, full width (wide segmented
/// choices, galleries); `ctl` is the slot [`row`] returned.
pub fn stack(doc: &mut Document, ctl: NodeId) {
	if let Some(row) = doc.parent(ctl) {
		doc.add_class(row, "stack");
	}
}

/// An editable preferences list. Row contents are supplied by the caller.
#[derive(Clone, Copy)]
pub struct EditableList {
	/// The list container.
	pub root: NodeId,
}

impl EditableList {
	/// Uses an existing container when its host owns the list semantics and
	/// rows.
	pub const fn in_slot(root: NodeId) -> Self {
		Self { root }
	}

	/// Mounts a list, showing `empty_text` when it has no rows.
	pub fn mount(doc: &mut Document, parent: NodeId, len: usize, empty_text: &str) -> Self {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "pf-list");
		doc.append(parent, root);
		if len == 0 {
			empty(doc, root, empty_text);
		}
		Self { root }
	}

	/// Appends a row slot for arbitrary fields and actions.
	pub fn row(self, doc: &mut Document, classes: &str) -> NodeId {
		let row = doc.create(Tag::Div);
		doc.add_class(row, "pf-item");
		for class in classes.split_whitespace() {
			doc.add_class(row, class);
		}
		doc.append(self.root, row);
		row
	}

	/// Appends an icon action, including remove or reorder, with a host
	/// callback.
	pub fn action(
		doc: &mut Document,
		row: NodeId,
		icon: impl IconSet,
		title: &str,
		label: &str,
		callback: impl Fn(&mut Document) + 'static,
	) -> NodeId {
		let button = doc.mount_component::<crate::IconButton>(
			row,
			crate::IconButton::default()
				.icon(icon)
				.title(title)
				.label(label),
		);
		bind_activation(doc, button, callback);
		button
	}

	/// Appends an add button to a caller-supplied slot.
	pub fn add(
		doc: &mut Document,
		slot: NodeId,
		icon: impl IconSet,
		label: &str,
		callback: impl Fn(&mut Document) + 'static,
	) -> NodeId {
		let button = doc.mount_component::<crate::Button>(
			slot,
			crate::Button::default()
				.icon(Some(icon))
				.label(label)
				.sm(true),
		);
		bind_activation(doc, button, callback);
		button
	}
}

/// Mounts the compact empty message used in preferences lists.
pub fn empty(doc: &mut Document, parent: NodeId, text: &str) -> NodeId {
	doc.mount_component::<crate::Empty>(
		parent,
		crate::Empty::default()
			.size(crate::EmptySize::Inline)
			.body(text)
			.skin(super::EmptySkin { root: "pf-empty", ..Default::default() }),
	)
}

/// Receives `SwitchAction::Changed` emitted by a [`switch`] row's switch.
fn on_switch_action(doc: &mut Document, ctl: NodeId, action: &crate::SwitchAction) -> bool {
	let crate::SwitchAction::Changed(on) = action;
	let Some(apply) = doc.state::<SwitchApply>(ctl).map(|a| Rc::clone(&a.0)) else {
		return false;
	};
	apply(doc, *on);
	true
}

/// A switch row; returns its control slot.
pub fn switch<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	sec: NodeId,
	label: &str,
	hint: &str,
	get: Get<M::Settings, bool>,
	set: Set<M::Settings, bool>,
) -> NodeId {
	switch_with_note(doc, prefs, model, sec, label, hint, None, get, set)
}

/// A switch with a footnote explaining the effect of its current value.
#[expect(clippy::too_many_arguments, reason = "matches existing row helper ergonomics")]
pub fn switch_with_note<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	sec: NodeId,
	label: &str,
	hint: &str,
	note: Option<Footnote>,
	get: Get<M::Settings, bool>,
	set: Set<M::Settings, bool>,
) -> NodeId {
	let ctl = row(doc, prefs, sec, label, hint);
	let place = model.place(doc, ctl, &|s| set(s, !get(s)));
	let on = get(model.settings(place));
	let note = note.and_then(|text| {
		let q = stencil_i18n::search_key(&format!("{label} {hint}"));
		footnote(doc, sec, label, &q, &text(on)).map(|node| (node, text))
	});
	switch_control(doc, prefs, model, ctl, place, label, note, get, set);
	ctl
}

/// A switch bound to a setting, beside another control under `parent` (a
/// font style's after its family's [`font`] field); returns the switch.
///
/// `label` names it. Its clicks are its own: a tap or ⏎ on the row goes to
/// the other control.
pub fn switch_input<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	parent: NodeId,
	label: &str,
	get: Get<M::Settings, bool>,
	set: Set<M::Settings, bool>,
) -> NodeId {
	let place = model.place(doc, parent, &|s| set(s, !get(s)));
	let switch = switch_control(doc, prefs, model, parent, place, label, None, get, set);
	doc.add_class(switch, "beside");
	let root = prefs.root;
	doc.on_event(switch, EventKind::Click, move |doc, ev| {
		ev.stop();
		if (Prefs { root }).stacked(doc) {
			feel(doc, root, Feel::Tick);
		}
	});
	switch
}

/// Mounts the switch of [`switch_with_note`] and [`switch_input`] in `ctl`,
/// bound to the setting at `place`; flipping it updates `note`.
#[expect(clippy::too_many_arguments, reason = "carries the setting's binding and its footnote")]
fn switch_control<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	ctl: NodeId,
	place: M::Place,
	label: &str,
	note: Option<(NodeId, Footnote)>,
	get: Get<M::Settings, bool>,
	set: Set<M::Settings, bool>,
) -> NodeId {
	let on = get(model.settings(place));
	let switch = doc.mount_component::<crate::Switch>(
		ctl,
		crate::Switch::default()
			.checked(on)
			.aria_label(label.to_owned()),
	);
	let root = prefs.root;
	let toggle: Rc<dyn Fn(&mut Document, bool)> = Rc::new(move |doc: &mut Document, next: bool| {
		if let Some(cell) = model_cell::<M>(doc, root) {
			set(cell.borrow_mut().settings(place), next);
		}
		if let Some((node, text)) = note {
			doc.set_text(node, &text(next));
		}
		save_with::<M>(doc, Prefs { root }, place);
	});
	doc.set_state(ctl, SwitchApply(toggle));
	doc.receive_action::<crate::SwitchAction>(ctl, on_switch_action);
	switch
}

/// How a stepper shows and bounds its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Steps {
	/// Smallest value.
	pub min:  i64,
	/// Largest value.
	pub max:  i64,
	/// Increment.
	pub step: i64,
	/// Unit after the number.
	pub unit: Cow<'static, str>,
	/// Shown instead of the minimum (`Off`).
	pub zero: Option<Cow<'static, str>>,
}

impl Steps {
	/// Bounds and increment for a stepper that shows only the number.
	pub const fn new(min: i64, max: i64, step: i64) -> Self {
		Self { min, max, step, unit: Cow::Borrowed(""), zero: None }
	}

	/// Appends `unit` to the number.
	pub fn unit(mut self, unit: impl Into<Cow<'static, str>>) -> Self {
		self.unit = unit.into();
		self
	}

	/// Shows `zero` instead of the minimum value.
	pub fn zero(mut self, zero: impl Into<Cow<'static, str>>) -> Self {
		self.zero = Some(zero.into());
		self
	}

	/// The label for `v`.
	pub fn label(&self, v: i64) -> String {
		match self.zero.as_deref() {
			Some(zero) if v == self.min => zero.to_owned(),
			_ if self.unit.is_empty() => v.to_string(),
			_ => format!("{v} {}", self.unit),
		}
	}
}

/// A − value + row; returns its control slot.
pub fn stepper<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	sec: NodeId,
	label: &str,
	hint: &str,
	get: Get<M::Settings, i64>,
	set: Set<M::Settings, i64>,
	steps: Steps,
) -> NodeId {
	let ctl = row(doc, prefs, sec, label, hint);
	stepper_input(doc, prefs, model, ctl, label, get, set, steps);
	ctl
}

/// A − value + control bound to a setting, under `parent`.
///
/// A row's own ([`stepper`]), or beside another control: a font's size
/// after its family's [`text_input`], drawn narrower. `label` names what its
/// buttons step; ← → step it while focus is on either.
pub fn stepper_input<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	parent: NodeId,
	label: &str,
	get: Get<M::Settings, i64>,
	set: Set<M::Settings, i64>,
	steps: Steps,
) -> NodeId {
	let place = model.place(doc, parent, &|s| {
		let v = get(s);
		set(
			s,
			if v < steps.max {
				v + steps.step.max(1)
			} else {
				v - steps.step.max(1)
			},
		);
	});
	let v = get(model.settings(place));
	let (less, more) = (
		stencil_i18n::tr!("prefs.decrease", label = label),
		stencil_i18n::tr!("prefs.increase", label = label),
	);
	let step_root = doc.create(Tag::Div);
	doc.append(parent, step_root);
	let mut minus = NodeId::default();
	let mut value = NodeId::default();
	let mut plus = NodeId::default();
	ui!(patch doc, step_root =>
		<div class="pf-step">
			<button ref={&mut minus} aria-label={less.clone()} title={less}/>
			<span ref={&mut value} class="v"/>
			<button ref={&mut plus} aria-label={more.clone()} title={more}/>
		</div>
	);
	IconHandle::mount(Icon::Minus, doc, minus);
	doc.set_text(value, &steps.label(v));
	IconHandle::mount(Icon::Plus, doc, plus);
	let root = prefs.root;
	doc.on_event(step_root, EventKind::KeyDown, move |doc, ev| {
		if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
			return;
		}
		let button = match ev.key {
			Some(Key::Left) => minus,
			Some(Key::Right) => plus,
			_ => return,
		};
		ev.prevent();
		ev.stop();
		activate_node(doc, button);
	});
	// Its taps are its own: none reaches a row acting on a tap (a stacked
	// font row pushing its family's editor).
	doc.on_event(step_root, EventKind::Click, |_, ev| ev.stop());
	let steps = Rc::new(steps);
	for (button, sign) in [(minus, -1), (plus, 1)] {
		let steps = Rc::clone(&steps);
		bind_activation(doc, button, move |doc| {
			let held = doc
				.state_mut::<PrefsInner>(root)
				.is_some_and(|p| std::mem::take(&mut p.held));
			if held {
				return;
			}
			let Some(cell) = model_cell::<M>(doc, root) else {
				return;
			};
			let new = {
				let mut m = cell.borrow_mut();
				let old = get(m.settings(place));
				let new = (old + sign * steps.step).clamp(steps.min, steps.max);
				if new == old {
					drop(m);
					feel(doc, root, Feel::Bound);
					return;
				}
				set(m.settings(place), new);
				new
			};
			doc.set_text(value, &steps.label(new));
			feel(doc, root, Feel::Tick);
			save_with::<M>(doc, Prefs { root }, place);
		});
	}
	if prefs.stacked(doc) {
		for button in [minus, plus] {
			doc.on_event(button, EventKind::PointerDown, move |doc, _| hold(doc, root, button));
			for kind in [EventKind::PointerUp, EventKind::PointerCancel, EventKind::PointerLeave] {
				doc.on_event(button, kind, move |doc, _| {
					if let Some(p) = doc.state_mut::<PrefsInner>(root) {
						p.hold_seq += 1;
					}
				});
			}
		}
		doc.add_class(value, "tap");
		doc.set_attr(value, "role", "button");
		doc.set_attr(value, "aria-label", stencil_i18n::tr!("prefs.type_value", label = label));
		doc.on_event(value, EventKind::Click, move |doc, _| {
			type_step::<M>(doc, root, step_root, value, get, set, place, Rc::clone(&steps));
		});
	}
	step_root
}

/// How long a stepper's button is held before it repeats, and its first
/// repeat's interval (ms); each repeat comes a little sooner, down to
/// [`REPEAT_FASTEST_MS`].
const REPEAT_MS: f64 = 400.0;
/// The fastest a held stepper button repeats (ms between steps).
const REPEAT_FASTEST_MS: f64 = 60.0;

/// A press on a stacked stepper's `button`: held past [`REPEAT_MS`], it
/// steps again and again, faster as it goes, until it is let go (the click
/// its release makes is then no extra step).
fn hold(doc: &mut Document, root: NodeId, button: NodeId) {
	let Some(seq) = doc.state_mut::<PrefsInner>(root).map(|p| {
		p.hold_seq += 1;
		p.held = false;
		p.hold_seq
	}) else {
		return;
	};
	fn tick(doc: &mut Document, root: NodeId, button: NodeId, seq: u64, wait: f64) {
		doc.after_for(button, wait, move |doc| {
			let active = doc
				.state::<PrefsInner>(root)
				.is_some_and(|p| p.hold_seq == seq);
			if !active || !doc.contains(button) {
				return;
			}
			if let Some(p) = doc.state_mut::<PrefsInner>(root) {
				p.held = false;
			}
			activate_node(doc, button);
			if let Some(p) = doc.state_mut::<PrefsInner>(root) {
				p.held = true;
			}
			tick(doc, root, button, seq, (wait * 0.8).max(REPEAT_FASTEST_MS));
		});
	}
	tick(doc, root, button, seq, REPEAT_MS);
}

/// A tap on a stacked stepper's value (`value`, in `step_root`): it becomes a
/// number field (the number pad); ⏎ or leaving it sets what was typed,
/// clamped to the bounds and snapped to a step, Esc keeps the old value.
#[expect(clippy::too_many_arguments, reason = "carries stepper callbacks and bounds")]
fn type_step<M: PrefsModel>(
	doc: &mut Document,
	root: NodeId,
	step_root: NodeId,
	value: NodeId,
	get: Get<M::Settings, i64>,
	set: Set<M::Settings, i64>,
	place: M::Place,
	steps: Rc<Steps>,
) {
	let Some(cell) = model_cell::<M>(doc, root) else {
		return;
	};
	let now = get(cell.borrow_mut().settings(place));
	if find(doc, step_root, "pf-step-in").is_some() {
		return;
	}
	let named = doc
		.attr(value, "aria-label")
		.and_then(|v| v.text().map(|t| t.into_owned()))
		.unwrap_or_default();
	let input = doc.create(Tag::Input);
	doc.insert_before(step_root, input, Some(value));
	ui!(patch doc, input =>
		<input class="pf-step-in" inputmode="numeric" autocomplete="off" spellcheck="false"
			aria-label={named}/>
	);
	doc.set_attr(value, "hidden", true);
	let now_text = now.to_string();
	doc.set_input_value(input, &now_text);
	doc.focus(input);
	doc.select_input_range(input, 0, now_text.len());
	let done: Rc<dyn Fn(&mut Document, bool)> = Rc::new(move |doc: &mut Document, keep: bool| {
		if !doc.contains(input) {
			return;
		}
		let typed = doc.input_value(input).trim().to_owned();
		doc.remove(input);
		doc.remove_attr(value, "hidden");
		if keep {
			return;
		}
		let Some(new) = typed_step(&typed, &steps) else {
			return;
		};
		let Some(cell) = model_cell::<M>(doc, root) else {
			return;
		};
		let changed = {
			let mut m = cell.borrow_mut();
			let old = get(m.settings(place));
			if new != old {
				set(m.settings(place), new);
				true
			} else {
				false
			}
		};
		if changed {
			doc.set_text(value, &steps.label(new));
			feel(doc, root, Feel::Tick);
			save_with::<M>(doc, Prefs { root }, place);
		}
	});
	let done_on_key = Rc::clone(&done);
	doc.on_event(input, EventKind::KeyDown, move |doc, ev| {
		let keep = match ev.key {
			Some(Key::Enter) => false,
			Some(Key::Escape) => true,
			_ => return,
		};
		ev.prevent();
		ev.stop();
		done_on_key(doc, keep);
	});
	doc.on_event(input, EventKind::Blur, move |doc, _| done(doc, false));
}

/// What a stepper typed `typed` takes: the number in it clamped to the
/// bounds and snapped to the nearest step from the minimum; `None` when it
/// holds no number.
fn typed_step(typed: &str, steps: &Steps) -> Option<i64> {
	let digits: String = typed
		.chars()
		.enumerate()
		.filter(|&(i, c)| c.is_ascii_digit() || (i == 0 && c == '-'))
		.map(|(_, c)| c)
		.collect();
	let n: i64 = digits.parse().ok()?;
	let step = steps.step.max(1);
	let snapped = steps.min + ((n - steps.min) as f64 / step as f64).round() as i64 * step;
	Some(snapped.clamp(steps.min, steps.max))
}

/// A text field row (saved shortly after typing); returns its control
/// slot.
#[expect(clippy::too_many_arguments, reason = "matches existing row helper ergonomics")]
pub fn text<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	sec: NodeId,
	label: &str,
	hint: &str,
	placeholder: &str,
	get: Get<M::Settings, String>,
	set: Set<M::Settings, String>,
) -> NodeId {
	text_row(doc, prefs, model, sec, label, hint, placeholder, get, set, None)
}

/// A font family row: a [`text`] row picking among the families there are
/// ([`FontPicker`]); returns its control slot.
///
/// Saved shortly after typing or a pick. Stacked, its editor suggests the
/// families. A size stepper goes beside the field.
#[expect(clippy::too_many_arguments, reason = "matches existing row helper ergonomics")]
pub fn font<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	sec: NodeId,
	label: &str,
	hint: &str,
	placeholder: &str,
	picker: FontPicker,
	get: Get<M::Settings, String>,
	set: Set<M::Settings, String>,
) -> NodeId {
	text_row(doc, prefs, model, sec, label, hint, placeholder, get, set, Some(picker))
}

/// A text row ([`text`]), picking fonts with `fonts` ([`font`]).
#[expect(clippy::too_many_arguments, reason = "shared helper for text and font rows")]
fn text_row<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	sec: NodeId,
	label: &str,
	hint: &str,
	placeholder: &str,
	get: Get<M::Settings, String>,
	set: Set<M::Settings, String>,
	fonts: Option<FontPicker>,
) -> NodeId {
	let ctl = row(doc, prefs, sec, label, hint);
	if prefs.stacked(doc) {
		link_row(doc, prefs, model, ctl, label, placeholder, get, set, fonts);
		return ctl;
	}
	let is_narrow_sheet = doc
		.state::<PrefsInner>(prefs.root)
		.is_some_and(|p| p.form == Form::Sheet && !p.wide);
	if is_narrow_sheet {
		stack(doc, ctl);
	}
	let input = text_input(doc, prefs, model, ctl, placeholder, get, set);
	doc.set_attr(input, "aria-label", label.to_owned());
	if let Some(picker) = fonts {
		// The chevron lies over the field's end (`prefs.css`).
		doc.add_class(input, "pf-font");
		let drop = doc.create(Tag::Button);
		doc.add_class(drop, "fld-drop");
		doc.add_class(drop, "pf-font-drop");
		doc.append(ctl, drop);
		super::decorative_glyph(doc, |g| g.chev, drop);
		picker.attach(doc, input, Some(drop));
	}
	ctl
}

/// A stacked text row: its value (a path's folders dim, its leaf
/// strong; the placeholder dim while empty) and a chevron; a tap anywhere
/// on it pushes its editor ([`editor`]).
#[expect(clippy::too_many_arguments, reason = "carries stacked link row configuration")]
fn link_row<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	ctl: NodeId,
	label: &str,
	placeholder: &str,
	get: Get<M::Settings, String>,
	set: Set<M::Settings, String>,
	fonts: Option<FontPicker>,
) {
	let place = model.place(doc, ctl, &|s| set(s, format!("{}\u{1}", get(s))));
	let value = get(model.settings(place));
	let (dir, leaf) = if value.is_empty() {
		("", placeholder)
	} else {
		value
			.rfind('/')
			.filter(|&i| i + 1 < value.len())
			.map_or(("", value.as_str()), |i| value.split_at(i + 1))
	};
	let val_root = doc.create(Tag::Span);
	doc.append(ctl, val_root);
	let mut val_dim = NodeId::default();
	ui!(patch doc, val_root =>
		<span class="pf-val" class:empty={value.is_empty()} title={value.clone()}>
			<span ref={&mut val_dim} class="dim"/>
		</span>
	);
	doc.set_text(val_dim, dir);
	doc.append_text(val_root, leaf);
	let chev = doc.create(Tag::Span);
	doc.add_class(chev, "pf-chev");
	doc.set_attr(chev, "aria-hidden", "true");
	doc.append(ctl, chev);
	IconHandle::mount(Icon::ChevR, doc, chev);
	let Some(row) = doc.parent(ctl) else {
		return;
	};
	doc.add_class(row, "pf-link");
	doc.set_attr(row, "role", "button");
	doc.set_attr(
		row,
		"aria-label",
		stencil_i18n::tr!(
			"prefs.label_value",
			label = label,
			value = if value.is_empty() {
				placeholder
			} else {
				&value
			}
		),
	);
	let root = prefs.root;
	let read: Rc<dyn Fn(&Document) -> String> = Rc::new(move |doc: &Document| {
		model_cell::<M>(doc, root)
			.map(|cell| get(cell.borrow_mut().settings(place)))
			.unwrap_or_default()
	});
	let write: Rc<dyn Fn(&mut Document, String, bool)> =
		Rc::new(move |doc: &mut Document, v: String, immediate: bool| {
			if let Some(cell) = model_cell::<M>(doc, root) {
				set(cell.borrow_mut().settings(place), v);
			}
			if immediate {
				feel(doc, root, Feel::Tick);
				save_with::<M>(doc, Prefs { root }, place);
				back(doc, Prefs { root });
			} else {
				save_soon::<M>(doc, Prefs { root }, place);
			}
		});
	let (label, placeholder) = (label.to_owned(), placeholder.to_owned());
	doc.on_event(row, EventKind::Click, move |doc, _| {
		if let Some(p) = doc.state_mut::<PrefsInner>(root) {
			p.edit = Some(Editor {
				label: label.clone(),
				placeholder: placeholder.clone(),
				read: Rc::clone(&read),
				write: Rc::clone(&write),
				list: NodeId::default(),
				fonts,
			});
		}
		sync(doc, Prefs { root });
	});
}

/// Builds a stacked sheet's editor: the field, focused (the software
/// keyboard comes up), and under it what the app suggests
/// ([`PrefsModel::suggest`]) for what it holds; picking one sets it and goes
/// back to the page. A font's field says that typing filters the families,
/// since it opens on every one with the current name filled in.
fn editor(doc: &mut Document, root: NodeId) {
	let Some((doc_node, edit)) = doc
		.state::<PrefsInner>(root)
		.and_then(|p| Some((p.doc, p.edit.clone()?)))
	else {
		return;
	};
	let value = (edit.read)(doc);
	let label = edit.label;
	let placeholder = edit.placeholder;
	let write = edit.write;
	let sec_root = doc.create(Tag::Section);
	doc.append(doc_node, sec_root);
	let mut input = NodeId::default();
	let mut sh = NodeId::default();
	let mut list = NodeId::default();
	ui!(patch doc, sec_root =>
		<section class="pf-sec pf-edit">
			<div class="pf-rows">
				<div class="pf-row stack">
					<input ref={&mut input} class="pf-in" placeholder={placeholder} autocomplete="off"
						spellcheck="false" aria-label={label.clone()}/>
				</div>
			</div>
			<h2 ref={&mut sh} class="pf-sec-t"/>
			<div ref={&mut list} class="pf-rows pf-sugg" role="listbox"
				aria-label={stencil_i18n::tr!("prefs.suggestions_for", label = label.as_str())}/>
		</section>
	);
	doc.set_text(sh, &stencil_i18n::tr!("prefs.suggestions"));
	if edit.fonts.is_some() {
		let note = doc.create(Tag::Div);
		doc.add_class(note, "pf-fn");
		let id = format!("pf-filter-{note:?}");
		doc.set_attr(input, "aria-describedby", id.clone());
		doc.set_attr(note, "id", id);
		doc.set_text(note, &stencil_i18n::tr!("font.type_to_filter"));
		doc.insert_before(sec_root, note, Some(sh));
	}
	doc.set_input_value(input, &value);
	doc.on_event(input, EventKind::Input, move |doc, ev| {
		let v = doc.input_value(ev.current).to_owned();
		write(doc, v.clone(), false);
		suggestions(doc, root, &v);
	});
	doc.on_event(input, EventKind::KeyDown, move |doc, ev| {
		if ev.key == Some(Key::Enter) {
			ev.prevent();
			ev.stop();
			back(doc, Prefs { root });
		}
	});
	if let Some(e) = doc
		.state_mut::<PrefsInner>(root)
		.and_then(|p| p.edit.as_mut())
	{
		e.list = list;
	}
	suggestions(doc, root, &value);
	doc.focus(input);
	let end = doc.input_value(input).len();
	doc.select_input_range(input, end, end);
}

/// Fills the editor's suggestions for `value` (hidden with their heading
/// when there are none): each what picking it sets, the family it names
/// (drawn in) when it picks a font.
fn suggestions(doc: &mut Document, root: NodeId, value: &str) {
	let Some((label, list, write, fonts, policy_suggest)) =
		doc.state::<PrefsInner>(root).and_then(|p| {
			let e = p.edit.as_ref()?;
			Some((e.label.clone(), e.list, Rc::clone(&e.write), e.fonts, p.policy_suggest.clone()))
		})
	else {
		return;
	};
	let found: Vec<(String, Option<FamilyInfo>)> = match fonts {
		Some(picker) => picker
			.suggest(&doc.fonts, value, value.len())
			.into_iter()
			.map(|(family, picked)| (picked, Some(family)))
			.collect(),
		None => {
			let items = policy_suggest
				.as_ref()
				.map(|f| f(&label, value))
				.filter(|v| !v.is_empty())
				.unwrap_or_else(|| {
					doc.state::<PrefsSource>(root)
						.map(|s| s.suggest(&label, value))
						.unwrap_or_default()
				});
			items.into_iter().map(|s| (s, None)).collect()
		},
	};
	let head = doc.parent(list).and_then(|sec| {
		doc.children(sec)
			.iter()
			.copied()
			.find(|&n| doc.has_class(n, "pf-sec-t"))
	});
	if let Some(head) = head {
		doc.set_attr(head, "hidden", found.is_empty());
	}
	doc.set_attr(list, "hidden", found.is_empty());
	let mut counts = HashMap::<String, usize>::default();
	let rows: Vec<_> = found
		.into_iter()
		.map(|(s, family)| {
			let occ = {
				let entry = counts.entry(s.clone()).or_insert(0);
				let cur = *entry;
				*entry += 1;
				cur
			};
			let on = s == value;
			(list, (s.clone(), occ), (s, family, on))
		})
		.collect();
	doc.reconcile_children(
		list,
		rows,
		|doc, parent, _key, (s, family, on)| {
			let row = doc.create(Tag::Button);
			doc.append(parent, row);
			let mut text = NodeId::default();
			ui!(patch doc, row =>
				<button class="pf-row pf-pick-s" role="option" aria-selected={on.to_string()}>
					<span ref={&mut text}/>
				</button>
			);
			// A family's font loads as its row nears view, not with the list.
			if family.is_some() {
				super::lazy_box(doc, row, FONT_NAME_PX);
			}
			let label = family.as_ref().map_or(s.as_str(), FamilyInfo::display_name);
			doc.set_text(text, label);
			if let Some(family) = family.as_ref().filter(|f| !f.symbol) {
				super::font::set_family(doc, text, &family.name);
			}
			if *on {
				let chk = doc.create(Tag::Span);
				doc.add_class(chk, "pf-chk");
				doc.set_attr(chk, "aria-hidden", "true");
				doc.append(row, chk);
				IconHandle::mount(Icon::Check, doc, chk);
			}
			let picked = s.clone();
			let write = Rc::clone(&write);
			doc.on_event(row, EventKind::Click, move |doc, _| {
				write(doc, picked.clone(), true);
			});
			row
		},
		|doc, row, _key, (s, family, on)| {
			doc.set_attr(row, "aria-selected", on.to_string());
			let children = doc.children(row).to_vec();
			if let Some(&text) = children.first() {
				let label = family.as_ref().map_or(s.as_str(), FamilyInfo::display_name);
				doc.set_text(text, label);
				if let Some(family) = family.as_ref().filter(|f| !f.symbol) {
					super::font::set_family(doc, text, &family.name);
				}
			}
			let existing_chk = children
				.iter()
				.copied()
				.find(|&c| doc.has_class(c, "pf-chk"));
			match (*on, existing_chk) {
				(true, None) => {
					let chk = doc.create(Tag::Span);
					doc.add_class(chk, "pf-chk");
					doc.set_attr(chk, "aria-hidden", "true");
					doc.append(row, chk);
					IconHandle::mount(Icon::Check, doc, chk);
				},
				(false, Some(chk)) => doc.remove(chk),
				_ => {},
			}
		},
	);
}

/// A text input bound to a setting, under `parent`.
pub fn text_input<M: PrefsModel>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	parent: NodeId,
	placeholder: &str,
	get: Get<M::Settings, String>,
	set: Set<M::Settings, String>,
) -> NodeId {
	let place = model.place(doc, parent, &|s| set(s, format!("{}\u{1}", get(s))));
	let value = get(model.settings(place));
	let input = doc.create(Tag::Input);
	doc.append(parent, input);
	ui!(patch doc, input =>
		<input class="pf-in" dir="auto" placeholder={placeholder.to_owned()}
			autocomplete="off" spellcheck="false"/>
	);
	doc.set_input_value(input, &value);
	let root = prefs.root;
	doc.on_event(input, EventKind::Input, move |doc, ev| {
		let v = doc.input_value(ev.current).to_owned();
		if let Some(cell) = model_cell::<M>(doc, root) {
			set(cell.borrow_mut().settings(place), v);
		}
		save_soon::<M>(doc, Prefs { root }, place);
	});
	input
}

/// A segmented choice row; returns its control slot.
#[expect(clippy::too_many_arguments, reason = "matches existing row helper ergonomics")]
pub fn segmented<M: PrefsModel, T: Copy + PartialEq + 'static>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	sec: NodeId,
	label: &str,
	hint: &str,
	options: &[(T, &str)],
	get: Get<M::Settings, T>,
	set: Set<M::Settings, T>,
) -> NodeId {
	let ctl = row(doc, prefs, sec, label, hint);
	let other = |current: T| options.iter().map(|&(v, _)| v).find(|&v| v != current);
	let place = model.place(doc, ctl, &|s| {
		if let Some(v) = other(get(s)) {
			set(s, v);
		}
	});
	let current = get(model.settings(place));
	if prefs.stacked(doc) {
		let long = options
			.iter()
			.map(|(_, n)| n.chars().count())
			.sum::<usize>()
			> SEGMENT_CHARS;
		if options.len() > SEGMENTS || long {
			menu_row::<M, T>(doc, prefs, ctl, label, options, place, current, set);
			return ctl;
		}
		// A few short choices: a full-width segment under the label.
		stack(doc, ctl);
	}
	let seg = doc.create(Tag::Div);
	doc.add_class(seg, "pf-seg");
	doc.set_attr(seg, "role", "radiogroup");
	doc.set_attr(seg, "aria-label", label.to_owned());
	doc.append(ctl, seg);
	let root = prefs.root;
	for &(value, name) in options {
		let on = value == current;
		let btn = doc.create(Tag::Button);
		doc.toggle_class(btn, "on", on);
		doc.set_attr(btn, "role", "radio");
		doc.set_attr(btn, "aria-checked", on.to_string());
		doc.append(seg, btn);
		doc.append_text(btn, name);
		bind_activation(doc, btn, move |doc| {
			let was = doc.has_class(btn, "on");
			for b in doc.children(seg).to_vec() {
				if doc.has_class(b, "mthumb") {
					continue;
				}
				doc.toggle_class(b, "on", b == btn);
				doc.set_attr(b, "aria-checked", (b == btn).to_string());
			}
			super::slide_thumb(doc, seg);
			if !was {
				feel(doc, root, Feel::Tick);
			}
			if let Some(cell) = model_cell::<M>(doc, root) {
				set(cell.borrow_mut().settings(place), value);
			}
			save_with::<M>(doc, Prefs { root }, place);
		});
	}
	super::slide_thumb(doc, seg);
	focus::roving_doc::<PrefsSegKeys>(doc, seg, Axis::Row, |doc, button| {
		activate_node(doc, button);
	});
	ctl
}

/// A choice row as a pop-up button: the current choice and a chevron; a
/// press opens a menu of the choices under it, checked on the current. For
/// choices that grow (a list the user makes), where a segment would not
/// fit; returns its control slot.
#[expect(clippy::too_many_arguments, reason = "matches segmented")]
pub fn choice<M: PrefsModel, T: Copy + PartialEq + 'static>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
	sec: NodeId,
	label: &str,
	hint: &str,
	options: &[(T, &str)],
	get: Get<M::Settings, T>,
	set: Set<M::Settings, T>,
) -> NodeId {
	let ctl = row(doc, prefs, sec, label, hint);
	let other = |current: T| options.iter().map(|&(v, _)| v).find(|&v| v != current);
	let place = model.place(doc, ctl, &|s| {
		if let Some(v) = other(get(s)) {
			set(s, v);
		}
	});
	let current = get(model.settings(place));
	menu_row::<M, T>(doc, prefs, ctl, label, options, place, current, set);
	ctl
}

/// Roving key site marker for `prefs` segmented radio groups.
struct PrefsSegKeys;

/// The most choices a stacked segmented row shows as a segment; more
/// become a menu ([`menu_row`]).
const SEGMENTS: usize = 3;
/// The most characters a stacked segment's labels add up to; longer ones
/// become a menu, whose lines have room for them.
const SEGMENT_CHARS: usize = 30;

/// Receives `PopupAction` emitted by `menu_row`'s retained `Menu<()>`.
fn on_choice_menu_action(doc: &mut Document, menu: NodeId, action: &PopupAction) -> bool {
	let Some(handler) = doc
		.state::<ChoiceMenuHandler>(menu)
		.map(|h| Rc::clone(&h.0))
	else {
		return false;
	};
	handler(doc, action)
}

/// A stacked row with many choices: the current one and a chevron at its
/// end; a tap opens a menu of them under it, checked on the current.
#[expect(clippy::too_many_arguments, reason = "carries menu choice options and setter")]
fn menu_row<M: PrefsModel, T: Copy + PartialEq + 'static>(
	doc: &mut Document,
	prefs: Prefs,
	ctl: NodeId,
	label: &str,
	options: &[(T, &str)],
	place: M::Place,
	current: T,
	set: Set<M::Settings, T>,
) {
	let name = options
		.iter()
		.find(|(v, _)| *v == current)
		.map_or("", |(_, n)| *n);
	let choices: Vec<(T, String)> = options.iter().map(|&(v, n)| (v, n.to_owned())).collect();
	let button = doc.create(Tag::Button);
	doc.append(ctl, button);
	let mut value = NodeId::default();
	ui!(patch doc, button =>
		<button class="pf-pick" aria-haspopup="menu"
			aria-label={stencil_i18n::tr!("prefs.label_value", label = label, value = name)}>
			<span ref={&mut value} class="v"/>
		</button>
	);
	doc.set_text(value, name);
	if !prefs.stacked(doc) {
		// Beside its label ([`choice`]): the page's popup button.
		doc.add_class(button, "btn");
		doc.add_class(button, "sm");
	}
	IconHandle::mount(Icon::Chev, doc, button);
	if let Some(row) = doc.parent(ctl) {
		doc.add_class(row, "pf-link");
	}
	let label = label.to_owned();
	// One retained menu per row, closed; the button's press hangs it below
	// itself with the rows the button shows then.
	let menu = doc.mount_component::<Menu<()>>(ctl, MenuProps {
		open:   false,
		spec:   Some(&choice_menu(&choices, current)),
		anchor: button,
	});
	let choices = Rc::new(choices);
	let menu_choices = Rc::clone(&choices);
	bind_activation(doc, button, move |doc| {
		let now = get_choice(doc, button, menu_choices.as_slice(), current);
		let spec = choice_menu(menu_choices.as_slice(), now);
		doc.patch_component::<Menu<()>>(menu, MenuProps {
			open:   true,
			spec:   Some(&spec),
			anchor: button,
		});
	});
	let root = prefs.root;
	let handler: Rc<dyn Fn(&mut Document, &PopupAction) -> bool> = {
		let choices = Rc::clone(&choices);
		Rc::new(move |doc: &mut Document, action: &PopupAction| match action {
			PopupAction::Menu(key) => {
				let Some((v, n)) = key
					.parse::<usize>()
					.ok()
					.and_then(|i| choices.get(i))
					.cloned()
				else {
					return true;
				};
				doc.set_text(value, &n);
				let title =
					stencil_i18n::tr!("prefs.label_value", label = label.as_str(), value = n.as_str(),);
				doc.set_attr(button, "aria-label", title);
				doc.set_attr(button, "data-v", n.clone());
				feel(doc, root, Feel::Tick);
				if let Some(cell) = model_cell::<M>(doc, root) {
					set(cell.borrow_mut().settings(place), v);
				}
				save_with::<M>(doc, Prefs { root }, place);
				true
			},
			PopupAction::MenuClosed => {
				// Controlled: `open` goes back, so the next press is a fresh
				// edge (the rows it took stand).
				doc.patch_component::<Menu<()>>(menu, MenuProps {
					open:   false,
					spec:   None,
					anchor: button,
				});
				true
			},
			_ => false,
		})
	};
	doc.set_state(menu, ChoiceMenuHandler(handler));
	doc.receive_action::<PopupAction>(menu, on_choice_menu_action);
}

/// The rows of a preferences choice menu: one radio per choice, checked on
/// `now`, answered by its key.
fn choice_rows<T: Copy + PartialEq + 'static>(
	choices: &[(T, String)],
	now: T,
) -> Vec<MenuItemSpec> {
	choices
		.iter()
		.enumerate()
		.map(|(i, (v, n))| {
			MenuItemSpec::Row(MenuRow {
				key: i.to_string(),
				label: n.clone(),
				checked: Some(*v == now),
				radio: true,
				..MenuRow::default()
			})
		})
		.collect()
}

/// The canonical menu of a preferences choice row.
fn choice_menu<T: Copy + PartialEq + 'static>(choices: &[(T, String)], now: T) -> MenuSpec {
	MenuSpec {
		items: choice_rows(choices, now),
		class: Some("pf-menu".to_owned()),
		// The menu takes the keys itself; no row is lit until they move.
		highlight_first: false,
		..MenuSpec::default()
	}
}

/// The choice a [`menu_row`]'s button shows now (`current` until one was
/// picked).
fn get_choice<T: Copy>(doc: &Document, button: NodeId, choices: &[(T, String)], current: T) -> T {
	let shown = doc
		.attr(button, "data-v")
		.and_then(|v| v.text().map(|t| t.into_owned()));
	shown
		.and_then(|s| choices.iter().find(|(_, n)| *n == s).map(|(v, _)| *v))
		.unwrap_or(current)
}

/// A row of buttons; returns the slot.
pub fn actions(doc: &mut Document, prefs: Prefs, sec: NodeId, label: &str, hint: &str) -> NodeId {
	let ctl = row(doc, prefs, sec, label, hint);
	doc.add_class(ctl, "acts");
	ctl
}

/// How a [`keys`] row edits its shortcuts. The handlers get `key`, the
/// app's own name for the row; after one changes the settings the page
/// saves and rebuilds.
pub struct KeyEdit<M, K> {
	/// The row, as the handlers know it.
	pub key:    K,
	/// Removes the row's chord at this index (its × button); `None` shows
	/// no × (a row that always has its one chord).
	pub remove: Option<fn(&mut Document, &mut M, &K, usize)>,
	/// Binds the keys pressed while recording (its + button) to the row:
	/// one chord, or with [`KeyEdit::then`] the chords of a sequence; or
	/// says why it can't, which the recorder shows while it keeps
	/// listening. A modifier pressed and released alone arrives as its tap:
	/// its key with no modifier held ([`Shortcut::recorded`]); its press
	/// alone and a bare Esc (which cancels) never arrive.
	pub add:    fn(&mut Document, &mut M, &K, &[KeyPress]) -> Result<(), String>,
	/// Restores the row's default shortcuts; `None` while they are in
	/// effect. `Some` marks the row changed (dot, Reset button).
	pub reset:  Option<fn(&mut Document, &mut M, &K)>,
	/// Records sequences (⌃B, then %): after each chord the recorder shows
	/// the chords so far, each spelled by this, and waits [`THEN_MS`] for
	/// another before it adds them; a bare ↵ adds them at once. `None` adds
	/// the first chord.
	pub then:   Option<fn(&KeyPress) -> String>,
}

/// An editable shortcut row; returns its control slot.
///
/// `label`, `hint` and each chord's keycaps (a sequence's chords with
/// [`Kbds::THEN`] between them), the first one
/// strongest, each with a × that removes it, then a + that records a new
/// one ([`KeyEdit`]). Search matches the keys too, as keycaps (`⌘T`) or
/// spelled out (`cmd+t`, `ctrl+b>%`), and `words` (more search words, such
/// as the name a settings file binds the row by; may be empty).
pub fn keys<M: PrefsModel, K: Clone + 'static>(
	doc: &mut Document,
	prefs: Prefs,
	sec: NodeId,
	label: &str,
	hint: &str,
	words: &str,
	chords: &[&[&str]],
	edit: KeyEdit<M, K>,
) -> NodeId {
	let KeyEdit { key, remove, add, reset, then } = edit;
	let classes: &[&str] = if reset.is_some() {
		&["pf-key", "changed"]
	} else {
		&["pf-key"]
	};
	let q = key_search(label, hint, words, chords);
	let ctl = searched_row(doc, prefs, sec, label, hint, q, classes);
	let root = prefs.root;
	// The recorder: its aria-label is how an edit finds the row again after
	// the rebuild ([`edited`]); handlers read it when they run.
	let add_btn = doc.create(Tag::Button);
	if let Some(reset) = reset
		&& let Some(row) = doc.parent(ctl)
	{
		let dot = doc.create(Tag::Span);
		doc.add_class(dot, "pf-dot");
		doc.set_attr(dot, "title", stencil_i18n::tr!("prefs.shortcuts_changed"));
		let first = doc.children(row).first().copied();
		doc.insert_before(row, dot, first);
		let reset_btn = doc.create(Tag::Button);
		doc.add_class(reset_btn, "pf-reset");
		doc.set_attr(reset_btn, "title", stencil_i18n::tr!("prefs.shortcuts_restore"));
		doc.set_attr(
			reset_btn,
			"aria-label",
			stencil_i18n::tr!("prefs.shortcuts_restore_for", label = label),
		);
		doc.append(ctl, reset_btn);
		IconHandle::mount(Icon::Undo, doc, reset_btn);
		let key = key.clone();
		doc.on_event(reset_btn, EventKind::Click, move |doc, _| {
			let back = recorder_label(doc, add_btn);
			if let Some(cell) = model_cell::<M>(doc, root) {
				reset(doc, &mut *cell.borrow_mut(), &key);
			}
			edited::<M>(doc, Prefs { root }, &back);
		});
	}
	for (i, &chord) in chords.iter().enumerate() {
		let span = doc.create(Tag::Span);
		doc.add_class(span, "pf-chord");
		doc.append(ctl, span);
		doc.mount_component::<Kbds>(span, Kbds::default().keys(chord));
		let Some(remove) = remove else {
			continue;
		};
		// The chord as written, a sequence's chords spaced (`⌃B %`).
		let mut name = String::new();
		for (j, part) in chord.split(|&k| k == Kbds::THEN).enumerate() {
			if j > 0 {
				name.push(' ');
			}
			part.iter().for_each(|k| name.push_str(k));
		}
		let x_btn = doc.create(Tag::Button);
		doc.add_class(x_btn, "pf-chord-x");
		doc.set_attr(
			x_btn,
			"title",
			stencil_i18n::tr!("prefs.remove_shortcut", name = name.as_str()),
		);
		doc.set_attr(
			x_btn,
			"aria-label",
			stencil_i18n::tr!("prefs.remove_shortcut_from", name = name.as_str(), label = label),
		);
		doc.append(span, x_btn);
		IconHandle::mount(Icon::X, doc, x_btn);
		let key = key.clone();
		doc.on_event(x_btn, EventKind::Click, move |doc, _| {
			let back = recorder_label(doc, add_btn);
			if let Some(cell) = model_cell::<M>(doc, root) {
				remove(doc, &mut *cell.borrow_mut(), &key, i);
			}
			edited::<M>(doc, Prefs { root }, &back);
		});
	}
	doc.add_class(add_btn, "pf-add");
	doc.set_attr(add_btn, "title", stencil_i18n::tr!("prefs.add_shortcut"));
	doc.set_attr(add_btn, "aria-label", stencil_i18n::tr!("prefs.add_shortcut_for", label = label));
	doc.append(ctl, add_btn);
	IconHandle::mount(Icon::Plus, doc, add_btn);
	let rec = doc.create(Tag::Span);
	doc.add_class(rec, "pf-rec");
	doc.append_text(rec, &stencil_i18n::tr!("prefs.shortcut_prompt"));
	doc.append(add_btn, rec);
	bind_activation(doc, add_btn, move |doc| {
		// Space and ↵ recorded in a sequence also activate the button.
		if !doc.has_class(add_btn, "rec") {
			record(doc, root, add_btn, true);
		}
	});
	doc.on_event(add_btn, EventKind::Blur, move |doc, ev| record(doc, root, ev.current, false));
	let up = key.clone();
	doc.on_event(add_btn, EventKind::KeyDown, move |doc, ev| {
		recorded::<M, K>(doc, root, ev, &key, add, then);
	});
	doc.on_event(add_btn, EventKind::KeyUp, move |doc, ev| {
		released::<M, K>(doc, root, ev, &up, add, then);
	});
	ctl
}

/// A [`keys`] row's search text, lowercase: its label and hint, each chord
/// as keycaps and spelled out ([`spell_into`]), then `words`.
fn key_search(label: &str, hint: &str, words: &str, chords: &[&[&str]]) -> String {
	let mut q = format!("{label} {hint} ");
	for (i, chord) in chords.iter().enumerate() {
		if i > 0 {
			q.push(' ');
		}
		chord.iter().for_each(|k| q.push_str(k));
		q.push(' ');
		spell_into(&mut q, chord);
	}
	if !words.is_empty() {
		q.push(' ');
		q.push_str(words);
	}
	stencil_i18n::search_key(&q)
}

/// The aria-label of a [`keys`] row's recorder `add_btn`, by which
/// [`edited`] finds it again after the rebuild.
fn recorder_label(doc: &Document, add_btn: NodeId) -> String {
	doc.attr(add_btn, "aria-label")
		.and_then(|v| v.text())
		.map_or_default(Cow::into_owned)
}

/// Starts (focusing it) or stops shortcut recorder `node` listening; either
/// drops the chords of a sequence it had so far.
fn record(doc: &mut Document, root: NodeId, node: NodeId, on: bool) {
	if let Some(p) = doc.state_mut::<PrefsInner>(root) {
		p.chords.clear();
		p.tap = None;
		p.chord_seq += 1;
	}
	if !doc.contains(node) {
		return;
	}
	doc.toggle_class(node, "rec", on);
	doc.remove_class(node, "bad");
	if let Some(&text) = doc.children(node).last() {
		doc.set_text(text, &stencil_i18n::tr!("prefs.shortcut_prompt"));
	}
	if on {
		doc.focus(node);
	}
}

/// A key pressed on a shortcut recorder: while it listens, every key is
/// its own; Esc alone stops it, a modifier waits for the key (or, pressed
/// alone, for its release: a tap), any other chord is [`taken`].
fn recorded<M: PrefsModel, K: Clone + 'static>(
	doc: &mut Document,
	root: NodeId,
	ev: &mut Event,
	key: &K,
	add: fn(&mut Document, &mut M, &K, &[KeyPress]) -> Result<(), String>,
	then: Option<fn(&KeyPress) -> String>,
) {
	let node = ev.current;
	if !doc.has_class(node, "rec") {
		return;
	}
	let Some(press) = ev.key_press() else {
		return;
	};
	ev.prevent();
	ev.stop();
	if let Some(p) = doc.state_mut::<PrefsInner>(root) {
		p.tap = press.lone_modifier().map(|_| press.clone());
	}
	if press.key.modifier().is_some() {
		return;
	}
	let m = press.mods;
	let bare = !(m.secondary || m.alt || m.shift || m.primary);
	if press.key == Key::Escape && bare {
		record(doc, root, node, false);
		return;
	}
	if press.key == Key::Enter && bare {
		let chords = doc.state_mut::<PrefsInner>(root).and_then(|p| {
			if p.chords.is_empty() {
				None
			} else {
				p.chord_seq += 1;
				Some(std::mem::take(&mut p.chords))
			}
		});
		if let Some(chords) = chords {
			commit(doc, root, node, key, add, &chords);
			return;
		}
	}
	if Shortcut::recorded(&press).is_none() {
		return;
	}
	taken(doc, root, node, key, add, then, press);
}

/// A key released on a shortcut recorder: the modifier pressed alone, going
/// up alone, is a tap, [`taken`] as its key with no modifier held.
fn released<M: PrefsModel, K: Clone + 'static>(
	doc: &mut Document,
	root: NodeId,
	ev: &mut Event,
	key: &K,
	add: fn(&mut Document, &mut M, &K, &[KeyPress]) -> Result<(), String>,
	then: Option<fn(&KeyPress) -> String>,
) {
	let node = ev.current;
	let up = ev.key_press();
	let down = doc.state_mut::<PrefsInner>(root).and_then(|p| p.tap.take());
	let (Some(up), Some(down)) = (up, down) else {
		return;
	};
	if !doc.has_class(node, "rec") || up.key != down.key || up.lone_modifier().is_none() {
		return;
	}
	ev.prevent();
	ev.stop();
	let tap = KeyPress { mods: Modifiers::default(), ..up };
	taken(doc, root, node, key, add, then, tap);
}

/// A chord recorder `node` recorded: goes to [`KeyEdit::add`] at once or,
/// recording sequences ([`KeyEdit::then`]), with the chords after it once
/// [`THEN_MS`] pass without another or ↵ is pressed.
fn taken<M: PrefsModel, K: Clone + 'static>(
	doc: &mut Document,
	root: NodeId,
	node: NodeId,
	key: &K,
	add: fn(&mut Document, &mut M, &K, &[KeyPress]) -> Result<(), String>,
	then: Option<fn(&KeyPress) -> String>,
	press: KeyPress,
) {
	let Some(spell) = then else {
		commit(doc, root, node, key, add, &[press]);
		return;
	};
	let Some((seq, so_far)) = doc.state_mut::<PrefsInner>(root).map(|p| {
		p.chords.push(press);
		p.chord_seq += 1;
		let so_far: Vec<String> = p.chords.iter().map(spell).collect();
		(p.chord_seq, so_far)
	}) else {
		return;
	};
	doc.remove_class(node, "bad");
	if let Some(&text) = doc.children(node).last() {
		doc.set_text(text, &format!("{} …", so_far.join(" ")));
	}
	let key = key.clone();
	doc.after_for(node, THEN_MS, move |doc| {
		let chords = doc.state_mut::<PrefsInner>(root).and_then(|p| {
			if p.chord_seq == seq {
				Some(std::mem::take(&mut p.chords))
			} else {
				None
			}
		});
		if let Some(chords) = chords {
			commit(doc, root, node, &key, add, &chords);
		}
	});
}

/// Adds the chords recorder `node` recorded ([`KeyEdit::add`]): rebuilds
/// the page on success, else shows why on the recorder, which keeps
/// listening.
fn commit<M: PrefsModel, K>(
	doc: &mut Document,
	root: NodeId,
	node: NodeId,
	key: &K,
	add: fn(&mut Document, &mut M, &K, &[KeyPress]) -> Result<(), String>,
	chords: &[KeyPress],
) {
	if !doc.contains(node) {
		return;
	}
	let Some(cell) = model_cell::<M>(doc, root) else {
		return;
	};
	let res = {
		let mut m = cell.borrow_mut();
		add(doc, &mut *m, key, chords)
	};
	match res {
		Ok(()) => {
			let recorder = recorder_label(doc, node);
			edited::<M>(doc, Prefs { root }, &recorder);
		},
		Err(why) => {
			doc.add_class(node, "bad");
			if let Some(&text) = doc.children(node).last() {
				doc.set_text(text, &why);
			}
		},
	}
}

/// A [`keys`] row changed the settings: saves them, rebuilds the page and
/// puts focus back on the row, on its recorder (aria-label `recorder`).
fn edited<M: PrefsModel>(doc: &mut Document, prefs: Prefs, recorder: &str) {
	refresh(doc, prefs);
	save_with::<M>(doc, prefs, M::OWN);
	let found = doc.query_all(".pf-add").ok().and_then(|nodes| {
		nodes.into_iter().find(|&n| {
			doc.attr(n, "aria-label")
				.and_then(|v| v.text())
				.is_some_and(|l| l == recorder)
		})
	});
	if let Some(node) = found {
		doc.focus(node);
	}
}

/// Appends keycaps with their modifiers spelled out (`cmd+shift+t`), a
/// sequence's chords `>`-joined (`ctrl+b>%`).
fn spell_into(out: &mut String, keys: &[&str]) {
	for (i, chord) in keys.split(|&key| key == Kbds::THEN).enumerate() {
		if i > 0 {
			out.push('>');
		}
		for (j, &key) in chord.iter().enumerate() {
			if j > 0 {
				out.push('+');
			}
			out.push_str(match key {
				"⌃" => "ctrl",
				"⌥" => "opt",
				"⇧" => "shift",
				"⌘" => "cmd",
				key => key,
			});
		}
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Document, Tag};

	use super::{Steps, filter, matches, split_hint, terms, typed_step};

	#[test]
	fn a_stacked_hint_keeps_its_first_sentence_and_footnotes_the_rest() {
		assert_eq!(
			split_hint("Splits always start here. Empty runs your login shell (zsh)."),
			("Splits always start here.", "Empty runs your login shell (zsh).")
		);
		assert_eq!(split_hint("One sentence only."), ("One sentence only.", ""));
		// Not after an abbreviation or before a lowercase word.
		assert_eq!(split_hint("Use e.g. Vim. then more"), ("Use e.g. Vim. then more", ""));
		assert_eq!(split_hint(""), ("", ""));
	}

	#[test]
	fn a_typed_step_is_clamped_and_snapped() {
		let steps = Steps::new(100, 5000, 100).unit("ms");
		assert_eq!(typed_step("1240", &steps), Some(1200));
		assert_eq!(typed_step("1250 ms", &steps), Some(1300));
		assert_eq!(typed_step("9", &steps), Some(100));
		assert_eq!(typed_step("99999", &steps), Some(5000));
		assert_eq!(typed_step("-5", &steps), Some(100));
		assert_eq!(typed_step("ms", &steps), None);
	}

	#[test]
	fn stepper_labels_name_the_minimum() {
		let steps = Steps::new(0, 60, 1).unit("min").zero("Off");
		assert_eq!(steps.label(0), "Off");
		assert_eq!(steps.label(5), "5 min");
		assert_eq!(Steps::new(8, 24, 1).label(8), "8");

		let localized = Steps::new(0, 60, 1)
			.unit(String::from("分"))
			.zero(String::from("オフ"));
		assert_eq!(localized.label(0), "オフ");
		assert_eq!(localized.label(5), "5 分");
	}

	#[test]
	fn every_word_of_the_query_must_match() {
		let t = terms("  Tab  ORIENT ");
		assert!(matches("tab orientation where the tab list sits", &t));
		assert!(!matches("tab bar", &t));
		assert!(matches("anything", &terms("")));
	}

	/// A search result page: `(section title, [row texts])` → the document.
	fn page(doc: &mut Document, root: stencil_ui::NodeId, sections: &[(&str, &[&str])]) {
		let part = doc.create(Tag::Section);
		doc.add_class(part, "pf-part");
		let body = doc.create(Tag::Div);
		doc.add_class(body, "pf-part-b");
		doc.append(part, body);
		doc.append(root, part);
		for (title, rows) in sections {
			let sec = doc.create(Tag::Section);
			doc.add_class(sec, "pf-sec");
			doc.set_attr(sec, "data-q", stencil_i18n::search_key(title));
			let list = doc.create(Tag::Div);
			doc.add_class(list, "pf-rows");
			doc.append(sec, list);
			doc.append(body, sec);
			for text in *rows {
				let row = doc.create(Tag::Div);
				doc.add_class(row, "pf-row");
				doc.set_attr(row, "data-q", stencil_i18n::search_key(text));
				doc.append(list, row);
			}
			// Non-row content (a gallery) only survives a section match.
			let extra = doc.create(Tag::Div);
			doc.append(list, extra);
		}
	}

	/// The `data-q` of every row under `node` no `hidden` hides.
	fn shown(doc: &Document, node: stencil_ui::NodeId) -> Vec<String> {
		if doc.attr(node, "hidden").is_some() {
			return Vec::new();
		}
		if doc.has_class(node, "pf-row") {
			return vec![super::search_text(doc, node)];
		}
		doc.children(node)
			.iter()
			.flat_map(|&n| shown(doc, n))
			.collect()
	}

	#[test]
	fn turkish_search_finds_the_same_rows_for_uppercase_and_lowercase() {
		stencil_i18n::with_locale(stencil_i18n::Locale::parse("tr-TR").unwrap(), || {
			let mut doc = Document::new();
			let root = doc.body();
			page(&mut doc, root, &[("Görünüm", &["Yazı tipi", "İmleç", "Renkler"])]);
			for query in ["yazı tipi", "YAZI TİPİ", "yazi tipi"] {
				assert_eq!(filter(&mut doc, root, &terms(query)), 1);
				assert_eq!(shown(&doc, root), [stencil_i18n::search_key("Yazı tipi")]);
			}
			assert_eq!(filter(&mut doc, root, &terms("imleç")), 1);
		});
	}

	#[test]
	fn search_shows_matching_rows_whole_matching_sections_and_hides_empty_pages() {
		let mut doc = Document::new();
		let root = doc.body();
		page(&mut doc, root, &[
			("Theme", &["Appearance system light dark"][..]),
			("Interface", &["Layout", "Tab orientation"][..]),
		]);
		page(&mut doc, root, &[("Shell", &["Agent command"][..])]);
		let shell = doc.children(root)[1];
		assert_eq!(filter(&mut doc, root, &terms("tab")), 1);
		assert_eq!(shown(&doc, root), ["tab orientation"]);
		assert!(doc.attr(shell, "hidden").is_some(), "the page without hits hides");
		assert_eq!(filter(&mut doc, root, &terms("interface")), 2, "a whole section counts its rows");
		assert_eq!(
			shown(&doc, root),
			["layout", "tab orientation"],
			"a matching section shows whole, rows the last query hid too"
		);
		assert_eq!(filter(&mut doc, root, &terms("nothing here")), 0);
		assert!(shown(&doc, root).is_empty());
		assert_eq!(filter(&mut doc, root, &terms("a")), 4, "a broader query shows what was hidden");
		assert_eq!(shown(&doc, root), [
			"appearance system light dark",
			"layout",
			"tab orientation",
			"agent command"
		]);
	}

	/// The keyboard model (module docs) on a sheet with two pages.
	mod keys {
		use std::{borrow::Cow, cell::RefCell, rc::Rc};

		use stencil_i18n::{Locale, active_locale, pseudo_localize, with_locale};
		use stencil_icons::Icon;
		use stencil_ui::{
			Document, InputEvent, Key, Modifiers, NodeId, Pointer, PointerButton, ScrollBehavior,
			ScrollBlock, Tag,
			css::{ClipShape, Length, Property, Value},
		};

		use super::super::{
			Form, Group, Options, Page, Prefs, PrefsAction, PrefsModel, PrefsPolicy, Steps, back,
			find, font, list, mount_model, nav_rows, section, segmented, set_query, set_stacked,
			set_wide, show, stepper_input, switch, switch_input, sync,
		};
		use crate::components::{FontKind, FontPicker};

		#[derive(Clone, Copy, Debug, PartialEq, Eq)]
		enum P {
			One,
			Two,
		}

		fn fixture(text: &'static str) -> Cow<'static, str> {
			if active_locale() == Locale::EN_XA {
				pseudo_localize(text, false).into()
			} else {
				text.into()
			}
		}

		impl Page for P {
			type Icon = Icon;

			fn title(self) -> Cow<'static, str> {
				match self {
					Self::One => fixture("One"),
					Self::Two => fixture("Two"),
				}
			}

			fn icon(self) -> Icon {
				Icon::Check
			}

			fn headline(self) -> Cow<'static, str> {
				self.title()
			}

			fn lead(self) -> Cow<'static, str> {
				fixture("Lead copy")
			}
		}

		#[derive(Default)]
		struct Settings {
			wrap:  bool,
			mode:  u8,
			extra: bool,
			font:  String,
			size:  i64,
		}

		#[derive(Default)]
		struct Model {
			settings: Settings,
			/// Something building page Two opens that the key reads (a
			/// repository a page shows).
			opened:   bool,
		}

		impl PrefsModel for Model {
			type Key = (bool, bool);
			type Page = P;
			type Place = ();
			type Settings = Settings;

			const OWN: () = ();

			fn settings(&mut self, (): ()) -> &mut Settings {
				&mut self.settings
			}

			fn save_settings(&mut self, _doc: &mut Document, (): ()) {}

			fn place(&mut self, _doc: &mut Document, _: NodeId, _: &dyn Fn(&mut Settings)) {}

			// Turning Wrap on adds a row: the page rebuilds.
			fn key(&self, _doc: &Document, _prefs: Prefs) -> (bool, bool) {
				(self.settings.wrap, self.opened)
			}

			fn groups(&self) -> Vec<Group<P>> {
				vec![Group::new(fixture("App"), vec![P::One, P::Two])]
			}

			fn build(&mut self, doc: &mut Document, prefs: Prefs, page: P) {
				let sec = section(doc, prefs, "Text");
				if page == P::Two {
					self.opened = true;
					switch(doc, prefs, self, sec, "Extra", "", |s| s.extra, |s, v| s.extra = v);
					// Sections enough to reach far past the view.
					for i in 0..40 {
						let sec = section(doc, prefs, &format!("Block {i}"));
						let label = format!("Row {i}");
						switch(doc, prefs, self, sec, &label, "", |s| s.extra, |s, v| s.extra = v);
					}
					return;
				}
				if self.settings.wrap {
					switch(doc, prefs, self, sec, "Margin", "", |s| s.extra, |s, v| s.extra = v);
				}
				// Stacked only, keeping the sheet's keyboard rows as they are.
				if prefs.stacked(doc) {
					let picker = FontPicker { kind: FontKind::Mono, list: false };
					let get = |s: &Settings| s.font.clone();
					let ctl =
						font(doc, prefs, self, sec, "Font", "", "", picker, get, |s, v| s.font = v);
					let steps = Steps::new(8, 24, 1);
					stepper_input(doc, prefs, self, ctl, "Size", |s| s.size, |s, v| s.size = v, steps);
					switch_input(doc, prefs, self, ctl, "Bold", |s| s.extra, |s, v| s.extra = v);
				}
				switch(doc, prefs, self, sec, &fixture("Wrap"), "", |s| s.wrap, |s, v| s.wrap = v);
				let modes = [(0, "A"), (1, "B"), (2, "C")];
				segmented(doc, prefs, self, sec, "Mode", "", &modes, |s| s.mode, |s, v| s.mode = v);
			}
		}

		fn key(doc: &mut Document, key: Key) {
			let mods = Modifiers::default();
			doc.handle_input(InputEvent::KeyDown {
				key,
				mods,
				repeat: false,
				physical: Default::default(),
			});
			doc.handle_input(InputEvent::KeyUp { key, mods, physical: Default::default() });
			doc.update(0.0);
		}

		/// The focused element's `data-q` (a row's label), else its tag.
		fn at(doc: &Document) -> String {
			let f = doc.focused().expect("focus stays in the page");
			doc.attr(f, "data-q")
				.and_then(|v| v.text().map(|t| t.trim().to_owned()))
				.unwrap_or_else(|| format!("{:?}", doc.node(f).tag()))
		}

		fn mounted() -> (Document, Prefs, Rc<RefCell<Model>>, NodeId) {
			let mut doc = Document::new();
			let model = Rc::new(RefCell::new(Model::default()));
			crate::install(&mut doc, &[&crate::testing::GEIST]);
			doc.set_viewport(500.0, 700.0, 1.0);
			let body = doc.body();
			let outside = doc.create(Tag::Button);
			doc.append(body, outside);
			let opts = Options { title: "Settings".into(), search: true, form: Form::Sheet };
			let prefs = mount_model(&mut doc, body, opts, Rc::clone(&model));
			let root = prefs.root();
			doc.set_style(root, "position:absolute;inset:0");
			(doc, prefs, model, outside)
		}

		fn open() -> (Document, Prefs, Rc<RefCell<Model>>, NodeId) {
			let (mut doc, prefs, model, outside) = mounted();
			show(&mut doc, prefs, P::One);
			doc.update(0.0);
			assert!(super::super::focus_search(&mut doc, prefs));
			(doc, prefs, model, outside)
		}

		#[test]
		fn opening_with_pending_policy_delivers_navigation_and_close_to_the_host() {
			let (mut doc, prefs, ..) = mounted();
			let root = prefs.root();
			let actions = Rc::new(RefCell::new(Vec::new()));
			let received = Rc::clone(&actions);
			doc.on_action::<PrefsAction>(root, move |_, action| {
				received.borrow_mut().push(action.clone());
				true
			});

			// Tern provides its current layout immediately before opening
			// Settings.
			doc.provide(root, PrefsPolicy { wide: true, ..Default::default() });
			show(&mut doc, prefs, P::One);
			doc.update(0.0);
			assert!(prefs.wide(&doc));
			assert!(super::super::focus_search(&mut doc, prefs));
			key(&mut doc, Key::Down);
			assert_eq!(at(&doc), "wrap");
			assert!(matches!(&actions.borrow()[..], [PrefsAction::Showing(_), PrefsAction::Clearing]));

			key(&mut doc, Key::Right);
			assert_eq!(prefs.page::<P>(&doc), Some(P::Two));
			assert_eq!(at(&doc), "extra");

			// A change while open rebuilds from the retained render itself.
			actions.borrow_mut().clear();
			doc.provide(root, PrefsPolicy { stacked: true, ..Default::default() });
			doc.update(0.0);
			assert!(prefs.stacked(&doc));
			super::super::focus(&mut doc, prefs);
			key(&mut doc, Key::Escape);
			assert!(prefs.listing(&doc));
			assert!(super::super::focus_search(&mut doc, prefs));
			doc.handle_input(InputEvent::Text("wrap".into()));
			doc.update(0.0);
			assert_eq!(prefs.query(&doc), "wrap");
			key(&mut doc, Key::Escape);
			assert!(prefs.query(&doc).is_empty());
			assert!(prefs.listing(&doc));
			key(&mut doc, Key::Escape);
			assert!(!prefs.is_open(&doc));
			let actions = actions.borrow();
			assert_eq!(actions.first(), Some(&PrefsAction::Clearing));
			assert!(actions.contains(&PrefsAction::Query("wrap".into())));
			assert_eq!(actions.last(), Some(&PrefsAction::Closed));
		}

		#[test]
		fn changing_locale_rebuilds_preferences_and_the_search_index() {
			let (mut doc, prefs, ..) = with_locale(Locale::EN, open);
			let pf_doc = prefs.doc(&doc);
			let groups = prefs.groups(&doc);
			let search = prefs.search(&doc).expect("a search field");
			let row = find(&doc, pf_doc, "pf-row").expect("the Wrap row");

			with_locale(Locale::EN_XA, || {
				sync(&mut doc, prefs);
				doc.update(0.0);
				assert!(!doc.contains(row));
				for (root, class, text) in [
					(groups, "nav-head", "App"),
					(groups, "lbl", "One"),
					(pf_doc, "pf-title", "One"),
					(pf_doc, "pf-lead", "Lead copy"),
					(pf_doc, "pf-row", "Wrap"),
				] {
					let node = find(&doc, root, class).expect("translated content");
					assert!(doc.text_content(node).contains(fixture(text).as_ref()));
				}
				let placeholder = doc.attr(search, "placeholder").and_then(|attr| attr.text());
				assert_eq!(placeholder, Some(stencil_i18n::tr!("prefs.search")));

				set_query(&mut doc, prefs, &fixture("Wrap"));
				doc.update(0.0);
				let none = find(&doc, pf_doc, "pf-none").expect("an empty state");
				assert!(doc.attr(none, "hidden").is_some());
			});
			with_locale(Locale::EN, || {
				sync(&mut doc, prefs);
				doc.update(0.0);
				let none = find(&doc, pf_doc, "pf-none").expect("a rebuilt empty state");
				assert!(doc.attr(none, "hidden").is_none());
			});
		}

		#[test]
		fn reopening_settings_cancels_only_the_old_exit() {
			let (mut doc, prefs, _, outside) = open();
			let root = prefs.root();
			// As in a host sheet, keep the closed page laid out during
			// its exit. `display: none` cancels CSS clocks outright.
			doc.add_sheet(
				"exit",
				".pf.sheet.leaving { display: flex; transition: opacity 630ms linear; opacity: 0 }",
			);
			doc.update(0.0);
			super::super::close(&mut doc, prefs);
			assert!(doc.attr(root, "inert").is_some());
			doc.update(16.0);

			doc.update(250.0);
			assert!(doc.is_exiting(root));
			assert!(doc.focused().is_none());
			doc.focus(outside);
			show(&mut doc, prefs, P::One);
			assert!(!doc.is_exiting(root));
			assert!(doc.attr(root, "inert").is_none());
			doc.update(300.0);
			assert_eq!(doc.focused(), Some(outside));
			super::super::close(&mut doc, prefs);
			doc.update(316.0);
			doc.update(650.0);
			assert!(doc.has_class(root, "leaving"), "the first exit cannot hide the second");

			doc.update(960.0);
			doc.update(976.0);
			assert!(!doc.has_class(root, "leaving"), "the sheet's transition ended it");
			assert!(doc.attr(root, "inert").is_none());
			assert_eq!(doc.focused(), Some(outside));
		}

		#[test]
		fn arrows_walk_rows_enter_acts_and_focus_survives_rebuilds() {
			let (mut doc, prefs, model, outside) = open();
			key(&mut doc, Key::Down);
			assert_eq!(at(&doc), "wrap", "↓ from the search field: the first row");
			key(&mut doc, Key::Down);
			assert_eq!(at(&doc), "mode");
			key(&mut doc, Key::Enter);
			assert_eq!(model.borrow().settings.mode, 1, "⏎ takes the segmented row's next option");
			assert_eq!(at(&doc), "mode", "and focus stays on the row");
			key(&mut doc, Key::Up);
			key(&mut doc, Key::Space);
			assert!(model.borrow().settings.wrap, "Space flips the switch row");
			assert_eq!(at(&doc), "wrap", "the rebuild (a Margin row appeared) keeps the row");
			key(&mut doc, Key::Up);
			assert_eq!(at(&doc), "margin");
			key(&mut doc, Key::Up);
			assert_eq!(doc.focused(), prefs.search(&doc), "↑ from the first row: search");

			key(&mut doc, Key::Down);
			key(&mut doc, Key::Right);
			assert_eq!(prefs.page::<P>(&doc), Some(P::Two), "→ on a row: the next page");
			assert_eq!(at(&doc), "extra", "focus lands on its first row");
			key(&mut doc, Key::Tab);
			assert_eq!(at(&doc), "Some(Button)", "Tab from a row: its control");
			key(&mut doc, Key::Escape);
			assert_eq!(at(&doc), "extra", "Esc in a row's control: back to the row");

			for _ in 0..8 {
				key(&mut doc, Key::Tab);
				assert_ne!(doc.focused(), Some(outside), "Tab never leaves the page");
			}
			doc.focus(prefs.search(&doc).expect("a search field"));
			key(&mut doc, Key::Escape);
			assert!(!prefs.is_open(&doc), "Esc on an empty search closes");
		}

		#[test]
		fn a_rebuild_leaves_the_page_scrolled_where_the_reader_left_it() {
			let (mut doc, prefs, model, _) = open();
			show(&mut doc, prefs, P::Two);
			doc.update(0.0);
			assert!(super::super::focus_search(&mut doc, prefs));
			key(&mut doc, Key::Down);
			// Focus on the first row, then on its control (as a click leaves it).
			for tab in [false, true] {
				if tab {
					key(&mut doc, Key::Tab);
				}
				let row = find(&doc, prefs.doc(&doc), "pf-row").expect("the Extra row");
				let scroll = prefs.scroll(&doc);
				doc.scroll_to(scroll, 0.0, 800.0, ScrollBehavior::Instant);
				doc.update(0.0);
				let top = doc.node(scroll).scroll[1];
				assert!(top > 0.0, "scrolled past the focused row");

				let wrap = model.borrow().settings.wrap;
				model.borrow_mut().settings.wrap = !wrap;
				sync(&mut doc, prefs);
				doc.update(0.0);
				assert!(!doc.contains(row), "the key changed: the page rebuilt");
				assert_eq!(doc.node(scroll).scroll[1], top, "the page stays where it was scrolled");
				let row = find(&doc, prefs.doc(&doc), "pf-row").expect("the rebuilt Extra row");
				let focused = doc.focused().expect("focus stays in the page");
				assert!(
					focused == row || doc.ancestors(focused).any(|a| a == row),
					"focus returns to the same row"
				);
				assert_eq!(focused == row, !tab, "and to the same part of it");
			}
		}

		#[test]
		fn a_page_opening_what_its_key_reads_is_built_once() {
			let (mut doc, prefs, ..) = open();
			show(&mut doc, prefs, P::Two);
			let pf_doc = prefs.doc(&doc);
			let row = find(&doc, pf_doc, "pf-row").expect("page Two's first row");
			sync(&mut doc, prefs);
			assert!(doc.contains(row), "the next sync keeps the page it just built");
		}

		#[test]
		fn end_reaches_the_last_search_result_however_far() {
			let (mut doc, prefs, ..) = open();
			set_query(&mut doc, prefs, "row 1");
			set_query(&mut doc, prefs, "row");
			key(&mut doc, Key::Down);
			let sections = doc.query_all(".pf-part .pf-sec").expect("a valid selector");
			let &last = sections.last().expect("results");
			doc.update(0.0);
			assert!(doc.skips_contents(last), "the last result section is far from view");
			key(&mut doc, Key::End);
			assert_eq!(at(&doc), "row 39", "End: the last result, which the last query showed");
			key(&mut doc, Key::Up);
			assert_eq!(at(&doc), "row 38");
		}

		#[test]
		fn a_stacked_sheet_lists_pushes_pages_and_goes_back() {
			let (mut doc, prefs, ..) = open();
			set_stacked(&mut doc, prefs, true);
			list(&mut doc, prefs);
			assert!(prefs.stacked(&doc) && prefs.listing(&doc), "list: the page list");
			show(&mut doc, prefs, P::Two);
			assert!(!prefs.listing(&doc), "a row pushes its page");
			back(&mut doc, prefs);
			assert!(prefs.listing(&doc), "back from a page: the list");
			assert_eq!(prefs.page::<P>(&doc), Some(P::Two), "the page stays selected underneath");
			set_query(&mut doc, prefs, "wrap");
			back(&mut doc, prefs);
			assert_eq!(prefs.query(&doc), "", "back over results clears the query");
			assert!(prefs.is_open(&doc) && prefs.listing(&doc), "and only that");
			back(&mut doc, prefs);
			assert!(!prefs.is_open(&doc), "back on the list closes");
		}

		#[test]
		fn a_wide_sheet_walks_its_pages_as_a_column_and_stacking_wins() {
			let (mut doc, prefs, ..) = open();
			set_wide(&mut doc, prefs, true);
			sync(&mut doc, prefs);
			doc.update(0.0);
			let pf_doc = prefs.doc(&doc);
			assert!(find(&doc, pf_doc, "pf-eyebrow").is_none(), "the page's name is its only header");
			let tab = find(&doc, prefs.groups(&doc), "on").expect("the open page's tab");
			doc.focus(tab);
			key(&mut doc, Key::Down);
			assert_eq!(prefs.page::<P>(&doc), Some(P::Two), "↓ on a page: the next page");
			key(&mut doc, Key::Up);
			assert_eq!(prefs.page::<P>(&doc), Some(P::One), "↑: the previous one");
			key(&mut doc, Key::Down);
			key(&mut doc, Key::Down);
			assert_eq!(at(&doc), "extra", "↓ past the last page: the document's first row");

			set_stacked(&mut doc, prefs, true);
			sync(&mut doc, prefs);
			doc.update(0.0);
			assert!(!prefs.wide(&doc), "a stacked sheet is never wide");
			assert!(!doc.has_class(prefs.root(), "wide"));
		}

		/// A wide sheet whose second page was just clicked, with the first
		/// open.
		fn second_page_clicked() -> (Document, Prefs) {
			let (mut doc, prefs, ..) = open();
			set_wide(&mut doc, prefs, true);
			sync(&mut doc, prefs);
			doc.update(0.0);
			let row = nav_rows(&doc, prefs.groups(&doc))[1];
			let (x, y) = doc.rect(row).raw().center().into();
			let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
			let button = PointerButton::Primary;
			doc.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
			doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
			doc.update(0.0);
			doc.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
			doc.update(0.0);
			assert_eq!(prefs.page::<P>(&doc), Some(P::Two));
			(doc, prefs)
		}

		#[test]
		fn the_plates_edge_wipes_a_clicked_pages_tint_away() {
			let (mut doc, prefs) = second_page_clicked();
			let groups = prefs.groups(&doc);
			let plate = find(&doc, groups, "pf-plate").expect("the plate");
			let wake = find(&doc, groups, "pf-wake").expect("the tint");
			let row = doc.rect(nav_rows(&doc, groups)[1]).raw();
			assert_eq!(doc.rect(wake).raw(), row, "over the clicked row at once");
			for ms in [20.0, 80.0, 160.0] {
				doc.update(ms);
				let style = doc.node(wake).style();
				let Value::ClipPath(clip) = style.computed.get(Property::ClipPath) else {
					panic!("the tint is cropped");
				};
				let Some(ClipShape::Inset(inset)) = &clip.shape else {
					panic!("by an inset");
				};
				let Length::Px(top) = inset.top else {
					panic!("in px");
				};
				let edge = doc.rect_now(plate).raw().bottom();
				assert!((row.y + top - edge).abs() < 0.5, "{ms} ms: tint from {top}, plate to {edge}");
				assert!(top < row.h, "{ms} ms: some of it still shows");
			}
		}

		#[test]
		fn an_arrow_key_mid_travel_takes_no_tint_along() {
			let (mut doc, prefs) = second_page_clicked();
			let wake = find(&doc, prefs.groups(&doc), "pf-wake").expect("the tint");
			let clip = |doc: &Document| {
				let style = doc.node(wake).style();
				style.computed.get(Property::ClipPath).clone()
			};
			doc.update(80.0);
			let wiping = clip(&doc);
			let mods = Modifiers::default();
			doc.handle_input(InputEvent::KeyDown {
				key: Key::Up,
				mods,
				repeat: false,
				physical: Default::default(),
			});
			doc.update(80.0);
			assert_eq!(prefs.page::<P>(&doc), Some(P::One));
			let hidden = clip(&doc);
			assert_ne!(hidden, wiping, "the click's wipe ended");
			doc.update(160.0);
			assert_eq!(clip(&doc), hidden, "and nothing crops the tint on the new row");
			doc.update(5000.0);
			assert_eq!(clip(&doc), hidden, "which stays as it is at rest");
		}

		#[test]
		fn focus_in_the_nav_follows_a_page_opened_from_elsewhere() {
			let (mut doc, prefs, ..) = open();
			set_wide(&mut doc, prefs, true);
			sync(&mut doc, prefs);
			doc.update(0.0);
			let rows = nav_rows(&doc, prefs.groups(&doc));
			doc.focus(rows[0]);
			show(&mut doc, prefs, P::Two);
			doc.update(0.0);
			assert_eq!(doc.focused(), find(&doc, prefs.groups(&doc), "on"));
			key(&mut doc, Key::Up);
			assert_eq!(prefs.page::<P>(&doc), Some(P::One), "↑ goes on from the open page");
		}

		#[test]
		fn a_short_wide_sheet_scrolls_its_pages_between_a_still_header_and_foot() {
			let (mut doc, prefs, ..) = open();
			let groups = prefs.groups(&doc);
			let nav = doc.parent(groups).expect("the nav");
			let foot = doc.create(Tag::Div);
			doc.append(nav, foot);
			doc.set_style(foot, "flex:none;height:20px;margin-top:auto");
			doc.set_viewport(900.0, 180.0, 1.0);
			set_wide(&mut doc, prefs, true);
			sync(&mut doc, prefs);
			doc.update(0.0);
			let still = [
				find(&doc, nav, "pf-brand").expect("the header"),
				find(&doc, nav, "pf-search").expect("the search field"),
				foot,
			];
			let before = still.map(|n| doc.rect(n).raw());
			assert!(before[2].y + before[2].h <= 180.0, "the foot shows without scrolling");

			show(&mut doc, prefs, P::Two);
			doc.update(0.0);
			assert_eq!(still.map(|n| doc.rect(n).raw()), before, "header, search and foot stay put");
			let row = find(&doc, groups, "on").expect("the open page's row");
			let row = doc.rect(row).raw();
			assert!(
				row.y >= before[1].y + before[1].h && row.y + row.h <= before[2].y,
				"the last page scrolls into view between them"
			);
		}

		/// A stacked font row's size stepper steps the size alone; a tap on
		/// the row itself pushes the family's editor.
		#[test]
		fn a_stacked_font_rows_stepper_never_pushes_its_editor() {
			let (mut doc, prefs, model, _) = open();
			model.borrow_mut().settings.size = 12;
			set_stacked(&mut doc, prefs, true);
			show(&mut doc, prefs, P::One);
			doc.update(0.0);
			let editing = |doc: &Document| find(doc, prefs.doc(doc), "pf-edit").is_some();
			let step = find(&doc, prefs.doc(&doc), "pf-step").expect("the size stepper");
			let row = doc
				.parent(doc.parent(step).expect("its control"))
				.expect("the font row");
			let [_, value, plus] = doc.children(step)[..] else {
				panic!("− value +");
			};

			doc.click(plus);
			doc.update(0.0);
			assert_eq!(model.borrow().settings.size, 13, "+ stepped the size");
			assert!(!editing(&doc), "and left the editor shut");
			doc.click(value);
			doc.update(0.0);
			assert!(!editing(&doc), "so did a tap on the value");

			doc.click(row);
			doc.update(0.0);
			assert!(editing(&doc), "a tap on the row pushes the editor");
		}

		/// A switch beside a stacked font row's field flips alone; a tap on the
		/// row pushes the family's editor and leaves the switch.
		#[test]
		fn a_stacked_font_rows_switch_and_editor_keep_apart() {
			let (mut doc, prefs, model, _) = open();
			set_stacked(&mut doc, prefs, true);
			show(&mut doc, prefs, P::One);
			doc.update(0.0);
			let editing = |doc: &Document| find(doc, prefs.doc(doc), "pf-edit").is_some();
			let switch = find(&doc, prefs.doc(&doc), "beside").expect("the switch");
			let row = doc
				.parent(doc.parent(switch).expect("its control"))
				.expect("the font row");

			doc.click(switch);
			doc.update(0.0);
			assert!(model.borrow().settings.extra, "the tap flipped it");
			assert!(!editing(&doc), "and left the editor shut");

			doc.click(row);
			doc.update(0.0);
			assert!(model.borrow().settings.extra, "the row's tap left the switch");
			assert!(editing(&doc), "and pushed the editor");
		}

		/// A stacked font editor lists every family there is, however many,
		/// and lays out (so loads the fonts of) only the rows near view.
		#[test]
		fn a_stacked_font_editor_lists_every_family_and_loads_those_in_view() {
			let (mut doc, prefs, model, _) = open();
			let face = include_bytes!("../../../theme-geist/fonts/Excalifont-Regular.ttf");
			for i in 0..120 {
				doc.fonts
					.add_face_data(&format!("Zz {i:03}"), face.as_slice(), (400.0, 400.0), false)
					.expect("a font");
			}
			model.borrow_mut().settings.font = "Zz 000".into();
			set_stacked(&mut doc, prefs, true);
			show(&mut doc, prefs, P::One);
			doc.update(0.0);
			let row = doc.query_all(".pf-link").expect("a valid selector")[0];
			doc.click(row);
			doc.update(0.0);

			let rows = doc.query_all(".pf-pick-s").expect("a valid selector");
			assert_eq!(rows.len(), doc.fonts.families().len(), "every family is listed");
			let last = *rows
				.iter()
				.find(|&&row| doc.text_content(row) == "Zz 119")
				.expect("the last family added");
			assert!(!doc.skips_contents(rows[0]), "the first row shows");
			assert!(doc.skips_contents(last), "a row far below waits");

			let input = doc.query_all(".pf-edit .pf-in").expect("a valid selector")[0];
			doc.focus(input);
			doc.select_input_range(input, 0, "Zz 000".len());
			doc.handle_input(InputEvent::Text("Zz 11".into()));
			doc.update(0.0);
			let found = doc.query_all(".pf-pick-s").expect("a valid selector");
			// The ten starting with it, then the looser `Zz 011` and `Zz 101`.
			assert_eq!(found.len(), 12, "typing filters");
			assert_eq!(found[9], last);
			assert!(!doc.skips_contents(last), "a match moved up shows");

			doc.select_input_range(input, 0, "Zz 11".len());
			doc.handle_input(InputEvent::Text("Zz 000".into()));
			doc.update(0.0);
			let last = *doc
				.query_all(".pf-pick-s")
				.expect("a valid selector")
				.iter()
				.find(|&&row| doc.text_content(row) == "Zz 119")
				.expect("a listed name lists every family again");
			doc.scroll_into_view(last, ScrollBlock::Nearest);
			doc.update(0.0);
			assert!(!doc.skips_contents(last), "scrolled to, it shows");
			doc.click(last);
			doc.update(0.0);
			assert_eq!(model.borrow().settings.font, "Zz 119", "and a tap picks it");
		}

		#[test]
		fn typing_on_a_row_searches() {
			let (mut doc, prefs, ..) = open();
			key(&mut doc, Key::Down);
			key(&mut doc, Key::Char('m'));
			assert_eq!(prefs.query(&doc), "m");
			assert_eq!(doc.focused(), prefs.search(&doc));
		}

		#[test]
		fn prefs_host_sheet_parses() {
			let (_, errors) = stencil_ui::css::parse_stylesheet(
				super::super::PREFS_HOST_SHEET.css,
				super::super::PREFS_HOST_SHEET.name,
			);
			assert!(errors.is_empty(), "{}: {errors:?}", super::super::PREFS_HOST_SHEET.name);
		}
	}
}
