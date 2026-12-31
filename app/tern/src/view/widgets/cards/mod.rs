//! Widget cards: what a widget in the bar tells when the pointer rests on it,
//! or a click on it asks: a glass card above the widget (`.wgc`, a kit
//! [`Popover`]), its content the widget's own ([`Card`], one module per
//! widget) and brought up to date in place while it shows.
//!
//! - The pointer resting [`DELAY_MS`] on a widget shows its card; while one
//!   shows, moving to another widget moves it there at once, and for
//!   [`WARM_MS`] after one hid the next rests no time. It stays while the
//!   pointer is on its widget or on the card (the pointer heading for the card
//!   keeps its widget hovered: [`stencil_ui::Document::set_aim_host`]), and
//!   goes [`GRACE_MS`] after it left both: the house hover card's timing
//!   (`files::flyout`).
//! - A click on a widget (one without an action of its own, such as a plugin's
//!   command) pins its card: it stays until a press outside it, Esc, or another
//!   click on the widget.
//! - None shows while the editor or a menu is open, or for touch, which has no
//!   hover (a tap pins it).
//!
//! The card reads in [`super::sync`], with the faces: [`Card::read`] takes
//! what it shows from the same [`Cx`], and [`Card::paint`] draws it only
//! when that changed. Plugins' widgets get a [`Plain`] card (their tooltip,
//! as rows, or their view's `card` rows).
//!
//! Styles: `styles/widget-cards.css` (the frame and the parts every card
//! shares: `.wgc-head`, `.wgc-hero`, `.wgc-sec`, `.wgc-row`, `.wgc-meter`,
//! `.wgc-spark`, `.wgc-foot`), then one sheet per widget's card
//! (`styles/cards/<widget>.css`, its classes prefixed `wgc-<widget>-`).

mod agents;
mod clock;
mod cpu;
mod cwd;
mod disk;
mod git;
mod gpu;
mod lines;
mod load;
mod lsp;
mod memory;
mod network;
mod run;
mod size;
mod status;
mod usage;
mod version;

use stencil_i18n::tr;
use stencil_kit::{
	Popover, PopoverAnchor, PopoverDismiss, PopoverHandle, PopoverOwner, Slider, SliderAction,
	motion::{self, Keyframe, timing},
};
use stencil_ui::{
	Document, Event, EventKind, NodeId, PointerType, Sheet,
	anim::Fill,
	css::{Property, Transform},
	input::{HoverTiming, HoverWatch},
	placement::Side,
	sheet,
	top_layer::KeyScope,
	ui,
};
use tern_plugins::widget::{CardChart, CardRow, CardSlider, WidgetAction};

use super::{
	Tern,
	draw::{Face, FittedIcon, Glyph},
	face::{self, Cx},
};
use crate::{
	plugins::PaneInput,
	widgets::{Builtin, Kind, Placed},
};

/// How long (ms) the pointer rests on a widget before its card shows.
pub const DELAY_MS: f64 = 350.0;
/// How long (ms) after a card hid the next one shows without a rest.
pub const WARM_MS: f64 = 200.0;
/// How long (ms) a card waits for the pointer to come back to its widget or
/// onto it.
pub const GRACE_MS: f64 = 150.0;
/// How long (ms) a card takes to rise in.
const RISE_MS: f64 = 180.0;

