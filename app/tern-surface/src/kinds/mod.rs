//! One module per family of kinds (`docs/src/elements/`).
//!
//! Each module has
//! `render(cx, node, m, pass)` for its kinds; the ones listed below also
//! have `fit(cx, node, m)` (runs after layout when [`Mounted::fit`] says)
//! and `unmount(ui, m)` (releases what dropping the element does not).
//!
//! Contract for a kind's `render`:
//! - `m.el` is the node's element (`.sf.sf-<kind>`, common props applied by the
//!   view). Build inside it on `pass.first`; otherwise patch: the view calls a
//!   kind that does not own its children only when the node's own props or text
//!   are newer than what it shows, so it never gates on [`Pass::props`], and
//!   keys any cache it keeps by the node's revision. Never `set_style` on
//!   `m.el` (inline style there is the common props'); classes, attributes and
//!   `ui.style(el).set(…)` are fine, but the common props replace that inline
//!   style on every props pass, so a value set there restyles whatever reads it
//!   each time: set one many descendants read (a gutter width) on a child the
//!   kind owns.
//! - Container kinds set `m.slot` (default `m.el`) and the view reconciles
//!   children into it after `render`.
//! - Kinds that own their children ([`Children::Own`]) are rendered on every
//!   change below them, call [`Cx::child`] for the children they show and set
//!   `m.kids` to exactly those ids; the view drops the rest.
//! - Kind state lives in `m.state::<T>()`.

use stencil_term::{Kind, Node};
use stencil_ui::{Document, NodeId, Tag};

use crate::view::{Cx, Mounted, Pass};

pub mod ask_phone;
pub mod ask_swipe;
pub mod attachment;
pub mod avatar;
pub mod block;
pub mod breadcrumb;
pub mod button;
pub mod buttons;
pub mod calendar;
pub mod carousel;
pub mod chart;
pub mod chips;
pub mod chrome;
pub mod code;
pub mod data;
pub mod diff;
pub mod doc;
pub mod editing;
pub mod editor;
pub mod effort;
pub mod el;
pub mod empty;
pub mod field;
pub mod forms_phone;
pub mod json;
pub mod layout;
pub mod list;
pub mod md;
pub mod media;
pub mod mention_phone;
pub mod menu;
pub mod menubar;
pub mod message;
pub mod meter;
pub mod motion;
pub mod nav;
pub mod otp;
pub mod overlay;
pub mod pager;
pub mod panels_phone;
pub mod phone_sheet;
pub mod picker;
pub mod picker_level;
pub mod picker_phone;
pub mod prefs;
pub mod questions;
pub mod run;
pub mod scroll;
pub mod select;
pub mod shell;
pub mod skeleton;
pub mod slider;
pub mod split;
pub mod stacktrace;
pub mod stats;
pub mod suggestions;
pub mod switch;
pub mod term;
pub mod text;
pub mod tool;
pub mod trace;
pub mod viewer;
pub mod web;
pub mod work;

/// How a kind's children are drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Children {
	/// Leaf: children are ignored.
	None,
	/// The view reconciles them, in order, into the kind's slot.
	Slot,
	/// The kind places them itself (lists virtualize, status bars split).
	Own,
}