/// A widget's card content: reads what it shows from the widget's [`Cx`],
/// and draws it into the card in place.
///
/// Each widget's module returns one from its `card` constructor; the card
/// calls [`Card::read`] on every bar sync while it shows (feeds arriving,
/// panes changing, the clock's minute), then [`Card::paint`] when that read
/// reported a change.
pub trait Card {
	/// Takes what the card shows from `cx`, keeping it for
	/// [`Card::paint`]; whether that differs from what it last painted (the
	/// first read always does).
	fn read(&mut self, cx: &Cx<'_>) -> bool;
	/// Draws what [`Card::read`] took into the card's `body` (`.wgc`, empty
	/// on the first paint), updating what it drew before in place.
	fn paint(&mut self, doc: &mut Document, body: NodeId);
	/// Whether a background read it started is still out: the `widgets card`
	/// command settles once none is, so a scenario shoots what it read.
	#[cfg(native)]
	fn busy(&self) -> bool {
		false
	}
}

/// The widget cards: the hover timing, and the card showing.
#[derive(Default)]
pub struct Cards {
	/// What the pointer does over the bar and the card.
	watch:  HoverWatch<NodeId>,
	/// The invoking widget and its live popover. The popover owns its content.
	active: Option<(NodeId, PopoverHandle)>,
	/// A press pins the open card until light dismissal.
	pinned: bool,
	/// The pointer moved since the card last caught up with it: [`settle`]
	/// is on its way ([`follow`]).
	noted:  bool,
	/// The last pointer over the bar was a finger.
	touch:  bool,
}

const FRAME: Sheet = sheet!("../../../../styles/widget-cards.css");

fn attach_skin(doc: &mut Document, root: NodeId, placed: &Placed) {
	let (host, sheets): (&'static str, &[Sheet]) = match placed.kind() {
		Some(Kind::Builtin(Builtin::Cwd)) => ("tn-widget-card-cwd", &[
			crate::view::place::PLACE,
			FRAME,
			sheet!("widget-card-cwd.css", "../../../../styles/cards/cwd.css"),
		]),
		Some(Kind::Builtin(Builtin::Git)) => ("tn-widget-card-git", &[
			FRAME,
			sheet!("widget-card-git.css", "../../../../styles/cards/git.css"),
		]),
		Some(Kind::Builtin(Builtin::Run)) => ("tn-widget-card-run", &[
			FRAME,
			sheet!("widget-card-run.css", "../../../../styles/cards/run.css"),
		]),
		Some(Kind::Builtin(Builtin::Lines)) => ("tn-widget-card-lines", &[
			FRAME,
			sheet!("widget-card-lines.css", "../../../../styles/cards/lines.css"),
		]),
		Some(Kind::Builtin(Builtin::Size)) => ("tn-widget-card-size", &[
			FRAME,
			sheet!("widget-card-size.css", "../../../../styles/cards/size.css"),
		]),
		Some(Kind::Builtin(Builtin::Status)) => ("tn-widget-card-status", &[
			FRAME,
			sheet!("widget-card-status.css", "../../../../styles/cards/status.css"),
		]),
		Some(Kind::Builtin(Builtin::Cpu)) => ("tn-widget-card-cpu", &[
			FRAME,
			sheet!("widget-card-cpu.css", "../../../../styles/cards/cpu.css"),
		]),
		Some(Kind::Builtin(Builtin::Memory)) => ("tn-widget-card-memory", &[
			FRAME,
			sheet!("widget-card-memory.css", "../../../../styles/cards/memory.css"),
		]),
		Some(Kind::Builtin(Builtin::Gpu)) => ("tn-widget-card-gpu", &[
			FRAME,
			sheet!("widget-card-gpu.css", "../../../../styles/cards/gpu.css"),
		]),
		Some(Kind::Builtin(Builtin::Disk)) => ("tn-widget-card-disk", &[
			FRAME,
			sheet!("widget-card-disk.css", "../../../../styles/cards/disk.css"),
		]),
		Some(Kind::Builtin(Builtin::Network)) => ("tn-widget-card-network", &[
			FRAME,
			sheet!("widget-card-network.css", "../../../../styles/cards/network.css"),
		]),
		Some(Kind::Builtin(Builtin::Load)) => ("tn-widget-card-load", &[
			FRAME,
			sheet!("widget-card-load.css", "../../../../styles/cards/load.css"),
		]),
		Some(Kind::Builtin(Builtin::Agents)) => ("tn-widget-card-agents", &[
			FRAME,
			sheet!("widget-card-agents.css", "../../../../styles/cards/agents.css"),
		]),
		Some(Kind::Builtin(Builtin::Clock)) => ("tn-widget-card-clock", &[
			FRAME,
			sheet!("widget-card-clock.css", "../../../../styles/cards/clock.css"),
		]),
		Some(Kind::Usage(_)) => ("tn-widget-card-usage", &[
			FRAME,
			sheet!("widget-card-usage.css", "../../../../styles/cards/usage.css"),
		]),
		Some(Kind::Builtin(Builtin::Version)) => ("tn-widget-card-version", &[
			FRAME,
			sheet!("widget-card-version.css", "../../../../styles/cards/version.css"),
		]),
		Some(Kind::Plugin { .. }) => ("tn-widget-card-plugin", &[
			FRAME,
			sheet!("widget-card-plugin.css", "../../../../styles/cards/plugin.css"),
		]),
		_ => ("tn-widget-cards", &[FRAME]),
	};
	doc.attach_component_sheets(root, host, sheets);
}

/// The card content for widget `placed`, if it has one (not the spacer, nor
/// a widget this build doesn't know).
fn card(placed: &Placed) -> Option<Box<dyn Card>> {
	Some(match placed.kind()? {
		Kind::Builtin(b) => match b {
			Builtin::Cwd => cwd::card(),
			Builtin::Git => git::card(),
			Builtin::Lsp => lsp::card(),
			Builtin::Run => run::card(),
			Builtin::Lines => lines::card(),
			Builtin::Size => size::card(),
			Builtin::Status => status::card(),
			Builtin::Cpu => cpu::card(),
			Builtin::Memory => memory::card(),
			Builtin::Gpu => gpu::card(),
			Builtin::Disk => disk::card(),
			Builtin::Network => network::card(),
			Builtin::Load => load::card(),
			Builtin::Agents => agents::card(),
			Builtin::Clock => clock::card(),
			Builtin::Version => version::card(),
			Builtin::Spacer => return None,
		},
		Kind::Usage(provider) => usage::card(provider),
		Kind::Plugin { .. } => Box::new(Plain::new(placed.clone())),
	})
}

/// Whether widget `placed` has a card.
pub fn has_card(placed: &Placed) -> bool {
	match placed.kind() {
		Some(Kind::Builtin(b)) => b != Builtin::Spacer,
		Some(Kind::Usage(_) | Kind::Plugin { .. }) => true,
		None => false,
	}
}

/// Listens on the bar (`#widgetbar`) for the pointer resting on a widget.
pub fn attach(doc: &mut Document, bar: NodeId) {
	doc.on_action::<CardsTimerAction>(bar, |doc, act| {
		let act = *act;
		crate::view::defer(doc, move |app| {
			if matches!(act, CardsTimerAction::Follow) {
				app.widgets.cards.noted = false;
			}
			settle(app);
		});
		true
	});
	doc.on(bar, EventKind::PointerMove, moved);
	doc.on(bar, EventKind::PointerLeave, |doc, _| {
		crate::view::defer(doc, follow);
	});
}

/// A pointer move over the bar or the card.
fn moved(doc: &mut Document, ev: &mut Event) {
	let touch = ev.pointer.kind == PointerType::Touch;
	// Only notes the move: the settle it schedules shows the change.
	crate::view::defer_tracked(doc, move |app| {
		app.widgets.cards.touch = touch;
		follow(app);
	});
}

#[derive(Clone, Copy)]
enum CardsTimerAction {
	Follow,
	Settle,
}

/// Notes that the pointer moved over the bar or the card: [`settle`] runs
/// once before the next frame, however many moves arrive until then.
fn follow(app: &mut Tern) {
	if std::mem::replace(&mut app.widgets.cards.noted, true) {
		return;
	}
	let bar = app.widgets.bar;
	app.ui.after_for(bar, 0.0, move |doc| {
		doc.emit(bar, CardsTimerAction::Follow);
	});
}

/// Whether no card may show: the editor or a menu is open, or the window
/// has no bar ([`super::has_bar`]), an empty one, or one put away.
const fn blocked(app: &Tern) -> bool {
	super::editing(app)
		|| super::super::menus::is_open(app)
		|| !super::has_bar(app)
		|| app.session.settings.widgets.is_empty()
		|| app.session.window_chrome().widgets_hidden
}

/// What the pointer is over.
enum Under {
	/// The card.
	Card,
	/// The widget keyed `.0` (one with a card).
	Slot(NodeId),
	/// Anything else.
	Away,
}

/// What the pointer is over: the card, a widget of the bar with a card, or
/// anything else.
fn under(app: &Tern) -> Under {
	// Each surface asks about its own subtree: the card, then the widgets
	// with a card, never the whole window's hover chain.
	if let Some((_, handle)) = app.widgets.cards.active
		&& app.ui.contains(handle.root)
		&& app.ui.hovered_within(handle.root).is_some()
	{
		return Under::Card;
	}
	super::slots(app)
		.find(|&root| app.ui.has_class(root, "carded") && app.ui.hovered_within(root).is_some())
		.map_or(Under::Away, Under::Slot)
}

/// Brings the card up to where the pointer is (see the module docs):
/// [`follow`] asks for it, and its own timers call it again when a rest or
/// the grace runs out.
fn settle(app: &mut Tern) {
	if blocked(app) || app.widgets.cards.touch {
		app.widgets.cards.watch.clear();
		if !app.widgets.cards.pinned {
			close(app);
		}
		return;
	}
	if app.widgets.cards.pinned {
		return;
	}
	let now = app.ui.now;
	let host = match under(app) {
		Under::Card => app.widgets.cards.active.map(|(key, _)| key),
		Under::Slot(key) => Some(key),
		Under::Away => None,
	};
	let cards = &mut app.widgets.cards;
	let previous = cards.watch.due();
	cards.watch.follow(
		host,
		now,
		HoverTiming { delay: DELAY_MS, warm: WARM_MS, grace: GRACE_MS },
		true,
		false,
	);
	let want = cards.watch.shown().copied();
	let due = cards.watch.due();
	let showing = cards.active.map(|(key, _)| key);
	if want != showing {
		match want {
			Some(key) => show(app, key, false),
			None => close(app),
		}
	}
	if let Some(due) = due.filter(|due| Some(*due) != previous) {
		let bar = app.widgets.bar;
		app.ui.after_for(bar, (due - now).max(0.0), move |doc| {
			doc.emit(bar, CardsTimerAction::Settle);
		});
	}
}

/// Shows widget `key`'s card (`pinned`: a click asked for it), in place of
/// the one showing; it rises in unless it replaces one.
fn show(app: &mut Tern, key: NodeId, pinned: bool) {
	let root = key;
	let Some(at) = super::index_of(app, root) else {
		return;
	};
	let Some(host) = tern_plugins::replica::slots::resolve(
		&app.ui,
		root,
		tern_plugins::replica::slots::Slot::Popover,
	) else {
		return;
	};
	let placed = &app.session.settings.widgets[at];
	let Some(content) = card(placed) else { return };
	let warm = app.widgets.cards.active.is_some();
	close(app);
	let placed = &app.session.settings.widgets[at];
	let top = super::at_top(app);
	let name = super::name(app, placed);
	// The card belongs to the widget: it mounts in the widget's noninteractive
	// container (beside `.wg`, so the dialog is never nested in the widget
	// button) and is presented in the regular top layer, anchored at the
	// slot, so its viewport geometry is unchanged.
	let Some(handle) = Popover::new()
		.anchor(PopoverAnchor::Node(root))
		.prefer(if top { Side::Below } else { Side::Above })
		.dismiss(PopoverDismiss::Light { invoker: Some(root) })
		.key_scope(KeyScope::Back)
		.role("dialog", name)
		.open_with(&mut app.ui, PopoverOwner::Node(host), move |doc| {
			crate::view::defer(doc, move |app| dismissed(app, key));
		})
	else {
		// The widget's container is gone: refuse rather than promote the card
		// to the window.
		return;
	};
	let doc = &mut app.ui;
	doc.add_class(handle.root, "wgc");
	attach_skin(doc, handle.root, placed);
	doc.set_state(handle.root, Some(content));
	if let Some(Kind::Plugin { plugin, widget }) = placed.kind() {
		let (plugin, widget) = (plugin.to_owned(), widget.to_owned());
		doc.on_action::<PluginClick>(handle.root, move |doc, click| {
			if !click.enabled {
				return true;
			}
			let plugin = plugin.clone();
			let action = WidgetAction {
				widget: widget.clone(),
				row:    click.row.clone(),
				act:    click.act.clone(),
				value:  click.value,
			};
			crate::view::defer(doc, move |app| {
				let pane = app
					.session
					.focused()
					.map(|p| PaneInput::of(&app.session, p));
				crate::plugins::widget_action(app, &plugin, action, pane.as_ref());
			});
			true
		});
	}
	doc.set_attr(handle.root, "data-widget", placed.id.clone());
	doc.on(handle.root, EventKind::PointerMove, moved);
	doc.on(handle.root, EventKind::PointerLeave, |doc, _| {
		crate::view::defer(doc, follow);
	});
	doc.set_attr(root, "aria-expanded", "true");
	doc.add_class(root, "open");
	HoverWatch::<NodeId>::suppress_tooltip(doc, root, true);
	doc.set_aim_host(handle.root, Some(root));
	if !warm {
		let rise = vec![
			Keyframe::new()
				.set(Property::Transform, Transform::translate(0.0, if top { -4.0 } else { 4.0 }))
				.set(Property::Opacity, 0.0_f32),
			Keyframe::new()
				.set(Property::Transform, Transform::translate(0.0, 0.0))
				.set(Property::Opacity, 1.0_f32),
		];
		doc.animate(handle.root, rise, timing(RISE_MS, motion::OUT, Fill::Backwards));
	}
	app.widgets.cards.active = Some((root, handle));
	app.widgets.cards.pinned = pinned;
	super::sync(app);
}

/// Hides the card and stops its workers at dismissal, not after its exit.
pub fn close(app: &mut Tern) {
	let Some((root, handle)) = app.widgets.cards.active.take() else {
		return;
	};
	app.widgets.cards.pinned = false;
	app.ui.take_state::<Option<Box<dyn Card>>>(handle.root);
	app.ui.set_aim_host(handle.root, None);
	handle.close(&mut app.ui);
	if app.ui.contains(root) {
		app.ui.remove_attr(root, "aria-expanded");
		app.ui.remove_class(root, "open");
		HoverWatch::<NodeId>::suppress_tooltip(&mut app.ui, root, false);
	}
}

/// The card of widget `key` was dismissed (Esc, a press outside it), or the
/// widget did what its click does: the card hides, and the widget shows
/// none again until the pointer leaves it.
pub fn dismissed(app: &mut Tern, key: NodeId) {
	if app
		.widgets
		.cards
		.active
		.is_some_and(|(root, _)| root == key)
	{
		close(app);
	}
	let now = app.ui.now;
	app.widgets.cards.watch.dismiss(Some(key), now, WARM_MS);
}

/// A click on widget `key`: pins its card, or hides it when it was pinned.
pub fn toggle(app: &mut Tern, key: NodeId) {
	let now = app.ui.now;
	match app.widgets.cards.active {
		Some((root, _)) if root == key && app.widgets.cards.pinned => {
			close(app);
			app.widgets.cards.watch.dismiss(Some(key), now, WARM_MS);
		},
		Some((root, _)) if root == key => app.widgets.cards.pinned = true,
		_ => show(app, key, true),
	}
}

/// Pins the card of the first matching visible widget.
#[cfg(native)]
pub fn open(app: &mut Tern, id: &str) -> bool {
	let key = super::slots(app).find(|&node| {
		app.ui.has_class(node, "carded")
			&& !app.ui.has_class(node, "blank")
			&& app
				.ui
				.attr(node, "data-widget")
				.and_then(|v| v.text())
				.as_deref()
				== Some(id)
	});
	let Some(key) = key else { return false };
	if app
		.widgets
		.cards
		.active
		.is_some_and(|(root, _)| root == key)
	{
		app.widgets.cards.pinned = true;
	} else {
		show(app, key, true);
	}
	app.widgets.cards.active.is_some()
}

/// The id of the widget whose card shows.
pub fn shown(app: &Tern) -> Option<&str> {
	let (root, _) = app.widgets.cards.active?;
	let at = super::index_of(app, root)?;
	Some(&app.session.settings.widgets.get(at)?.id)
}

#[cfg(native)]
pub fn busy(app: &Tern) -> bool {
	app.widgets
		.cards
		.active
		.and_then(|(_, handle)| app.ui.state::<Option<Box<dyn Card>>>(handle.root))
		.and_then(Option::as_ref)
		.is_some_and(|card| card.busy())
}

/// Lend the live popover's renderer to the same context as its face.
pub(super) fn take(app: &mut Tern) -> Option<Box<dyn Card>> {
	let (_, handle) = app.widgets.cards.active?;
	app.ui
		.state_mut::<Option<Box<dyn Card>>>(handle.root)?
		.take()
}

pub(super) fn give(app: &mut Tern, card: Option<Box<dyn Card>>, changed: bool) {
	let (Some(mut card), Some((root, handle))) = (card, app.widgets.cards.active) else {
		return;
	};
	if app.ui.has_class(root, "blank") {
		close(app);
		return;
	}
	if changed || app.ui.children(handle.root).is_empty() {
		card.paint(&mut app.ui, handle.root);
	}
	app.ui.set_state(handle.root, Some(card));
}

pub(super) fn sync(app: &mut Tern) {
	let Some((root, handle)) = app.widgets.cards.active else {
		return;
	};
	if !app.ui.contains(root) || !app.ui.contains(handle.root) || blocked(app) {
		close(app);
		app.widgets.cards.watch.clear();
	}
}

/// A card telling what a widget's tooltip tells: its icon and name, then
/// each line of its tooltip as a row (`Label: value` split into its label
/// and value). Plugins' widgets show it, with the rows of their view's
/// `card` in place of the tooltip's when it has some: a label, a text that
/// may link (opened as a plugin view's `href` span opens) and buttons whose
/// clicks reach the plugin ([`crate::plugins::widget_action`]); a heading
/// row starts a new section, a `tabs` row draws its buttons as the kit's
/// segmented control, a row's meter or chart (the `chart` element's
/// bars or spark, a tooltip per bar) takes a line under it, and a row's
/// slider (the kit's) hands the value it is let go at to the plugin.
///
/// Styles: `styles/cards/plugin.css`.
pub struct Plain {
	/// The widget.
	placed: Placed,
	/// Its icon.
	glyph:  Option<Glyph>,
	/// Its name.
	name:   String,
	/// Its tooltip's lines.
	lines:  Vec<String>,
	/// A plugin widget's card rows.
	rows:   Vec<CardRow>,
	/// Its rows' buttons reach the plugin (else they show disabled).
	acts:   bool,
	/// Its rows' sliders reach the plugin (else they show disabled).
	slides: bool,
}

impl Plain {
	/// The plain card for widget `placed`.
	pub const fn new(placed: Placed) -> Self {
		Self {
			placed,
			glyph: None,
			name: String::new(),
			lines: Vec::new(),
			rows: Vec::new(),
			acts: false,
			slides: false,
		}
	}
}

impl Card for Plain {
	fn read(&mut self, cx: &Cx<'_>) -> bool {
		let face = face::face(cx, &self.placed);
		let (glyph, title) = match &face {
			Face::Meter(m, _) => (m.icon.clone(), m.title.clone()),
			Face::Tree(t) => (None, t.title.clone()),
			Face::Cwd(line) => (None, line.title.clone()),
			Face::Run(run) => (None, run.line.title.clone()),
			Face::Segments(segments) => {
				let text: Vec<&str> = segments.iter().map(|s| s.text.as_str()).collect();
				(None, text.join("\n"))
			},
			Face::Git(_) | Face::Blank(_) | Face::Spacer => (None, String::new()),
		};
		let glyph = glyph.or_else(|| match self.placed.kind() {
			Some(Kind::Builtin(b)) => Some(Glyph::Icon(b.icon())),
			_ => None,
		});
		let name = super::name(cx.app, &self.placed);
		let (rows, acts, slides) = match self.placed.kind() {
			Some(Kind::Plugin { plugin, widget }) => {
				let pane = cx.pane.as_ref();
				let rows = crate::plugins::widget(cx.app, plugin, widget, pane)
					.map_or_default(|render| render.view.card);
				let buttons = rows.iter().any(|r| !r.actions.is_empty());
				let acts = buttons && crate::plugins::widget_acts(cx.app, plugin, widget, pane);
				let sliders = rows.iter().any(|r| r.slider.is_some());
				let slides = sliders && crate::plugins::widget_slides(cx.app, plugin, widget, pane);
				(rows, acts, slides)
			},
			_ => (Vec::new(), false, false),
		};
		let lines: Vec<String> = if rows.is_empty() {
			title
				.lines()
				.map(str::trim)
				.filter(|l| !l.is_empty())
				.map(str::to_owned)
				.collect()
		} else {
			Vec::new()
		};
		self.glyph = glyph;
		self.name = name;
		self.lines = lines;
		self.rows = rows;
		self.acts = acts;
		self.slides = slides;
		true
	}

	fn paint(&mut self, doc: &mut Document, body: NodeId) {
		let icon = self.glyph.as_ref().and_then(Glyph::icon);
		let acts = self.acts;
		let slides = self.slides;
		let sections = sections(&self.rows);
		let buttons_title =
			(!acts).then(|| tr!("widgets.cards.update_tern_on_this_widget_s_host_to_use_its_buttons"));
		let slider_title = (!slides)
			.then(|| tr!("widgets.cards.update_tern_on_this_widget_s_host_to_use_its_sliders"));
		ui!(patch doc, body =>
			<div>
				<div class="wgc-head">
					<span class="wgc-ico" class:none={icon.is_none()} aria-hidden="true">
						if let Some(icon) = icon { <FittedIcon props={icon}/> }
					</span>
					<span class="wgc-title">{self.name.as_str()}</span>
				</div>
				if !self.rows.is_empty() {
					for (index, items) in sections.iter().enumerate(), key = index {
						<div class="wgc-sec wgc-plugin-rows">
							for item in items.iter(), key = item.key.clone() {
								<div class="wgc-row wgc-plugin-row" class:bare={item.row.label.is_none()}
									class:wgc-sh={item.row.heading} class:wgc-plugin-tabrow={item.row.tabs}
									data-id={item.row.id.as_deref()} data-tone={item.row.tone.as_deref()}>
									if item.row.heading {
										<span class="wgc-plugin-v">{item.row.text.as_str()}</span>
										if let Some(label) = item.row.label.as_deref() { <span class="wgc-plugin-meta">{label}</span> }
									} else {
										if let Some(label) = item.row.label.as_deref() { <span class="wgc-k">{label}</span> }
										if !item.row.text.is_empty() {
											<span class="wgc-v wgc-plugin-v" class:wgc-plugin-link={item.row.href.is_some()}
												title={item.row.href.as_deref().map(tern_surface::text::link_title)}
												data-href={item.row.href.as_deref()} on:click={|doc, ev| open_link(doc, ev)}>{item.row.text.as_str()}</span>
										}
									}
									if item.row.tabs {
										<div class="seg mode-seg sm wgc-plugin-tabs" role="tablist">
											for (i, button) in item.row.actions.iter().enumerate(), key = (button.id.clone(), item.row.actions[..i].iter().filter(|b| b.id == button.id).count()) {
												<button type="button" role="tab" class:on={button.selected}
													aria-selected={button.selected.to_string()} disabled={!acts}
													title={buttons_title.clone()}
													on:click={PluginClick { enabled: acts, row: item.row.id.clone().unwrap_or_default(), act: button.id.clone(), value: None }}>{button.label.as_str()}</button>
											}
										</div>
									} else {
										for (i, button) in item.row.actions.iter().enumerate(), key = (button.id.clone(), item.row.actions[..i].iter().filter(|b| b.id == button.id).count()) {
											<button class="wgc-btn wgc-plugin-act" type="button" class:on={button.selected}
												aria-pressed={button.selected.then_some("true")} disabled={!acts}
												title={buttons_title.clone()}
												on:click={PluginClick { enabled: acts, row: item.row.id.clone().unwrap_or_default(), act: button.id.clone(), value: None }}>{button.label.as_str()}</button>
										}
									}
									if let Some(meter) = item.row.meter {
										<div class="wgc-meter wgc-plugin-meter" data-level={meter_level(item.row.tone.as_deref())}>
											<div class="wgc-fill" style:--v={meter}/>
										</div>
									}
									if let Some(chart) = item.row.chart.as_ref() {
										<div class="wgc-plugin-chart" data-kind={chart.kind.name()} role="img"
											aria-label={item.row.label.as_deref().or(Some(item.row.text.as_str()).filter(|t| !t.is_empty()))}>
											for (i, (bar, v)) in chart.series.iter().zip(item.bars.iter()).enumerate(), key = (false, i) {
												<span class="b" style:--v={*v} title={bar.tip()} data-tone={bar.tone.as_deref()}/>
											}
											for (i, (mark, v)) in chart.marks.iter().zip(item.marks.iter()).enumerate(), key = (true, i) {
												<span class="mk" style:--v={*v} title={mark.tip()} data-tone={mark.tone.as_deref()}/>
											}
										</div>
									}
									if let Some(slider) = item.row.slider.as_ref() {
										<Slider class:wgc-plugin-slider={true}
											props={row_slider(item.row, slider, slides, slider_title.as_deref())}
											on:action={slider_release(item.row, slider, slides)}/>
									}
								</div>
							}
						</div>
					}
				} else if !self.lines.is_empty() {
					<div class="wgc-sec">
						for (index, line) in self.lines.iter().enumerate(), key = index {
							<div class="wgc-row">
								if let Some((label, value)) = line.split_once(": ") {
									<span class="wgc-k">{label}</span><span class="wgc-v">{value}</span>
								} else { <span class="wgc-k">{line.as_str()}</span> }
							</div>
						}
					</div>
				}
			</div>
		);
		if matches!(self.placed.kind(), Some(Kind::Plugin { .. })) {
			Slider::align_values(doc, body);
		}
	}
}

/// A plugin card row as [`Plain::paint`] draws it: its key, and where its
/// chart's bars and marks sit in the chart's domain.
struct Item<'a> {
	/// Its id and how many rows of that id come before it.
	key:   (Option<String>, usize),
	row:   &'a CardRow,
	bars:  Vec<f64>,
	marks: Vec<f64>,
}