/// How `node` draws its children (an `el` by its `tag`).
pub fn children(node: &Node) -> Children {
	match node.kind() {
		Kind::El => el::children(node),
		// A tray places its cards itself, in its own order.
		Kind::Col if crate::tray::is_tray(node) => Children::Own,
		// The Tape draws its lanes and spans from their data, mounting none.
		Kind::Col if crate::tape::is_tape(node) => Children::Own,
		Kind::Col | Kind::Row => Children::Slot,
		// A picker's children are its preview.
		Kind::Picker => Children::Slot,
		// A segment's children (a context `meter`) sit between its icon and text.
		Kind::Seg => Children::Slot,
		// An image's children are drawn over its picture.
		Kind::Image => Children::Slot,
		// An empty state's children are its actions.
		Kind::Empty => Children::Slot,
		// A field's children are its control(s).
		Kind::Field => Children::Slot,
		// A message puts its `avatar` child in the avatar slot, the rest in
		// its body.
		Kind::Message => Children::Own,
		// Cards and sections put their `head` child in the header row (a
		// card its `end` child too).
		Kind::Card | Kind::Section | Kind::List | Kind::Status => Children::Own,
		// An item puts its children (a field editing it in place) in its
		// label's place.
		Kind::Item => Children::Own,
		// A rule puts its `end` child (a Restore button) after its label.
		Kind::Rule => Children::Own,
		// Overlays put their `end` child in the head and `foot` in the footer.
		Kind::Overlay => Children::Own,
		// Preview children go where their role says.
		Kind::Prefs => Children::Own,
		// A tool's body and an agent's expanded content.
		Kind::Tool | Kind::Agent => Children::Own,
		// A command block shows its native view or its raw output.
		Kind::Block => Children::Own,
		// A questionnaire places its questions' `other` inputs.
		Kind::Questions => Children::Own,
		// A scroll area's children scroll, in order, inside it.
		Kind::Scroll => Children::Slot,
		// A button group's children are its buttons.
		Kind::Buttons => Children::Slot,
		// A carousel's children are its slides, one shown at a time.
		Kind::Carousel => Children::Own,
		// A trace places children keyed to a line under it, the rest as its body.
		Kind::Trace => Children::Own,
		// A split's children are its panes, each in a frame with handles between.
		Kind::Split => Children::Own,
		_ => Children::None,
	}
}

/// The element `node` gets (an `el` by its `tag`).
pub fn tag(node: &Node) -> Tag {
	match node.kind() {
		Kind::El => el::tag(node),
		Kind::Badge
		| Kind::Kbd
		| Kind::Icon
		| Kind::Spinner
		| Kind::Shimmer
		| Kind::Elapsed
		| Kind::Rate
		| Kind::Effort => Tag::Span,
		Kind::Button => Tag::Button,
		_ => Tag::Div,
	}
}

/// Builds or patches `node` (see the module docs).
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	match node.kind() {
		Kind::Col if crate::tray::is_tray(node) => crate::tray::render(cx, node, m, pass),
		Kind::Col if crate::tape::is_tape(node) => crate::tape::render(cx, node, m, pass),
		Kind::Col | Kind::Row | Kind::Card | Kind::Section | Kind::Rule | Kind::Spacer => {
			layout::render(cx, node, m, pass);
			forms_phone::mark(cx, node, m);
			ask_phone::mark(cx, node, m);
			ask_swipe::mark(cx, node, m);
		},
		Kind::Text if crate::tray::owns_call(cx.ui, node, m.el) => {
			crate::tray::render_call(cx, node, m, pass);
		},
		Kind::Text => text::render(cx, node, m, pass),
		Kind::Md => md::render(cx, node, m, pass),
		Kind::Doc => doc::render(cx, node, m, pass),
		Kind::Code => code::render(cx, node, m, pass),
		Kind::Diff => diff::render(cx, node, m, pass),
		Kind::Ansi | Kind::Rows => term::render(cx, node, m, pass),
		Kind::Math | Kind::Image => media::render(cx, node, m, pass),
		Kind::Media => viewer::render(cx, node, m, pass),
		Kind::Web => web::render(cx, node, m, pass),
		Kind::Kv | Kind::Table | Kind::Tree | Kind::Json => data::render(cx, node, m, pass),
		Kind::Badge | Kind::Kbd | Kind::Icon => chips::render(cx, node, m, pass),
		Kind::Button => button::render(cx, node, m, pass),
		Kind::Stats => stats::render(cx, node, m, pass),
		Kind::Spinner | Kind::Shimmer | Kind::Elapsed | Kind::Progress | Kind::Rate => {
			motion::render(cx, node, m, pass);
		},
		Kind::List | Kind::Item | Kind::Tabs => list::render(cx, node, m, pass),
		Kind::Editor | Kind::Input => editor::render(cx, node, m, pass),
		Kind::Status | Kind::Seg | Kind::Toast => chrome::render(cx, node, m, pass),
		Kind::Overlay => overlay::render(cx, node, m, pass),
		Kind::Picker => picker::render(cx, node, m, pass),
		Kind::Prefs => prefs::render(cx, node, m, pass),
		Kind::Chart => chart::render_chart(cx, node, m, pass),
		Kind::Meter => meter::render(cx, node, m, pass),
		Kind::Effort => effort::render(cx, node, m, pass),
		Kind::Tool => tool::render(cx, node, m, pass),
		Kind::Checklist | Kind::Agent => work::render(cx, node, m, pass),
		Kind::Block => block::render(cx, node, m, pass),
		Kind::El => el::render(cx, node, m, pass),
		Kind::Attachment => attachment::render(cx, node, m, pass),
		Kind::Avatar | Kind::Avatars => avatar::render(cx, node, m, pass),
		Kind::Breadcrumb => breadcrumb::render(cx, node, m, pass),
		Kind::Buttons => buttons::render(cx, node, m, pass),
		Kind::Calendar | Kind::Date => calendar::render(cx, node, m, pass),
		Kind::Carousel => carousel::render(cx, node, m, pass),
		Kind::Empty => empty::render(cx, node, m, pass),
		Kind::Field => field::render(cx, node, m, pass),
		Kind::Menu => menu::render(cx, node, m, pass),
		Kind::Menubar => menubar::render(cx, node, m, pass),
		Kind::Message => message::render(cx, node, m, pass),
		Kind::Nav => nav::render(cx, node, m, pass),
		Kind::Otp => otp::render(cx, node, m, pass),
		Kind::Pager => pager::render(cx, node, m, pass),
		Kind::Questions => questions::render(cx, node, m, pass),
		Kind::Scroll => scroll::render(cx, node, m, pass),
		Kind::Select => select::render(cx, node, m, pass),
		Kind::Skeleton => skeleton::render(cx, node, m, pass),
		Kind::Slider => slider::render(cx, node, m, pass),
		Kind::Split => split::render(cx, node, m, pass),
		Kind::Stacktrace => stacktrace::render(cx, node, m, pass),
		Kind::Suggestions => suggestions::render(cx, node, m, pass),
		Kind::Switch => switch::render(cx, node, m, pass),
		Kind::Trace => trace::render(cx, node, m, pass),
		Kind::Shell => shell::render(cx, node, m, pass),
	}
	if matches!(node.kind(), Kind::Menu | Kind::Menubar | Kind::Breadcrumb | Kind::Nav) {
		m.fit.get_or_insert_with(Default::default).always = true;
	}
}