/// Plugin card `rows` in sections: a heading row (`heading`) starts a new
/// one; rows before the first heading make the first.
fn sections(rows: &[CardRow]) -> Vec<Vec<Item<'_>>> {
	let mut sections: Vec<Vec<Item<'_>>> = Vec::new();
	for (i, row) in rows.iter().enumerate() {
		let ordinal = rows[..i].iter().filter(|prev| prev.id == row.id).count();
		let (bars, marks) = row
			.chart
			.as_ref()
			.map(CardChart::places)
			.unwrap_or_default();
		let item = Item { key: (row.id.clone(), ordinal), row, bars, marks };
		match sections.last_mut() {
			Some(section) if !row.heading => section.push(item),
			_ => sections.push(vec![item]),
		}
	}
	sections
}

/// The `data-level` a row's meter takes from its tone: `warn` tints it,
/// `error` (or `bad`) reds it.
fn meter_level(tone: Option<&str>) -> Option<&'static str> {
	match tone? {
		"warn" => Some("warn"),
		"error" | "bad" => Some("bad"),
		_ => None,
	}
}

/// The kit slider drawing a card row's `slider`: a step per value from
/// `min` to `max` (its text beside the track and spoken, the value for
/// assistive tech), on the one its value sits nearest; disabled, `title`
/// saying why, unless its release reaches the plugin (`slides`).
fn row_slider(row: &CardRow, slider: &CardSlider, slides: bool, title: Option<&str>) -> Slider {
	let steps = slider.steps();
	let label = row
		.label
		.as_deref()
		.or_else(|| Some(row.text.as_str()).filter(|t| !t.is_empty()))
		.or(row.id.as_deref())
		.unwrap_or_default();
	let (values, texts) = steps
		.into_iter()
		.map(|(value, text)| (value.to_string(), text))
		.unzip();
	let slider = Slider::new(label, texts)
		.values(values)
		.value(slider.at())
		.disabled(!slides);
	match title {
		Some(title) => slider.title(title),
		None => slider,
	}
}

/// What a card row's slider does on a [`SliderAction`]: the step a press,
/// drag or key ended on reaches the plugin as that step's value
/// ([`CardSlider::ACT`]); the steps it passes on the way do not.
fn slider_release(
	row: &CardRow,
	slider: &CardSlider,
	slides: bool,
) -> impl Fn(&mut Document, NodeId, &SliderAction) -> bool + 'static {
	let row = row.id.clone().unwrap_or_default();
	let values: Vec<f64> = slider.steps().into_iter().map(|(value, _)| value).collect();
	move |doc, node, act| {
		let SliderAction::Commit(i) = *act else {
			return true;
		};
		if let Some(&value) = values.get(i) {
			doc.emit(node, PluginClick {
				enabled: slides,
				row:     row.clone(),
				act:     CardSlider::ACT.to_owned(),
				value:   Some(value),
			});
		}
		true
	}
}

/// A click on a card row's button, or the value its slider was let go at.
#[derive(Clone)]
struct PluginClick {
	enabled: bool,
	row:     String,
	act:     String,
	value:   Option<f64>,
}

fn open_link(doc: &mut Document, ev: &mut Event) {
	let Some(href) = doc.attr(ev.current, "data-href").and_then(|v| v.text()) else {
		return;
	};
	let href = href.into_owned();
	let mods = ev.mods;
	if mods.primary || !mods.shift {
		ev.stop();
	}
	crate::view::defer(doc, move |app| {
		if mods.primary
			|| (app.session.settings.link_click == crate::settings::LinkClick::Click && !mods.shift)
		{
			close(app);
			let pane = app.session.focus_id().unwrap_or_default();
			crate::view::open_url(app, pane, &href, mods);
		}
	});
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::{session::Session, settings::Settings};

	/// A heading row starts a section; rows before the first one make
	/// their own, and two rows of one id keep apart by their ordinal.
	#[test]
	fn plugin_card_rows_split_into_sections_at_headings() {
		let row = |id: Option<&str>, text: &str, heading: bool| CardRow {
			id: id.map(str::to_owned),
			text: text.into(),
			heading,
			..CardRow::default()
		};
		let rows = [
			row(None, "a", false),
			row(None, "b", false),
			row(Some("h"), "Head", true),
			row(Some("x"), "c", false),
			row(None, "Next", true),
		];
		let drawn = sections(&rows);
		let texts: Vec<Vec<&str>> = drawn
			.iter()
			.map(|s| s.iter().map(|i| i.row.text.as_str()).collect())
			.collect();
		assert_eq!(texts, [vec!["a", "b"], vec!["Head", "c"], vec!["Next"]]);
		assert_eq!(drawn[0][1].key, (None, 1));
		assert_eq!(drawn[2][0].key, (None, 2));
	}

	/// A widget sync with a card showing reads no layout (that would force
	/// style and layout in the middle of a render); the frame's fit keeps
	/// the card on its widget, and places it again once the widget moves.
	#[test]
	fn a_sync_leaves_placing_the_card_to_the_frame() {
		let settings = Settings { widgets: vec![Placed::new("clock")], ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		stencil_window::update(&mut app, 0.0);
		let widget = super::super::slot_at(&app, 0).unwrap();
		show(&mut app, widget, true);
		stencil_window::update(&mut app, 100.0);
		let card = app.widgets.cards.active.expect("the card shows").1.root;
		let body = app.ui.body();
		app.ui.style(body).set(Property::Opacity, 0.99);
		let flushes = app.ui.flush_times().flushes;
		super::super::sync(&mut app);
		assert_eq!(app.ui.flush_times().flushes, flushes, "the sync laid nothing out");
		let beside = |app: &mut Tern| {
			let (r, w) = (app.ui.rect(card).raw(), app.ui.rect(widget).raw());
			assert!(r.w > 0.0 && r.h > 0.0, "{r:?}");
			assert!(r.y >= w.y + w.h || r.y + r.h <= w.y, "{r:?} beside {w:?}");
			assert!(r.x < w.x + w.w && r.x + r.w > w.x, "{r:?} over {w:?}");
		};
		stencil_window::update(&mut app, 200.0);
		beside(&mut app);
		app.ui.set_viewport(900.0, 700.0, 1.0);
		stencil_window::update(&mut app, 300.0);
		beside(&mut app);
	}

	/// Pressing Escape with a widget card open over a focused terminal closes
	/// the card without sending Escape to the terminal, while non-Escape typing
	/// still reaches the terminal and a subsequent Escape goes through normally.
	#[test]
	fn escape_dismisses_an_open_widget_card_instead_of_reaching_the_terminal() {
		let settings = Settings { widgets: vec![Placed::new("clock")], ..Settings::default() };
		let mut session = Session::new(settings, PathBuf::from("/tmp"), true);
		let pane = session.focus_id().unwrap();
		let (_inbox, written) = crate::session::tests::heard_pane(&mut session, pane);
		let mut app = Tern::new(session);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		crate::view::keys::apply(&mut app);
		app.render();
		app.ui.update(1000.0);
		let input = app.stage.grid(&app.ui, pane).unwrap().input();
		app.ui.focus(input);
		assert_eq!(app.ui.focused(), Some(input));

		let widget = super::super::slot_at(&app, 0).unwrap();
		for pinned in [true, false] {
			show(&mut app, widget, pinned);
			app.render();
			assert!(app.widgets.cards.active.is_some());
			assert!(app.ui.layer_owns_back());
			assert!(!app.ui.layer_owns_keys());

			written.lock().clear();
			crate::view::extrakeys::press_key(&mut app, stencil_ui::Key::Char('a'));
			app.drain_deferred();
			assert_eq!(written.lock().as_slice(), b"a", "normal typing still reaches the terminal");
			assert!(app.widgets.cards.active.is_some(), "typing keeps the card open");

			written.lock().clear();
			crate::view::extrakeys::press_key(&mut app, stencil_ui::Key::Escape);
			app.drain_deferred();
			assert!(app.widgets.cards.active.is_none(), "Escape dismisses the card");
			assert!(
				written.lock().is_empty(),
				"Escape must not leak to the focused terminal: {:?}",
				*written.lock()
			);
			assert_eq!(app.ui.focused(), Some(input));
		}

		// With the card dismissed, the next Escape reaches the terminal again.
		written.lock().clear();
		crate::view::extrakeys::press_key(&mut app, stencil_ui::Key::Escape);
		app.drain_deferred();
		assert_eq!(written.lock().as_slice(), b"\x1b");
	}

	/// The bar keeps its own text on one line; a card mounted in it still
	/// wraps a sentence longer than its width.
	#[test]
	fn a_sentence_wraps_inside_its_card() {
		let settings = Settings { widgets: vec![Placed::new("load")], ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.widgets.feeds.fixture(stencil_time::clock::now());
		app.render();
		stencil_window::update(&mut app, 0.0);
		let widget = super::super::slot_at(&app, 0).unwrap();
		show(&mut app, widget, true);
		stencil_window::update(&mut app, 1000.0);
		let card = app.widgets.cards.active.expect("the card shows").1.root;
		let sentence = app.ui.query_all(".wgc-load-say > span").unwrap()[1];
		let (card, text) = (app.ui.rect(card).raw(), app.ui.rect(sentence).raw());
		assert!(text.w > 0.0 && text.h > 16.0, "more than one line: {text:?}");
		assert!(
			text.x >= card.x + 12.0 && text.x + text.w <= card.x + card.w - 12.0,
			"{text:?} within the padding of {card:?}"
		);
	}
}