/// Whether a collapsible node (card, section, tool, agent) is drawn
/// collapsed; `None` for anything that does not collapse.
pub fn collapsed(m: &Mounted) -> Option<bool> {
	match m.kind {
		Kind::Tool => tool::collapsed(m),
		Kind::Agent | Kind::Checklist => work::collapsed(m),
		_ => layout::collapsed(m),
	}
}

/// Whether a collapsible node shows a preview of its body while collapsed
/// (a tool's or card's `preview`), not its head alone. Opening a work step
/// leaves such a node collapsed.
pub fn previews(m: &Mounted) -> bool {
	match m.kind {
		Kind::Tool => tool::previews(m),
		Kind::Agent | Kind::Checklist => false,
		_ => layout::previews(m),
	}
}

/// Restores natural text and status widths before the level's shared
/// measurement.
pub fn unfit(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	match node.kind() {
		Kind::Text => text::unfit(cx, node, m),
		Kind::Status => chrome::unfit(cx, m),
		Kind::Breadcrumb => breadcrumb::unfit(cx, m),
		_ => {},
	}
}

/// Fits `node` to its measured size (layout is up to date).
pub fn fit(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	match node.kind() {
		Kind::Card => layout::fit(cx, node, m),
		Kind::Text => text::fit(cx, node, m),
		Kind::Diff => diff::fit(cx, node, m),
		Kind::Code => code::clamp(cx, node, m),
		Kind::Shell => shell::fit(cx, node, m),
		Kind::Ansi | Kind::Rows => term::fit(cx, node, m),
		Kind::Kv | Kind::Table | Kind::Tree | Kind::Json => data::fit(cx, node, m),
		Kind::Md => md::fit(cx, node, m),
		Kind::Doc => doc::fit(cx, node, m),
		Kind::Editor | Kind::Input => editor::fit(cx, node, m),
		Kind::Status | Kind::Seg => chrome::fit(cx, node, m),
		Kind::Overlay => overlay::fit(cx, node, m),
		Kind::Picker => picker::fit(cx, node, m),
		Kind::Effort => effort::fit(cx, node, m),
		Kind::Prefs => prefs::fit(cx, node, m),
		Kind::Tool => tool::fit(cx, node, m),
		Kind::Checklist => work::fit(cx, node, m),
		Kind::Chart => chart::fit(cx, m),
		Kind::Breadcrumb => breadcrumb::fit(cx, m),
		Kind::Nav => nav::fit(cx, node, m),
		Kind::Skeleton => skeleton::fit(cx, node, m),
		Kind::Select => select::fit(cx, node, m),
		Kind::Web => web::fit(cx, node, m),
		Kind::Col if crate::tray::is_tray(node) => crate::tray::fit(cx, node, m),
		Kind::Col if crate::tape::is_tape(node) => crate::tape::fit(cx, node, m),
		Kind::Col => {
			forms_phone::fit(cx, node, m);
			ask_phone::fit(cx, node, m);
			ask_swipe::fit(cx, node, m);
		},
		_ => {},
	}
	// Shell's fixed menu uses viewport coordinates of its own.
	if matches!(node.kind(), Kind::Menu | Kind::Menubar | Kind::Breadcrumb | Kind::Nav) {
		menu::fit(cx.ui, m.el);
	}
}

/// Updates output windows and caret scrolling after the level's fits are laid
/// out.
pub fn settle(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	match node.kind() {
		Kind::Ansi | Kind::Rows => term::settle(cx, m),
		Kind::Editor | Kind::Input => editor::settle(cx, node, m),
		Kind::Code => code::fit(cx, node, m),
		Kind::List | Kind::Tabs => list::fit(cx, node, m),
		Kind::Md => run::settle(cx, node.id()),
		// A scroll area pins to its end and redraws its bar and counts.
		Kind::Scroll => scroll::settle(cx, m),
		_ => {},
	}
}

/// Leaves a `code` or `diff` block's finished highlight in the app-wide
/// [`code::Memo`] as it goes; nothing for any other node.
pub fn keep_highlight(m: &mut Mounted) {
	match m.kind {
		Kind::Code => code::unmount(m),
		Kind::Diff => diff::unmount(m),
		_ => {},
	}
}

/// The element `m`'s hover card opens over ([`crate::hovercard`]): its
/// element, or the part a kind keeps it to (an agent's row).
pub fn card_host(m: &Mounted) -> NodeId {
	match m.kind {
		Kind::Agent => work::card_host(m),
		_ => None,
	}
	.unwrap_or(m.el)
}

/// Whether `m`'s element was built for the other device mode (desktop ↔
/// phone) in a way its render cannot patch: the walk remounts it.
pub fn device_stale(m: &Mounted, phone: bool) -> bool {
	match m.kind {
		Kind::Picker => picker::built_for_other_device(m, phone),
		_ => false,
	}
}

/// Releases what dropping `m`'s element does not (images, the host's media
/// viewers, a `web` node's page, a code block's fold heads hosting hover
/// cards).
///
/// Node `id` is still in the document when a window let go of it. Toasts
/// outlive their element in `Chrome::toasts` ([`chrome::prune`]).
pub fn unmount(ui: &mut Document, st: &mut crate::view::State, id: Option<&str>, m: &mut Mounted) {
	match m.kind {
		Kind::Code => {
			code::unhost(&mut st.chrome.hover, m);
			keep_highlight(m);
		},
		Kind::Diff => keep_highlight(m),
		Kind::Text => text::unhost(&mut st.chrome.hover, m),
		Kind::Md => md::unmount(ui, st, id, m),
		Kind::Doc => doc::unmount(ui, st, m),
		Kind::Image => media::unmount(ui, st, m),
		Kind::Media => viewer::unmount(&mut st.out, m),
		Kind::Web => web::unmount(ui, st, id, m),
		Kind::Picker => picker::unmount(ui, st, m),
		Kind::Attachment => attachment::unmount(ui, st, m),
		Kind::Carousel => carousel::unmount(ui, st, m),
		Kind::Avatar | Kind::Avatars => avatar::unmount(ui, st, id, m),
		Kind::Trace => trace::unmount(st, m),
		_ => {},
	}
}
