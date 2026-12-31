//! The phone sheet: the one bottom sheet every phone surface opens
//! (`.ps-sheet`, `styles/phone-sheet.css`).
//!
//! It rises over a dimming scrim on the sheet material (the modal glass
//! floating, turning opaque as it rises to Large), a grabber at its top and a
//! header under it: an optional lead (an icon), the title with a line under it,
//! and Done (or Cancel, leading). It rests at one of two [`Detent`]s:
//! **Large**, just under the top bar, edge to edge, or **Medium**, a little
//! over half the window, floating inset, where the body doesn't scroll and a
//! drag up grows it instead. A sheet
//! offering Medium whose page is shorter than that fits it: it floats at its
//! page's height, its one detent, as a menu does. A finger on the grabber or
//! the header (or the body at Medium, or down from the body's top at Large)
//! moves it 1:1, rubber banding past its top detent; let go, it lands on the
//! detent its throw would reach
//! on a smooth spring from the release velocity, or closes when it went
//! [`DISMISS`] of its height below its lowest detent or was flicked down
//! from there. Crossing a detent while dragging taps an impact haptic.
//! Done, Cancel, the scrim and Esc (Android's Back) close it; the exit takes
//! about half the entrance.
//!
//! A sheet pushes pages ([`push`]): the header's Back names the page under
//! it, and Esc pops one before it closes. Its body is built from
//! `.ps-section` headings over `.ps-group`s of [`Row`]s (44 or 56 px: icon,
//! label, value, chevron or switch, destructive tone), a `.ps-tiles` grid of
//! [`Tile`]s, a [`stepper`], and a `.ps-foot` holding one white
//! [`primary`] pill or, in a [`Spec::confirm`], the answers. It is a
//! `role=dialog` that keeps the keyboard inside and gives it back on closing.
//! When the keyboard takes room, [`refit`] grows the sheet and reveals the
//! field above its pinned foot.
//!
//! [`undo_toast`] puts an Undo toast at the bottom, over a terminal's key
//! row or a chat's composer.

use std::rc::Rc;

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_icons::{AnyIcon, IconSet};
use stencil_kit::{
	ToastLevel, ToastSpec,
	motion::{
		Keyframe, Spring, SpringAnimation, SpringCallbacks, SpringRun,
		fling::{VelocityTracker, project, rubber_band},
	},
};
use stencil_ui::{
	Document, EventKind, Key, NodeId, PointerButton, ScrollBlock, Tag,
	anim::Fill,
	css::{InsetRect, Keyword, Length, Property as P, Transform, Value as Css},
	text::{HiddenText, marked},
	ui,
};
use tern_icons::Icon;

use super::{
	Tern, menus, palette,
	reactive::{self, Change, Phase, Reaction},
	softkeys, stage,
	touch::{self, Haptic},
	widgets::FittedIcon,
};

pub(in crate::view) const SHEET: stencil_ui::Sheet =
	stencil_ui::sheet!("../../styles/phone-sheet.css");

/// The scrim lives with the presentation slot, not the current page.
/// Its layer rank is renewed with the dialog on each presentation.
pub(in crate::view) fn install(app: &mut Tern) {
	let ui = &mut app.ui;
	let body = ui.body();
	let owner = ui!(retain ui, body =>
		<div id="tn-ps-scrim" aria-hidden="true" hidden on:click={SheetAction::Close}/>
	);
	// Composite the scrim over the page's still. Only the sheet cuts
	// into the live view while the still is on its way.
	ui.set_native_decor(owner, true);
	ui.on_action(owner, sheet_action);
	reactive::install::<PhoneSheet>(ui, owner, ());
}

impl Reaction for PhoneSheet {
	type Props = ();

	const PHASE: Phase = Phase::Details;
	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> =
		Some(("tn-phone-sheet", &SHEET));

	fn react(app: &mut Tern, owner: NodeId, _: &(), _: Change) {
		if !super::phone::on(app) {
			if is_open(app) || app.ui.state::<Departure>(owner).is_some() {
				teardown(app);
			}
		} else if let Some(o) = &app.phone_ui.sheet.open {
			// A patch can move the field without changing its page's size.
			schedule_refit(&mut app.ui, o.root, false);
		}
	}
}

/// The Medium detent's height, as a share of the window's.
const MEDIUM: f32 = 0.55;
/// The lowest Medium detent (px).
const MEDIUM_MIN: f32 = 300.0;
/// How far under Large Medium must sit to be a detent of its own (px): a
/// short window (the keyboard up) keeps Large only.
const DISTINCT: f32 = 48.0;
/// How far below its lowest detent a released sheet must be, as a share of
/// its height there, to close.
const DISMISS: f32 = 0.3;
/// A release this fast downward (px/s) below the lowest detent closes it.
const FLICK: f32 = 1000.0;
/// How far below its place a closed sheet waits, past its height (px): clear
/// of its shadow.
const OUT_PAD: f32 = 24.0;
/// How far a sheet at its lowest detent floats in from the window's sides and
/// foot (px); phone.css `--ph-sheet-inset`.
const FLOAT_INSET: f32 = 8.0;
/// A floating sheet's corner radius (px); phone.css `--ph-sheet-r`.
const FLOAT_R: f32 = 20.0;
/// A sheet's top corners at Large, where it runs edge to edge (px); phone.css
/// `--ph-sheet-top-r`.
const TOP_R: f32 = 12.0;
/// The least of a longer title a [`Spec::fit_back`] sheet's header shows
/// beside Back's name (px); with less room Back is its arrow alone.
const TITLE_MIN: f32 = 44.0;
/// How long the exit spring takes (s): about half the entrance.
const EXIT: f64 = 0.25;
/// How far a pushed page slides in, as a share of the window's width.
const PUSH: f32 = 0.3;
/// Room left between an Undo toast and the key row or composer under it
/// (px).
const TOAST_GAP: f32 = 10.0;

/// Where a sheet rests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Detent {
	/// A little over half the window; the body doesn't scroll.
	Medium,
	/// Just under the top bar.
	#[default]
	Large,
}

/// How a sheet's header offers to close it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dismiss {
	/// Done at its trailing end: the sheet's changes already apply.
	#[default]
	Done,
	/// Cancel at its leading end: closing drops what it was asking for.
	Cancel,
}

/// What runs once, after a close or a motion ends.
type Then = Box<dyn FnOnce(&mut Tern)>;
/// What runs on [`Document`] once a spring settles.
type DocThen = Box<dyn FnOnce(&mut Document)>;
/// What a press on a row or tile does.
type Tap = Rc<dyn Fn(&mut Document)>;
/// What flipping a row's switch does, with the new state.
type Flip = Rc<dyn Fn(&mut Document, bool)>;

/// What a sheet opens as ([`open`]).
pub struct Spec {
	/// The header's title (also its accessible name).
	title:    String,
	/// The line under the title.
	sub:      Option<String>,
	/// Done or Cancel.
	dismiss:  Dismiss,
	/// Where it opens.
	detent:   Detent,
	/// Whether it offers Medium.
	medium:   bool,
	/// Whether it asks before something is lost ([`Spec::confirm`]).
	confirm:  bool,
	/// Whether its first page keeps the sheet low ([`Self::stay_low`]).
	stay_low: bool,
	/// Whether Back may drop its name ([`Self::fit_back`]).
	fit_back: bool,
	/// A class for the consumer's own styles.
	class:    Option<&'static str>,
	/// Additional styles for the controls mounted in this sheet.
	skins:    &'static [stencil_ui::Sheet],
	/// Runs once it closes, however it closes.
	on_close: Option<Then>,
}

impl Spec {
	/// A sheet titled `title` with Done, opening at Large, offering Medium.
	pub fn new(title: impl Into<String>) -> Self {
		Self {
			title:    title.into(),
			sub:      None,
			dismiss:  Dismiss::Done,
			detent:   Detent::Large,
			medium:   true,
			confirm:  false,
			stay_low: false,
			fit_back: false,
			class:    None,
			skins:    &[],
			on_close: None,
		}
	}

	/// The line under the title.
	#[expect(
		clippy::should_implement_trait,
		reason = "a builder setter for the subtitle, not subtraction"
	)]
	pub fn sub(mut self, sub: impl Into<String>) -> Self {
		self.sub = Some(sub.into());
		self
	}

	/// Done or Cancel.
	pub const fn dismiss(mut self, dismiss: Dismiss) -> Self {
		self.dismiss = dismiss;
		self
	}

	/// Asks before something is lost: Cancel leads, and the title and its line
	/// wrap at the top of the page, which scrolls once it is taller than the
	/// screen. The answers go in the foot, always in view.
	pub const fn confirm(mut self) -> Self {
		self.dismiss = Dismiss::Cancel;
		self.detent = Detent::Medium;
		self.confirm = true;
		self
	}

	/// Opens at `detent`.
	pub const fn at(mut self, detent: Detent) -> Self {
		self.detent = detent;
		self
	}

	/// Rests at Medium once its first page fits under it (after the keyboard
	/// it opened over has gone, too) or is made to ([`lower`]): as the page
	/// outgrows that, the sheet stays there rather than rising to Large by
	/// itself.
	pub const fn stay_low(mut self) -> Self {
		self.stay_low = true;
		self
	}

	/// Has Back drop its name, leaving its arrow, where that would leave a
	/// pushed page's title no room or push Done out of the window.
	pub const fn fit_back(mut self) -> Self {
		self.fit_back = true;
		self
	}

	/// Offers Large only.
	pub const fn large_only(mut self) -> Self {
		self.medium = false;
		self.detent = Detent::Large;
		self
	}

	/// Adds `class` to `.ps-sheet`.
	pub const fn class(mut self, class: &'static str) -> Self {
		self.class = Some(class);
		self
	}

	/// Extends the sheet host without putting a boundary around its pages.
	pub const fn skins(mut self, skins: &'static [stencil_ui::Sheet]) -> Self {
		self.skins = skins;
		self
	}

	/// Runs `f` once the sheet closes, however it closes.
	pub fn on_close(mut self, f: impl FnOnce(&mut Tern) + 'static) -> Self {
		self.on_close = Some(Box::new(f));
		self
	}
}

/// The parts of an open sheet its builder fills.
#[derive(Clone, Copy, Debug)]
pub struct Parts {
	/// `.ps-sheet`.
	pub root:  NodeId,
	/// `.ps-start`, the header's leading slot (Cancel, Back, the lead): a
	/// sheet's own leading buttons go first in it.
	pub start: NodeId,
	/// `.ps-end`, the header's trailing slot: a sheet's own trailing
	/// buttons go before Done in it. The title stays centered between the
	/// two slots however wide either is.
	pub end:   NodeId,
	/// `.ps-lead`, before the title: an icon (it hides while empty).
	pub lead:  NodeId,
	/// Done, the trailing slot's last child (hidden for a Cancel sheet).
	pub done:  NodeId,
	/// The first page (`.ps-page`), in the scrolling body.
	pub page:  NodeId,
	/// `.ps-foot`, for one [`primary`] pill or a [`Spec::confirm`]'s [`group`]
	/// of answers (it shows once filled).
	pub foot:  NodeId,
}

/// The open sheet, if any (a field of the app).
#[derive(Default)]
pub struct PhoneSheet {
	/// The sheet that shows.
	open:     Option<Open>,
	/// The software keyboard is up, as the host says ([`set_keyboard`]).
	keyboard: bool,
}

struct Departure {
	root: NodeId,
	runs: Vec<SpringRun>,
}

/// An open sheet.
struct Open {
	/// `.ps-sheet`.
	root:     NodeId,
	/// Its pages, the shown one last.
	pages:    Vec<Page>,
	/// Done or Cancel.
	dismiss:  Dismiss,
	/// Whether it offers Medium.
	medium:   bool,
	/// Whether it is as tall as its page, up to Large ([`Spec::confirm`]).
	confirm:  bool,
	/// Whether its first page keeps the sheet low ([`Spec::stay_low`]).
	stay_low: bool,
	/// Whether Back may drop its name ([`Spec::fit_back`]).
	fit_back: bool,
	/// The detent it rests at, or is landing on.
	detent:   Detent,
	/// Where its first page belongs, whatever raised the sheet since.
	home:     Home,
	/// The keyboard was up when the sheet was last measured.
	keyboard: bool,
	/// The keyboard raised the sheet to Large and is still up.
	raised:   bool,
	/// What of the first page shows whole at Medium, however tall
	/// ([`keep_whole`]).
	whole:    Option<NodeId>,
	/// Where it is: its offset below Large (px).
	at:       f32,
	/// Its detents' offsets.
	geom:     Geom,
	/// The shown page's own height, without the header and foot (px).
	page:     f32,
	/// Last field layout we revealed, independent of the user's scrolling.
	field:    Option<FieldLayout>,
	/// What had focus before it opened.
	prev:     Option<NodeId>,
	/// Whether the user was typing as it opened ([`softkeys::engaged`]): a
	/// chat's composer spread over the keyboard, else folded.
	typing:   bool,
	/// Runs once it closes.
	on_close: Option<Then>,
	/// Starting y of a press that may become a drag.
	press:    Option<f32>,
	/// A drag moving it.
	drag:     Option<Drag>,
	/// The springs moving it: the sheet, its foot and the scrim.
	runs:     Vec<SpringRun>,
}

impl Open {
	/// Where the sheet rests as measured: a [`Spec::stay_low`] sheet's first
	/// page at its [`Home`], unless the keyboard that raised it is still up.
	fn rest(&mut self) -> Detent {
		self.raised &= self.keyboard;
		if !self.stay_low || self.pages.len() > 1 {
			return self.detent;
		}
		let Geom { vw, vh, h, content, .. } = self.geom;
		let short = match &mut self.home {
			Home::Low => true,
			Home::At(_, least) => {
				*least = least.min(self.page);
				Geom::of(vw, vh, h, content - self.page + *least, self.medium).fit
			},
		};
		if self.raised {
			return self.detent;
		}
		// The keyboard covers the home indicator, so the foot is shorter over
		// it: whether the page is short is settled once it has gone.
		if short && !self.keyboard {
			self.home = Home::Low;
		}
		match self.home {
			Home::At(detent, _) if !short => detent,
			_ => Detent::Medium,
		}
	}

	/// The user chose `detent` for the shown page. On a pushed one that says
	/// nothing about the first page.
	const fn pick(&mut self, detent: Detent) {
		if self.pages.len() == 1 {
			self.home = Home::At(detent, self.page);
			self.raised = false;
		}
	}

	/// The detent a release at `at` moving `v` px/s lands on ([`Geom::land`]):
	/// the user's choice where it is another one. A [`Spec::stay_low`] sheet
	/// with a single detent offers no choice: it keeps the one it had.
	fn release(&mut self, at: f32, v: f32) -> Option<Detent> {
		let to = self.geom.land(at, v)?;
		if self.geom.fit || self.geom.medium.is_none() {
			return Some(if self.stay_low { self.detent } else { to });
		}
		if to != self.detent {
			self.pick(to);
		}
		Some(to)
	}
}

/// Where a [`Spec::stay_low`] sheet's first page belongs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Home {
	/// Medium: the page fit under it, or was put there ([`lower`]).
	Low,
	/// The detent it opened at or the user chose, and the least height its page
	/// ([`Open::page`]) has had since. Once that fits under Medium, also in a
	/// window that got taller, it is [`Self::Low`].
	At(Detent, f32),
}

/// Where a sheet's first page belonged ([`height`]), for Undo to put it back
/// ([`restore_height`]).
#[derive(Clone, Copy, Debug)]
pub struct Height {
	/// The sheet's `.ps-sheet`.
	root: NodeId,
	home: Home,
}

#[derive(Clone, Copy, PartialEq)]
struct FieldLayout {
	node: NodeId,
	y:    f32,
	h:    f32,
	room: f32,
}

/// A page of the sheet.
struct Page {
	/// Its title.
	title:  String,
	/// The line under it.
	sub:    Option<String>,
	/// The body's scroll when another page covered it.
	scroll: f32,
	/// Runs when it pops or the sheet closes.
	leave:  Option<Then>,
}

/// A drag moving the sheet.
struct Drag {
	/// The pointer's y at the press.
	y0:      f32,
	/// The sheet's offset then.
	from:    f32,
	/// The sheet's offset now.
	at:      f32,
	/// The pointer's recent samples, for the release velocity.
	tracker: VelocityTracker,
}

/// A sheet's detents in the window as it was measured: offsets below Large
/// (the sheet's laid-out place), in px.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Geom {
	/// The window's width.
	vw:      f32,
	/// The window's height.
	vh:      f32,
	/// The sheet's height at Large.
	h:       f32,
	/// The height its shown page asks for: header, page and foot.
	content: f32,
	/// Medium's offset, where it has room.
	medium:  Option<f32>,
	/// The page fits under Medium: the sheet floats at its height, Medium
	/// its one detent (Large lands there too).
	fit:     bool,
}

impl Geom {
	/// The detents of a sheet `h` px tall whose page asks for `content` px,
	/// in a window `vw` × `vh` px; `medium`: whether it offers Medium.
	fn of(vw: f32, vh: f32, h: f32, content: f32, medium: bool) -> Self {
		Self::showing(vw, vh, h, content, 0.0, medium)
	}

	/// [`Self::of`], Medium at least `least` px tall, or as tall as the page
	/// where that is hardly more.
	fn showing(vw: f32, vh: f32, h: f32, content: f32, least: f32, medium: bool) -> Self {
		let least = if least > 0.0 && content - least < DISTINCT {
			content
		} else {
			least
		};
		let room = (vh * MEDIUM).max(MEDIUM_MIN).max(least);
		Self::within(room, vw, vh, h, content, medium)
	}

	/// [`Self::of`], floating at its page's height while that is at most
	/// `room` px.
	fn within(room: f32, vw: f32, vh: f32, h: f32, content: f32, medium: bool) -> Self {
		let fits = content <= room;
		let shown = if fits { content } else { room };
		let medium = (medium && h - shown >= DISTINCT).then_some(h - shown);
		Self { vw, vh, h, content, medium, fit: fits && medium.is_some() }
	}

	/// How tall the sheet shows at Medium (all of it where it has none).
	fn shown(self) -> f32 {
		self.h - self.low()
	}

	/// Whether `other` puts the detents where these are, to half a pixel.
	fn same_detents(self, other: Self) -> bool {
		let medium = match (self.medium, other.medium) {
			(Some(a), Some(b)) => (a - b).abs() < 0.5,
			(a, b) => a.is_none() && b.is_none(),
		};
		medium && self.fit == other.fit && (self.h - other.h).abs() < 0.5
	}

	/// Detent `d`'s offset (Large's where Medium has no room, Medium's for
	/// a sheet that fits it).
	fn offset(self, d: Detent) -> f32 {
		match d {
			Detent::Large => self.top(),
			Detent::Medium => self.medium.unwrap_or(0.0),
		}
	}

	/// The highest detent's offset: Large's, or Medium's for a sheet that
	/// fits it.
	fn top(self) -> f32 {
		if self.fit { self.low() } else { 0.0 }
	}

	/// Whether the sheet at detent `d` floats short of the top (inset with
	/// round corners: `.ps-mid`).
	fn floats(self, d: Detent) -> bool {
		self.medium.is_some() && (self.fit || d == Detent::Medium)
	}

	/// The lowest detent's offset.
	fn low(self) -> f32 {
		self.medium.unwrap_or(0.0)
	}

	/// The offset of a sheet out of sight.
	fn out(self) -> f32 {
		self.h + OUT_PAD
	}

	/// The detents' offsets.
	fn detents(self) -> impl Iterator<Item = f32> {
		(!self.fit).then_some(0.0).into_iter().chain(self.medium)
	}

	/// The scrim's opacity with the sheet at `at`: full down to the lowest
	/// detent, fading out on the way out.
	fn shade(self, at: f32) -> f32 {
		let low = self.low();
		(1.0 - (at - low) / (self.out() - low).max(1.0)).clamp(0.0, 1.0)
	}

	/// The foot's offset with the sheet at `at`: it stays at the window's
	/// foot down to the lowest detent, then leaves with the sheet.
	fn foot(self, at: f32) -> f32 {
		-at.clamp(0.0, self.low())
	}

	/// How far the sheet at `at` has risen from its lowest detent (0: it
	/// floats there, inset with round corners) to Large (1: edge to edge). A
	/// sheet with Large only stands at 1, one that fits Medium at 0.
	fn rise(self, at: f32) -> f32 {
		match self.medium {
			Some(_) if self.fit => 0.0,
			Some(m) if m > 0.0 => 1.0 - (at / m).clamp(0.0, 1.0),
			_ => 1.0,
		}
	}

	/// The sheet's scale with it at `at`: narrower by its float inset on
	/// either side short of Large, growing to its full width as it rises
	/// (about its top center, phone-sheet.css `transform-origin`).
	fn scale(self, at: f32) -> f32 {
		let inset = FLOAT_INSET * (1.0 - self.rise(at));
		1.0 - 2.0 * inset / self.vw.max(1.0)
	}

	/// The sheet's `transform` with it at `at`: its offset below Large and
	/// [`Self::scale`].
	fn transform(self, at: f32) -> [Transform; 2] {
		[Transform::translate_y(at), Transform::scale(self.scale(at))]
	}

	/// The sheet's `clip-path` with it at `at`, in its own (unscaled) px:
	/// what it overhangs its visible foot by cut off, that foot the window's
	/// less the float inset (down to the lowest detent, then leaving with
	/// the sheet), its corners going from Large's square-bottomed top ones to
	/// the floating sheet's all round as it sinks; none at Large.
	fn clip(self, at: f32) -> Css {
		let sink = 1.0 - self.rise(at);
		let s = self.scale(at);
		let foot = self.vh - FLOAT_INSET * sink + (at - self.low()).max(0.0);
		let bottom = self.vh - self.h + at + self.h * s;
		let cut = (bottom - foot) / s;
		if cut < 0.5 && sink < 0.01 {
			return Css::Keyword(Keyword::None);
		}
		let top = (TOP_R + (FLOAT_R - TOP_R) * sink) / s;
		let low = FLOAT_R * sink / s;
		Css::from(InsetRect {
			top:    Length::ZERO,
			right:  Length::ZERO,
			bottom: Length::from(cut.max(0.0)),
			left:   Length::ZERO,
			radii:  [
				(Length::from(top), Length::from(top)),
				(Length::from(top), Length::from(top)),
				(Length::from(low), Length::from(low)),
				(Length::from(low), Length::from(low)),
			],
		})
	}

	/// Where a sheet let go at `at` moving `v` px/s (down positive) lands:
	/// closed (`None`) past [`DISMISS`] of its height below the lowest
	/// detent or flicked down from below it, else the detent nearest where
	/// its throw would coast.
	fn land(self, at: f32, v: f32) -> Option<Detent> {
		let low = self.low();
		if at > low + DISMISS * (self.h - low).max(1.0) || (v > FLICK && at > low) {
			return None;
		}
		let to = project(f64::from(at), f64::from(v)) as f32;
		Some(match self.medium {
			Some(_) if self.fit => Detent::Medium,
			Some(m) if (to - m).abs() < to.abs() => Detent::Medium,
			_ => Detent::Large,
		})
	}
}

#[derive(Clone, Copy)]
enum SheetAction {
	Close,
	Pop,
	Escape,
}

fn sheet_action(doc: &mut Document, action: &SheetAction) -> bool {
	match action {
		SheetAction::Close => super::defer(doc, close),
		SheetAction::Pop => super::defer(doc, |app| {
			pop(app);
		}),
		SheetAction::Escape => super::defer(doc, |app| {
			escape(app);
		}),
	}
	true
}

fn child(ui: &Document, parent: NodeId, class: &str) -> NodeId {
	ui.children(parent)
		.iter()
		.copied()
		.find(|&node| ui.has_class(node, class))
		.expect("mounted phone sheet slot")
}

fn scrim_node(ui: &Document) -> NodeId {
	ui.get_element_by_id("tn-ps-scrim")
		.expect("mounted sheet presenter")
}

fn body_node(ui: &Document, root: NodeId) -> NodeId {
	child(ui, root, "ps-body")
}

fn foot_node(ui: &Document, root: NodeId) -> NodeId {
	child(ui, root, "ps-foot")
}

fn focused_field(ui: &Document, root: NodeId) -> Option<NodeId> {
	let focus = ui.focused()?;
	let field =
		ui.closest(focus, "input, textarea, [contenteditable], [role=textbox], [role=searchbox]")?;
	(ui.visible(field) && ui.ancestors(field).any(|a| a == root)).then_some(field)
}

fn sheet_nodes(ui: &Document, root: NodeId) -> (NodeId, NodeId, NodeId) {
	(root, foot_node(ui, root), scrim_node(ui))
}

struct PendingRefit {
	focus: bool,
}

/// A keyboard resize, a focus change and a page patch can all arrive in one
/// frame. Read their final layout together, without triggering a new render.
fn schedule_refit(ui: &mut Document, root: NodeId, focus: bool) {
	if let Some(pending) = ui.state_mut::<PendingRefit>(root) {
		pending.focus |= focus;
		return;
	}
	ui.set_state(root, PendingRefit { focus });
	ui.after_layout(root, move |doc| {
		let Some(pending) = doc.take_state::<PendingRefit>(root) else {
			return;
		};
		super::defer_tracked(doc, move |app| {
			if app
				.phone_ui
				.sheet
				.open
				.as_ref()
				.is_some_and(|o| o.root == root)
			{
				refit(app, pending.focus);
			}
		});
	});
}

/// Opens a sheet as `spec` says, `build` filling its parts; a sheet already
/// open goes at once. Phone shell only; the drawer, menus and the palette
/// close.
pub fn open(app: &mut Tern, spec: Spec, build: impl FnOnce(&mut Tern, Parts)) {
	if !super::phone::on(app) {
		return;
	}
	teardown(app);
	menus::close(app);
	palette::close(app);
	super::phone::close(app);
	let prev = app.ui.focused();
	let typing = softkeys::engaged(app);
	let Spec {
		title,
		sub,
		dismiss,
		detent,
		medium,
		confirm,
		stay_low,
		fit_back,
		class,
		skins,
		on_close,
	} = spec;
	let ui = &mut app.ui;
	let body = ui.body();
	let scrim = scrim_node(ui);
	ui.add_class(scrim, "ps-scrim");
	ui.remove_attr(scrim, "hidden");
	let mut start = NodeId::default();
	let mut lead = NodeId::default();
	let mut titles = NodeId::default();
	let mut end = NodeId::default();
	let mut done = NodeId::default();
	let mut page = NodeId::default();
	let mut foot = NodeId::default();
	let root = ui!(retain ui, body =>
		<section class="ps-sheet" role="dialog" aria-modal="true" aria-labelledby="ps-title"
			tabindex="-1"
			on:keydown={|doc, ev| {
				if ev.key == Some(Key::Escape)
					&& !(ev.mods.primary || ev.mods.secondary || ev.mods.alt)
				{
					ev.prevent();
					ev.stop();
					doc.emit(ev.current, SheetAction::Escape);
				}
			}}
			on:pointerdown={|doc, ev| {
				if ev.button != PointerButton::Primary {
					return;
				}
				// The arena chooses a drag or scroll before delivering the move.
				let ways = if doc.closest(ev.target, ".ps-grab, .ps-head").is_some() {
					"y"
				} else if let Some(body) = doc.closest(ev.target, ".ps-body") {
					if doc.has_class(ev.current, "ps-mid") {
						"y"
					} else if doc.node(body).scroll[1] <= 0.5 {
						"down"
					} else {
						return;
					}
				} else {
					return;
				};
				doc.set_attr(ev.current, "data-gesture-drag", ways);
				let y = ev.y;
				crate::view::defer(doc, move |app| down(app, y));
			}}
			on:pointermove={|doc, ev| {
				if doc.gesture_won(ev.current) {
					let (x, y, time) = (ev.x, ev.y, ev.time);
					crate::view::defer(doc, move |app| moved(app, x, y, time));
				}
			}}
			on:pointerup={|doc, ev| {
				doc.remove_attr(ev.current, "data-gesture-drag");
				let time = ev.time;
				crate::view::defer(doc, move |app| up(app, time));
			}}
			on:pointercancel={|doc, ev| {
				doc.remove_attr(ev.current, "data-gesture-drag");
				crate::view::defer(doc, cancelled);
			}}>
			<div class="ps-grab" aria-hidden="true"><span class="ps-grabber"/></div>
			<header class="ps-head">
				<span ref={&mut start} class="ps-side ps-start">
					<button id="ps-cancel" class="ps-cancel" type="button" hidden
						on:click={SheetAction::Close}>{tr!("phone.sheet.cancel")}</button>
					<button id="ps-back" class="ps-back" type="button" hidden
						on:click={SheetAction::Pop}>
						<i:back/><span id="ps-back-t" class="ps-back-t"/>
					</button>
					<span ref={&mut lead} class="ps-lead" aria-hidden="true"/>
				</span>
				<span ref={&mut titles} class="ps-titles">
					<h2 id="ps-title" class="ps-title"/>
					<span id="ps-sub" class="ps-sub" hidden/>
				</span>
				<span ref={&mut end} class="ps-side ps-end">
					<button ref={&mut done} class="ps-done" type="button"
						on:click={SheetAction::Close}>{tr!("phone.sheet.done")}</button>
				</span>
			</header>
			<div class="ps-body"
				on:wheel={|doc, ev| {
					let dy = ev.delta[1];
					crate::view::defer(doc, move |app| wheel(app, dy));
				}}>
				<div ref={&mut page} class="ps-page"/>
			</div>
			<footer ref={&mut foot} class="ps-foot" hidden/>
		</section>
	);
	if let Some(class) = class {
		ui.add_class(root, class);
	}
	ui.toggle_class(root, "ps-confirm", confirm);
	ui.attach_component_sheets(
		root,
		"tn-phone-sheet",
		[&super::tabbar::TABS, &super::phone::PHONE, &SHEET, &super::phone::AGENT]
			.into_iter()
			.chain(skins),
	);
	// The scrim and dialog share a host pack. Keep them adjacent so a
	// consumer skin can pair its scrim with a specific sheet class.
	ui.insert_before(body, scrim, Some(root));
	ui.show_top_layer(
		scrim,
		stencil_ui::top_layer::LayerTier::Sheet,
		stencil_ui::top_layer::InputTrap::None,
	);
	ui.show_top_layer(
		root,
		stencil_ui::top_layer::LayerTier::Sheet,
		stencil_ui::top_layer::InputTrap::None,
	);
	ui.on_layer_dismiss(root, move |doc| {
		doc.emit(root, SheetAction::Escape);
	});
	ui.on_action(root, sheet_action);
	ui.on_capture(root, EventKind::FocusIn, move |doc, _| schedule_refit(doc, root, true));
	let scroller = body_node(ui, root);
	for node in [scroller, page] {
		ui.observe_size(node, move |doc, _, _| schedule_refit(doc, root, false));
	}
	ui.set_attr(done, "hidden", dismiss == Dismiss::Cancel);
	ui.set_focus_boundary(root, true);
	let parts = Parts { root, start, end, lead, done, page, foot };
	let o = Open {
		root,
		pages: vec![Page { title, sub, scroll: 0.0, leave: None }],
		dismiss,
		medium,
		confirm,
		stay_low,
		fit_back,
		detent,
		home: match detent {
			Detent::Medium => Home::Low,
			Detent::Large => Home::At(detent, f32::INFINITY),
		},
		keyboard: app.phone_ui.sheet.keyboard,
		raised: false,
		whole: None,
		at: 0.0,
		geom: Geom::default(),
		page: 0.0,
		field: None,
		prev,
		typing,
		on_close,
		press: None,
		drag: None,
		runs: Vec::new(),
	};
	show_head(ui, &o);
	app.phone_ui.sheet.open = Some(o);
	build(app, parts);
	let ui = &mut app.ui;
	if confirm {
		let first = ui.children(page).first().copied();
		ui.insert_before(page, titles, first);
	}
	let footed = !ui.children(parts.foot).is_empty();
	ui.set_attr(parts.foot, "hidden", !footed);
	ui.toggle_class(parts.root, "has-foot", footed);
	if footed {
		ui.observe_size(foot, move |doc, _, size| {
			doc.style(scroller)
				.var("--ps-foot-height", Length::Px(size.h));
			schedule_refit(doc, root, false);
		});
	}
	measure(app);
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	let detent = o.rest();
	// It rises from below the window's foot.
	o.at = o.geom.out();
	let nodes = sheet_nodes(&app.ui, o.root);
	place(&mut app.ui, nodes, o.geom, o.at);
	if focused_field(&app.ui, parts.root).is_none() {
		app.ui.focus(parts.root);
	}
	settle(app, Some(detent), 0.0);
}

/// Whether a sheet is open.
pub const fn is_open(app: &Tern) -> bool {
	app.phone_ui.sheet.open.is_some()
}

/// Closes the open sheet: its pages' and its own close actions run, the
/// keyboard goes back to what had it, and it slides out of sight.
pub fn close(app: &mut Tern) {
	leave(app, 0.0);
}

/// Esc, Android's Back: pops a pushed page, else closes the sheet; whether
/// a sheet was open.
pub fn escape(app: &mut Tern) -> bool {
	if !is_open(app) {
		return false;
	}
	if !pop(app) {
		close(app);
	}
	true
}

/// Moves the open sheet to `detent` on a smooth spring.
pub fn set_detent(app: &mut Tern, detent: Detent) {
	let Some(o) = app.phone_ui.sheet.open.as_ref() else {
		return;
	};
	if o.detent == detent && o.runs.is_empty() && o.at == o.geom.offset(detent) {
		return;
	}
	settle(app, Some(detent), 0.0);
}

/// Puts a [`Spec::stay_low`] sheet's first page at Medium, whether it fits
/// there or not, until the user drags it up.
pub fn lower(app: &mut Tern) {
	if let Some(o) = app.phone_ui.sheet.open.as_mut() {
		o.home = Home::Low;
		schedule_refit(&mut app.ui, o.root, false);
	}
}

/// Has Medium show the first page down to the end of `node`, however tall
/// that is; `None`: as much as fits. Call before the page is laid out.
pub const fn keep_whole(app: &mut Tern, node: Option<NodeId>) {
	if let Some(o) = app.phone_ui.sheet.open.as_mut() {
		o.whole = node;
	}
}

/// The host says whether the software keyboard is `up`; `phone keyboard`
/// stands in for it.
pub fn set_keyboard(app: &mut Tern, up: bool) {
	if std::mem::replace(&mut app.phone_ui.sheet.keyboard, up) != up
		&& let Some(o) = app.phone_ui.sheet.open.as_ref()
	{
		schedule_refit(&mut app.ui, o.root, false);
	}
}

/// Where the open sheet's first page belongs, to take before an action that
/// shortens it and can be undone.
pub fn height(app: &Tern) -> Option<Height> {
	let o = app.phone_ui.sheet.open.as_ref()?;
	Some(Height { root: o.root, home: o.home })
}

/// Undo brought the first page back: so does its sheet's `height`, unless the
/// user chose another since. Call before the page is patched.
pub fn restore_height(app: &mut Tern, height: Option<Height>) {
	if let Some(o) = app.phone_ui.sheet.open.as_mut()
		&& let Some(height) = height
		&& o.root == height.root
	{
		let chosen = match (o.home, height.home) {
			(Home::Low, _) => false,
			(Home::At(now, _), Home::At(was, _)) => now != was,
			(Home::At(..), Home::Low) => true,
		};
		if !chosen {
			o.home = height.home;
		}
	}
}

/// Pushes a page titled `title` over the shown one, `build` filling it; the
/// header's Back names the page under it, and the sheet grows to Large.
pub fn push(app: &mut Tern, title: impl Into<String>, build: impl FnOnce(&mut Tern, NodeId)) {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	let ui = &mut app.ui;
	let body = body_node(ui, o.root);
	if let Some(top) = o.pages.last_mut() {
		top.scroll = ui.node(body).scroll[1];
		if let Some(node) = ui.children(body).last().copied() {
			ui.set_attr(node, "hidden", true);
		}
	}
	let page = ui.create(Tag::Div);
	ui.append(body, page);
	ui!(patch ui, page => <div class="ps-page"/>);
	ui.set_scroll(body, 0.0, 0.0);
	o.pages
		.push(Page { title: title.into(), sub: None, scroll: 0.0, leave: None });
	let root = o.root;
	show_head(ui, o);
	slide(ui, page, PUSH);
	ui.observe_size(page, move |doc, _, _| schedule_refit(doc, root, false));
	build(app, page);
	measure(app);
	set_detent(app, Detent::Large);
}

/// Follow the window immediately, and content changes on the sheet spring.
/// Compare the old viewport here, before *any* refit can consume its change.
fn refit(app: &mut Tern, focus: bool) {
	let Some(o) = app.phone_ui.sheet.open.as_ref() else {
		return;
	};
	if o.drag.is_some() {
		return;
	}
	let was = o.geom;
	measure(app);
	let keyboard = app.phone_ui.sheet.keyboard;
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	let ui = &mut app.ui;
	let body = body_node(ui, o.root);
	let typing = focused_field(ui, o.root);
	let field = typing
		.filter(|&f| ui.ancestors(f).any(|a| a == body))
		.map(|node| FieldLayout {
			node,
			y: ui.offset_in(node, body).y,
			h: ui.box_size(node).h,
			room: ui.content_size(body).h,
		});
	let resized = was.vh != o.geom.vh || was.vw != o.geom.vw;
	let reveal = field.filter(|_| focus || resized || field != o.field);
	o.field = field;

	// At Medium the body is clipped and a pan moves the sheet instead of
	// scrolling it. Grow for the keyboard or a newly obscured field, not
	// on every render while someone is dragging or reading the form.
	let covered = reveal.is_some_and(|f| {
		let top = ui.scrolled_offset_in(f.node, body).y;
		top < 0.0 || top + f.h > f.room - o.geom.offset(o.detent)
	});
	let lower = o.geom.vh < was.vh;
	let rose = !std::mem::replace(&mut o.keyboard, keyboard) && keyboard;
	// Android's Back can take a browser's keyboard away from a field that
	// keeps the focus: the page only gets taller.
	if cfg!(wasm) && o.geom.vw == was.vw && o.geom.vh > was.vh {
		o.raised = false;
	}
	// A sheet that stays low tells the keyboard from a window that turned or
	// shares the screen. The host may say so after the window got lower.
	let over = if o.stay_low {
		keyboard && (lower || rose)
	} else {
		lower
	};
	let grow = !o.geom.fit && (covered || (typing.is_some() && over));
	let detent = if grow {
		o.raised = keyboard;
		Detent::Large
	} else {
		o.rest()
	};
	if resized {
		stop(ui, o);
		o.detent = detent;
		o.at = o.geom.offset(detent);
		ui.toggle_class(o.root, "ps-mid", o.geom.floats(detent));
		let nodes = sheet_nodes(ui, o.root);
		place(ui, nodes, o.geom, o.at);
	} else if o.detent != detent || !o.geom.same_detents(was) {
		settle(app, Some(detent), 0.0);
	}
	if let Some(f) = reveal {
		app.ui
			.scroll_into_view_within(f.node, body, ScrollBlock::Nearest);
	}
}

/// Runs `f` when the shown page pops or the sheet closes (a page's draft
/// applying as you leave it).
pub fn on_leave(app: &mut Tern, f: impl FnOnce(&mut Tern) + 'static) {
	if let Some(top) = app
		.phone_ui
		.sheet
		.open
		.as_mut()
		.and_then(|o| o.pages.last_mut())
	{
		top.leave = Some(Box::new(f));
	}
}

/// Retitles the shown page: its title and the line under it (a count or
/// a place that changed while it shows).
pub fn retitle(app: &mut Tern, title: impl Into<String>, sub: Option<String>) {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	if let Some(top) = o.pages.last_mut() {
		top.title = title.into();
		top.sub = sub;
	}
	show_head(&mut app.ui, o);
	fit_head(&mut app.ui, o);
}

/// How many pages the open sheet shows stacked (none while closed).
pub fn depth(app: &Tern) -> usize {
	app.phone_ui
		.sheet
		.open
		.as_ref()
		.map_or(0, |o| o.pages.len())
}

/// Pops the shown page back to the one under it; false at the first page.
pub fn pop(app: &mut Tern) -> bool {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return false;
	};
	if o.pages.len() < 2 {
		return false;
	}
	let Some(mut gone) = o.pages.pop() else {
		return false;
	};
	let ui = &mut app.ui;
	let body = body_node(ui, o.root);
	if let Some(node) = ui.children(body).last().copied() {
		ui.remove(node);
	}
	if let Some(top) = o.pages.last()
		&& let Some(node) = ui.children(body).last().copied()
	{
		ui.remove_attr(node, "hidden");
		ui.set_scroll(body, 0.0, top.scroll);
		slide(ui, node, -PUSH / 2.0);
	}
	show_head(ui, o);
	if let Some(f) = gone.leave.take() {
		f(app);
	}
	// The page shown again kept its size while hidden: no observer tells it.
	refit(app, false);
	true
}

/// What the open sheet shows (automation state).
pub fn state(app: &Tern) -> Value {
	app.phone_ui.sheet.open.as_ref().map_or(Value::Null, |o| {
		json!({
			"detent": match o.detent {
				Detent::Medium => "medium",
				Detent::Large => "large",
			},
			"pages": o.pages.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(),
			"dragging": o.drag.is_some(),
		})
	})
}

/// Has a [`Spec::fit_back`] sheet's Back drop its name (`.ps-tight`) where
/// that would leave the shown page's title no room, or push Done out of the
/// window.
fn fit_head(ui: &mut Document, o: &Open) {
	if !o.fit_back {
		return;
	}
	let title = ui.get_element_by_id("ps-title").expect("sheet title");
	let Some(head) = ui.closest(title, ".ps-head") else {
		return;
	};
	ui.remove_class(head, "ps-tight");
	if o.pages.len() > 1 {
		ui.rect(head).raw();
		let shown = ui.box_size(title).w;
		if shown < TITLE_MIN && ui.scroll_size(title).w > shown + 0.5 {
			ui.add_class(head, "ps-tight");
		}
	}
}

/// Shows the header for the shown page: its title and line, Back naming
/// the page under it (Cancel gives way to it), the lead only on the first.
fn show_head(ui: &mut Document, o: &Open) {
	let n = o.pages.len();
	let Some(top) = o.pages.last() else {
		return;
	};
	let sub = ui.get_element_by_id("ps-sub").expect("sheet subtitle");
	let title = ui.get_element_by_id("ps-title").expect("sheet title");
	let cancel = ui.get_element_by_id("ps-cancel").expect("sheet cancel");
	let back = ui.get_element_by_id("ps-back").expect("sheet back");
	let pushed = n > 1;
	ui.toggle_class(o.root, "ps-pushed", pushed);
	ui.set_attr(back, "hidden", !pushed);
	ui.set_attr(cancel, "hidden", pushed || o.dismiss != Dismiss::Cancel);
	ui.set_text(title, &top.title);
	ui.set_text(sub, top.sub.as_deref().unwrap_or_default());
	ui.set_attr(sub, "hidden", top.sub.is_none());
	if let Some(under) = pushed.then(|| &o.pages[n - 2]) {
		let label = ui.get_element_by_id("ps-back-t").expect("back label");
		// A program can name that page: Back is heard as it is drawn.
		let page = &*marked(&under.title, HiddenText::Mark);
		ui.set_text(label, page);
		ui.set_attr(back, "aria-label", tr!("phone.sheet.back_to", page = page));
	}
}

/// Slides page `page` in from `share` of the window's width on a smooth
/// spring, fading in.
fn slide(ui: &mut Document, page: NodeId, share: f32) {
	let from = f64::from(ui.viewport.w * share);
	SpringAnimation::smooth().run(
		ui,
		page,
		Fill::None,
		move |x, _, _| {
			Keyframe::new()
				.set(P::Transform, Transform::translate_x(from * (1.0 - x)))
				.set(P::Opacity, x.clamp(0.0, 1.0))
		},
		SpringCallbacks::default(),
	);
}

/// Measures the open sheet's detents in the window as it is, and tells the
/// sheets Medium's height (`--ps-mid` on the root, px).
fn measure(app: &mut Tern) {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	let (vw, vh) = (app.ui.viewport.w, app.ui.viewport.h);
	let ui = &mut app.ui;
	fit_head(ui, o);
	// Laid out, untransformed: the sheet's height at Large, and what it asks
	// for: the sheet less the body's room plus the page, or its header over
	// a foot that holds more (Carly's conversation docks in the foot).
	ui.rect(o.root).raw();
	let h = ui.box_size(o.root).h;
	let body = body_node(ui, o.root);
	let foot = foot_node(ui, o.root);
	let page = ui.children(body).last().copied().unwrap_or(body);
	o.page = ui.box_size(page).h;
	let paged = h - ui.content_size(body).h + o.page;
	let footed = h - ui.client_size(body).h + ui.box_size(foot).h;
	let content = paged.max(footed);
	let was = o.geom.shown();
	o.geom = if o.confirm {
		Geom::within(h, vw, vh, h, content, o.medium)
	} else {
		let least = o
			.whole
			.filter(|&node| o.pages.len() == 1 && ui.contains(node))
			.map_or(0.0, |node| {
				let end = ui.offset_in(node, page).y + ui.box_size(node).h;
				content - (o.page - end)
			});
		Geom::showing(vw, vh, h, content, least, o.medium)
	};
	let shown = o.geom.shown();
	if (shown - was).abs() >= 0.5 {
		let html = ui.root();
		ui.style(html).var("--ps-mid", Length::Px(shown));
	}
}

/// Puts the sheet (`nodes`: it, its foot and the scrim) at offset `at`, and
/// tells it how far that has risen (`--ps-rise`, [`Geom::rise`]: its glass
/// turns opaque on the way to Large, phone-sheet.css).
fn place(ui: &mut Document, (root, foot, scrim): (NodeId, NodeId, NodeId), geom: Geom, at: f32) {
	ui.style(root)
		.set(P::Transform, geom.transform(at))
		.set(P::ClipPath, geom.clip(at))
		.var("--ps-rise", geom.rise(at));
	ui.style(foot)
		.set(P::Transform, Transform::translate_y(geom.foot(at)));
	ui.style(scrim).set(P::Opacity, geom.shade(at));
}

/// Stops the springs moving the sheet where they are.
fn stop(ui: &mut Document, o: &mut Open) {
	if let Some(run) = o.runs.first() {
		o.at = run.sample(ui).x as f32;
	}
	for mut run in o.runs.drain(..) {
		run.cancel(ui);
	}
}

/// Springs the open sheet from where it is, moving `v` px/s, to `to` (a
/// detent), on a smooth spring.
fn settle(app: &mut Tern, to: Option<Detent>, v: f32) {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	let Some(detent) = to else {
		return;
	};
	stop(&mut app.ui, o);
	let geom = o.geom;
	let from = o.at;
	o.detent = detent;
	o.at = geom.offset(detent);
	app.ui.toggle_class(o.root, "ps-mid", geom.floats(detent));
	let nodes = sheet_nodes(&app.ui, o.root);
	o.runs = spring(&mut app.ui, nodes, geom, from, v, o.at, SpringAnimation::smooth(), None);
}

/// Runs the springs moving the sheet (`nodes`) from `from` at `v` px/s to
/// `to`, its final place written first so it stays once they end; `then`
/// runs when the sheet's spring settles. None with nothing to move (`then`
/// runs at once).
fn spring(
	ui: &mut Document,
	nodes: (NodeId, NodeId, NodeId),
	geom: Geom,
	from: f32,
	v: f32,
	to: f32,
	track: SpringAnimation,
	then: Option<DocThen>,
) -> Vec<SpringRun> {
	place(ui, nodes, geom, to);
	let (root, foot, scrim) = nodes;
	if (from - to).abs() < 0.5 {
		if let Some(then) = then {
			ui.after_for(root, 0.0, then);
		}
		return Vec::new();
	}
	let track = track.from_state(Spring { x: f64::from(from), v: f64::from(v) }, f64::from(to));
	let callbacks =
		then.map_or_else(SpringCallbacks::default, |then| SpringCallbacks::default().settled(then));
	let sheet = track.run(
		ui,
		root,
		Fill::None,
		move |x, _, _| {
			Keyframe::new()
				.set(P::Transform, geom.transform(x as f32))
				.set(P::ClipPath, geom.clip(x as f32))
		},
		callbacks,
	);
	let foot = track.run(
		ui,
		foot,
		Fill::None,
		move |x, _, _| Keyframe::new().set(P::Transform, Transform::translate_y(geom.foot(x as f32))),
		SpringCallbacks::default(),
	);
	let scrim = track.run(
		ui,
		scrim,
		Fill::None,
		move |x, _, _| Keyframe::new().set(P::Opacity, geom.shade(x as f32)),
		SpringCallbacks::default(),
	);
	vec![sheet, foot, scrim]
}

/// Closes the open sheet moving `v` px/s: see [`close`].
fn leave(app: &mut Tern, v: f32) {
	let Some(mut o) = app.phone_ui.sheet.open.take() else {
		return;
	};
	end_drag(&mut app.ui, &mut o);
	stop(&mut app.ui, &mut o);
	let ui = &mut app.ui;
	let (root, foot, scrim) = sheet_nodes(ui, o.root);
	ui.retire_top_layer(root);
	ui.retire_top_layer(scrim);
	ui.add_class(root, "ps-out");
	ui.add_class(scrim, "ps-out");
	ui.set_attr(root, "aria-hidden", "true");
	if ui
		.focused()
		.is_some_and(|f| f == root || ui.ancestors(f).any(|a| a == root))
	{
		ui.blur();
	}
	let gone: DocThen = Box::new(move |doc| {
		if doc
			.state::<Departure>(scrim)
			.is_some_and(|exit| exit.root == root)
		{
			doc.take_state::<Departure>(scrim);
			remove(doc, root, scrim);
		}
	});
	let nodes = (root, foot, scrim);
	let track = SpringAnimation::new(EXIT, 0.0);
	let runs = spring(ui, nodes, o.geom, o.at, v, o.geom.out(), track, Some(gone));
	ui.set_state(scrim, Departure { root, runs });
	finish(app, o);
}

/// Removes a sheet at once, its close actions still running: another sheet
/// opening, or the shell going.
fn teardown(app: &mut Tern) {
	let scrim = scrim_node(&app.ui);
	if let Some(exit) = app.ui.take_state::<Departure>(scrim) {
		for mut run in exit.runs {
			run.cancel(&mut app.ui);
		}
		remove(&mut app.ui, exit.root, scrim);
	}
	let Some(mut o) = app.phone_ui.sheet.open.take() else {
		return;
	};
	end_drag(&mut app.ui, &mut o);
	stop(&mut app.ui, &mut o);
	// A borrowed live pane must be returned before its frame is removed.
	let root = o.root;
	finish(app, o);
	remove(&mut app.ui, root, scrim);
}

/// Runs a closed sheet's pages' leave actions (the shown one first), then
/// its own, and gives the keyboard back.
fn finish(app: &mut Tern, mut o: Open) {
	let leaves: Vec<_> = o
		.pages
		.iter_mut()
		.rev()
		.filter_map(|p| p.leave.take())
		.collect();
	for f in leaves {
		f(app);
	}
	if let Some(f) = o.on_close.take() {
		f(app);
	}
	// The keyboard and the composer go back as they were, whatever press
	// closed it (a mouse's engages typing): a chat whose composer rested
	// folded stays folded, keyboard down; one typed into spreads again, keys
	// back in its input. Focus goes back only where it was.
	softkeys::resume(app, o.typing);
	if o.typing || o.prev.is_some_and(|n| n != app.ui.body()) {
		stage::return_focus(app, o.prev);
	}
}

/// Releases this presentation without dropping the scrim's subscription.
fn remove(ui: &mut Document, root: NodeId, scrim: NodeId) {
	if !ui.contains(root) {
		return;
	}
	ui.remove(root);
	ui.hide_top_layer(scrim);
	ui.remove_class(scrim, "ps-out");
	ui.remove_class(scrim, "ps-scrim");
	ui.set_attr(scrim, "hidden", true);
}

// ------------------------------------------------------------------ input

/// Scrolling the body at Medium grows the sheet to Large first.
fn wheel(app: &mut Tern, dy: f32) {
	if let Some(o) = app.phone_ui.sheet.open.as_mut()
		&& o.detent == Detent::Medium
		&& o.geom.medium.is_some()
		&& !o.geom.fit
		&& dy > 0.0
	{
		o.pick(Detent::Large);
		set_detent(app, Detent::Large);
	}
}

/// A press on the sheet: on the grabber or header, or on the body at
/// Medium or at its top, it may drag the sheet ([`moved`]). A sheet in
/// flight is caught where it is.
fn down(app: &mut Tern, y: f32) {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	if o.drag.is_some() {
		return;
	}
	let ui = &mut app.ui;
	o.press = Some(y);
	if !o.runs.is_empty() {
		stop(ui, o);
		let nodes = sheet_nodes(ui, o.root);
		place(ui, nodes, o.geom, o.at);
	}
}

/// Follows a vertical drag awarded to the sheet by the gesture arena.
fn moved(app: &mut Tern, x: f32, y: f32, time: f64) {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	if o.drag.is_some() {
		follow(app, y, time);
		return;
	}
	let Some(y0) = o.press.take() else {
		return;
	};
	app.ui.add_class(o.root, "ps-drag");
	let mut tracker = VelocityTracker::default();
	tracker.add(time, f64::from(x), f64::from(y0));
	o.drag = Some(Drag { y0, from: o.at, at: o.at, tracker });
	follow(app, y, time);
}

/// Moves the sheet with the pointer at `y` (document time `t`), rubber
/// banding above its top detent; crossing a detent taps an impact.
fn follow(app: &mut Tern, y: f32, t: f64) {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	let Some(d) = o.drag.as_mut() else {
		return;
	};
	d.tracker.add(t, 0.0, f64::from(y));
	let raw = d.from + (y - d.y0);
	let top = o.geom.top();
	let at = if raw < top {
		top + rubber_band(f64::from(raw - top), f64::from(o.geom.h)) as f32
	} else {
		raw
	};
	let was = d.at;
	d.at = at;
	o.at = at;
	let crossed = o
		.geom
		.detents()
		.any(|p| (was < p && at >= p) || (was > p && at <= p));
	let nodes = sheet_nodes(&app.ui, o.root);
	place(&mut app.ui, nodes, o.geom, at);
	if crossed {
		touch::haptic(app, Haptic::Light);
	}
}

/// The pointer let go: a drag lands where its throw takes it ([`Geom::land`]);
/// a press that caught the sheet in flight sends it on to its nearest detent.
fn up(app: &mut Tern, time: f64) {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	o.press = None;
	let Some(drag) = o.drag.take() else {
		if o.runs.is_empty() && o.at != o.geom.offset(o.detent) {
			let to = o.release(o.at, 0.0).unwrap_or(o.detent);
			settle(app, Some(to), 0.0);
		}
		return;
	};
	app.ui.remove_class(o.root, "ps-drag");
	let v = drag.tracker.velocity(time).y as f32;
	match o.release(drag.at, v) {
		Some(to) => settle(app, Some(to), v),
		None => leave(app, v),
	}
}

/// The system took the pointer: the sheet goes back to its detent, never
/// treating the cancellation as a throw.
fn cancelled(app: &mut Tern) {
	let Some(o) = app.phone_ui.sheet.open.as_mut() else {
		return;
	};
	o.press = None;
	if o.drag.is_some() {
		end_drag(&mut app.ui, o);
		let detent = o.detent;
		settle(app, Some(detent), 0.0);
	}
}

/// Forgets a drag under way.
fn end_drag(ui: &mut Document, o: &mut Open) {
	o.press = None;
	if o.drag.take().is_some() {
		ui.remove_class(o.root, "ps-drag");
	}
}

// ------------------------------------------------------------------ parts

/// A heading over a group (`.ps-section`).
pub fn section(ui: &mut Document, parent: NodeId, label: &str) -> NodeId {
	let node = ui.create(Tag::H3);
	ui.append(parent, node);
	ui!(patch ui, node => <h3 class="ps-section">{label}</h3>)
}

/// A group of rows (`.ps-group`), named `label` for assistive tech.
pub fn group(ui: &mut Document, parent: NodeId, label: &str) -> NodeId {
	let node = ui.create(Tag::Div);
	ui.append(parent, node);
	ui!(patch ui, node => <div class="ps-group" role="group" aria-label={label}/>)
}

/// A row's trailing part.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Trail {
	/// Nothing.
	#[default]
	None,
	/// A chevron: it pushes a page or opens a picker.
	Chevron,
	/// A switch, on or off: the row is the switch.
	Switch(bool),
}

/// A row in a group (`.ps-row`): icon, label, value, chevron or switch.
#[derive(Default)]
pub struct Row {
	/// Its label.
	label:    String,
	/// Its icon.
	icon:     Option<AnyIcon>,
	/// Its value, at its end.
	value:    Option<String>,
	/// Its trailing part.
	trail:    Trail,
	/// 56 px rather than 44.
	tall:     bool,
	/// The destructive tone.
	bad:      bool,
	/// It can't run now.
	disabled: bool,
	/// Its tooltip (why it is disabled).
	title:    Option<String>,
	/// A name scenarios find it by (`data-key`).
	key:      Option<&'static str>,
	/// What a press does.
	click:    Option<Tap>,
	/// What flipping its switch does, with the new state.
	toggle:   Option<Flip>,
}

impl Row {
	/// A row labeled `label`.
	pub fn new(label: impl Into<String>) -> Self {
		Self { label: label.into(), ..Self::default() }
	}

	/// Its icon, of any set (a plugin's own too), sized by the row.
	pub fn icon(mut self, icon: impl IconSet) -> Self {
		self.icon = Some(icon.any());
		self
	}

	/// Its value, at its end.
	pub fn value(mut self, value: impl Into<String>) -> Self {
		self.value = Some(value.into());
		self
	}

	/// A chevron at its end.
	pub const fn chevron(mut self) -> Self {
		self.trail = Trail::Chevron;
		self
	}

	/// A switch at its end, `on` or off; a press flips it and runs `f` with
	/// the new state.
	pub fn switch(mut self, on: bool, f: impl Fn(&mut Document, bool) + 'static) -> Self {
		self.trail = Trail::Switch(on);
		self.toggle = Some(Rc::new(f));
		self
	}

	/// 56 px tall.
	pub const fn tall(mut self) -> Self {
		self.tall = true;
		self
	}

	/// The destructive tone.
	pub const fn destructive(mut self) -> Self {
		self.bad = true;
		self
	}

	/// Disabled when `disabled`.
	pub const fn disabled(mut self, disabled: bool) -> Self {
		self.disabled = disabled;
		self
	}

	/// Its tooltip.
	pub fn title(mut self, title: impl Into<String>) -> Self {
		self.title = Some(title.into());
		self
	}

	/// The name scenarios find it by (`data-key`).
	pub const fn key(mut self, key: &'static str) -> Self {
		self.key = Some(key);
		self
	}

	/// What a press does.
	pub fn on_click(mut self, f: impl Fn(&mut Document) + 'static) -> Self {
		self.click = Some(Rc::new(f));
		self
	}

	/// Appends it to `group`; returns it.
	pub fn mount(self, ui: &mut Document, group: NodeId) -> NodeId {
		let row = ui.create(Tag::Button);
		ui.append(group, row);
		let checked = match self.trail {
			Trail::Switch(on) => Some(if on { "true" } else { "false" }),
			_ => None,
		};
		ui!(patch ui, row =>
			<button class="ps-row" class:lg={self.tall} class:bad={self.bad} type="button"
				role={checked.map(|_| "switch")} aria-checked={checked} disabled={self.disabled}
				title={self.title.as_deref()} data-key={self.key}>
				if let Some(icon) = self.icon { <FittedIcon props={icon} aria-hidden="true"/> }
				<span class="ps-lbl">{self.label}</span>
				if let Some(value) = self.value { <span class="ps-val">{value}</span> }
				if self.trail == Trail::Chevron {
					<span class="ps-chev" aria-hidden="true"><i:chev-r/></span>
				}
				if checked.is_some() {
					<span class="ps-sw" aria-hidden="true"><i/></span>
				}
			</button>
		);
		if self.disabled {
			return row;
		}
		let (click, toggle) = (self.click, self.toggle);
		ui.on(row, EventKind::Click, move |doc, _| {
			if let Some(f) = &toggle {
				let now = !matches!(doc.attr(row, "aria-checked"), Some(stencil_ui::AttrValue::Str(v)) if v == "true");
				doc.set_attr(row, "aria-checked", if now { "true" } else { "false" });
				crate::view::defer(doc, |app| touch::haptic(app, Haptic::Selection));
				f(doc, now);
			}
			if let Some(f) = &click {
				f(doc);
			}
		});
		row
	}
}

/// A row holding a control of its own (`.ps-row.ps-ctl`: a [`stepper`],
/// color dots) after its icon and label; returns it, for the control.
pub fn control_row(ui: &mut Document, group: NodeId, label: &str, icon: Option<Icon>) -> NodeId {
	let row = ui.create(Tag::Div);
	ui.append(group, row);
	ui!(patch ui, row =>
		<div class="ps-row ps-ctl" role="group" aria-label={label}>
			if let Some(icon) = icon { <i:{icon} aria-hidden="true"/> }
			<span class="ps-lbl" aria-hidden="true">{label}</span>
		</div>
	)
}

/// The quick tiles' grid (`.ps-tiles`).
pub fn tiles(ui: &mut Document, parent: NodeId) -> NodeId {
	let node = ui.create(Tag::Div);
	ui.append(parent, node);
	ui!(patch ui, node => <div class="ps-tiles"/>)
}

/// A quick tile (`.ps-tile`): icon, label, and a line under it.
#[derive(Default)]
pub struct Tile {
	/// Its label.
	label:    String,
	/// Its icon.
	icon:     Option<Icon>,
	/// The line under the label.
	meta:     Option<String>,
	/// It can't run now.
	disabled: bool,
	/// A name scenarios find it by (`data-key`).
	key:      Option<&'static str>,
	/// What a press does.
	click:    Option<Tap>,
}

impl Tile {
	/// A tile labeled `label` wearing `icon`.
	pub fn new(label: impl Into<String>, icon: Icon) -> Self {
		Self { label: label.into(), icon: Some(icon), ..Self::default() }
	}

	/// The line under its label.
	pub fn meta(mut self, meta: impl Into<String>) -> Self {
		self.meta = Some(meta.into());
		self
	}

	/// Disabled when `disabled`.
	pub const fn disabled(mut self, disabled: bool) -> Self {
		self.disabled = disabled;
		self
	}

	/// The name scenarios find it by (`data-key`).
	pub const fn key(mut self, key: &'static str) -> Self {
		self.key = Some(key);
		self
	}

	/// What a press does.
	pub fn on_click(mut self, f: impl Fn(&mut Document) + 'static) -> Self {
		self.click = Some(Rc::new(f));
		self
	}

	/// Appends it to `tiles`; returns it.
	pub fn mount(self, ui: &mut Document, tiles: NodeId) -> NodeId {
		let tile = ui.create(Tag::Button);
		ui.append(tiles, tile);
		ui!(patch ui, tile =>
			<button class="ps-tile" type="button" disabled={self.disabled} data-key={self.key}>
				if let Some(icon) = self.icon { <i:{icon} aria-hidden="true"/> }
				<span class="ps-tl">{self.label}</span>
				if let Some(meta) = self.meta { <span class="ps-tm">{meta}</span> }
			</button>
		);
		if self.disabled {
			return tile;
		}
		if let Some(f) = self.click {
			ui.on(tile, EventKind::Click, move |doc, _| f(doc));
		}
		tile
	}
}

/// A stepper's parts.
#[derive(Clone, Copy, Debug)]
pub struct Stepper {
	/// `.ps-step`.
	pub root:  NodeId,
	/// −.
	pub minus: NodeId,
	/// The value between.
	pub value: NodeId,
	/// +.
	pub plus:  NodeId,
}

/// A − value + stepper (`.ps-step`) for `label`, showing `value`, appended
/// to `parent` (a [`control_row`]); − and + run `minus` and `plus`, which
/// show the new value ([`Stepper::value`]).
pub fn stepper(
	ui: &mut Document,
	parent: NodeId,
	label: &str,
	value: &str,
	minus: impl Fn(&mut Document) + 'static,
	plus: impl Fn(&mut Document) + 'static,
) -> Stepper {
	let mut minus_btn = NodeId::default();
	let mut value_node = NodeId::default();
	let mut plus_btn = NodeId::default();
	let root = ui.create(Tag::Span);
	ui.append(parent, root);
	ui!(patch ui, root =>
		<span class="ps-step">
			<button ref={&mut minus_btn} class="ps-step-b" type="button" aria-label={tr!("phone.sheet.less", label = label)}
				on:click={move |doc, _| minus(doc)}><i:minus/></button>
			<span ref={&mut value_node} class="ps-step-v" role="status" aria-live="polite">{value}</span>
			<button ref={&mut plus_btn} class="ps-step-b" type="button" aria-label={tr!("phone.sheet.more", label = label)}
				on:click={move |doc, _| plus(doc)}><i:plus/></button>
		</span>
	);
	Stepper { root, minus: minus_btn, value: value_node, plus: plus_btn }
}

/// The white primary pill (`.ps-primary`) in the sheet's foot `foot`: the
/// sheet's one primary action.
pub fn primary(
	ui: &mut Document,
	foot: NodeId,
	label: &str,
	f: impl Fn(&mut Document) + 'static,
) -> NodeId {
	let btn = ui.create(Tag::Button);
	ui.append(foot, btn);
	ui!(patch ui, btn =>
		<button class="ps-primary" type="button" on:click={move |doc, _| f(doc)}>
			{label}
		</button>
	)
}

// ------------------------------------------------------------------ undo toast

/// Shows an Undo toast saying `text`; its Undo runs `undo` (with a
/// selection tick). On the phone it rises at the bottom, in thumb reach,
/// over a terminal's key row or a chat's composer.
///
/// Over the Hosts page's bar of pills it is marked `.ps-over-bar`
/// (`phone-settings-hosts.css`). Returns the toast's element.
pub fn undo_toast(
	app: &mut Tern,
	text: &str,
	undo: impl Fn(&mut Tern) + 'static,
) -> Option<NodeId> {
	let undo = Rc::new(undo);
	let notice = ToastSpec { level: ToastLevel::Success, text, ..ToastSpec::default() };
	let toast = notice.action(&mut app.ui, &tr!("phone.sheet.undo"), "", move |doc| {
		let undo = Rc::clone(&undo);
		crate::view::defer(doc, move |app| {
			touch::haptic(app, Haptic::Selection);
			undo(app);
		});
	})?;
	if !super::phone::on(app) {
		return Some(toast);
	}
	app.ui
		.attach_component_sheets(toast, stencil_kit::TOAST_HOST, &[
			SHEET,
			super::prefs::PHONE_SETTINGS_HOSTS,
		]);
	app.ui.add_class(toast, "ps-undo");
	let over_bar = app
		.ui
		.query_all(".pf.sheet.on .tn-hl-bar")
		.is_ok_and(|bars| !bars.is_empty());
	if over_bar {
		app.ui.add_class(toast, "ps-over-bar");
	}
	if let Some(bottom) = clear_of(app) {
		app.ui.style(toast).set(P::Bottom, bottom);
	}
	Some(toast)
}

/// How far from the window's foot a toast clears what sits there: a
/// terminal's key row or a chat's composer; `None` with neither (CSS keeps it
/// over the home indicator).
fn clear_of(app: &mut Tern) -> Option<f32> {
	let vh = app.ui.viewport.h;
	let mut top: Option<f32> = None;
	for selector in [
		"#tn-ph-keys:not([hidden])",
		".sf-chat-reader .sf-col[data-composer-part=composer]",
		".ps-sheet .ps-foot:not([hidden])",
	] {
		for node in app.ui.query_all(selector).unwrap_or_default() {
			let r = app.ui.rect(node).raw();
			if r.w > 0.0 && r.h > 0.0 && r.y < vh {
				top = Some(top.map_or(r.y, |t| t.min(r.y)));
			}
		}
	}
	top.map(|y| vh - y + TOAST_GAP)
}

#[cfg(test)]
mod tests {
	use super::{Detent, Geom};

	/// An iPhone's window: 390 × 844 px, the sheet 778 px at Large, its page
	/// filling it.
	fn phone() -> Geom {
		Geom::of(390.0, 844.0, 778.0, 778.0, true)
	}

	#[test]
	fn medium_sits_a_little_over_half_the_window() {
		let g = phone();
		let medium = g.medium.expect("room for Medium");
		assert!((g.h - medium - 844.0 * 0.55).abs() < 0.5, "Medium shows 55% of the window");
		assert_eq!(g.offset(Detent::Large), 0.0);
	}

	#[test]
	fn a_short_window_keeps_large_only() {
		// The keyboard up: no room for a Medium of its own.
		let g = Geom::of(390.0, 420.0, 340.0, 340.0, true);
		assert_eq!(g.medium, None);
		assert_eq!(g.land(30.0, 0.0), Some(Detent::Large));
		assert_eq!(g.land(140.0, 0.0), None, "past 30% of it below Large closes");
	}

	#[test]
	fn a_page_shorter_than_medium_floats_at_its_height() {
		let g = Geom::of(390.0, 844.0, 778.0, 260.0, true);
		assert!(g.fit);
		assert_eq!(g.shown(), 260.0);
		let at = g.offset(Detent::Medium);
		assert_eq!(g.offset(Detent::Large), at, "Large lands where it fits");
		assert_eq!(g.detents().collect::<Vec<_>>(), [at]);
		assert!(g.floats(Detent::Large), "inset at either detent");
		assert_eq!(g.rise(at - 30.0), 0.0, "pulled up, it stays a floating sheet");
		assert_eq!(g.land(at - 40.0, -1600.0), Some(Detent::Medium), "a throw up comes back");
		assert_eq!(g.land(at + 30.0, 0.0), Some(Detent::Medium));
		assert_eq!(g.land(at + 260.0 * 0.35, 0.0), None, "far below it closes");
		// Without Medium on offer it stays a Large sheet.
		assert!(!Geom::of(390.0, 844.0, 778.0, 260.0, false).fit);
	}

	#[test]
	fn a_page_taller_than_medium_keeps_both_detents() {
		let g = Geom::of(390.0, 844.0, 778.0, 600.0, true);
		assert!(!g.fit);
		assert!((g.shown() - 844.0 * 0.55).abs() < 0.5);
		assert_eq!(g.offset(Detent::Large), 0.0);
		assert!(!g.floats(Detent::Large) && g.floats(Detent::Medium));
	}

	#[test]
	fn a_slow_release_lands_on_the_nearest_detent() {
		let g = phone();
		let medium = g.medium.expect("room for Medium");
		assert_eq!(g.land(medium * 0.4, 0.0), Some(Detent::Large));
		assert_eq!(g.land(medium * 0.6, 0.0), Some(Detent::Medium));
		assert_eq!(g.land(medium + 20.0, 0.0), Some(Detent::Medium), "a little past Medium stays");
	}

	#[test]
	fn a_throw_goes_where_it_would_coast() {
		let g = phone();
		// A flick down from Large reaches Medium, not out.
		assert_eq!(g.land(10.0, 1600.0), Some(Detent::Medium));
		// A flick up from Medium reaches Large.
		let medium = g.medium.expect("room for Medium");
		assert_eq!(g.land(medium - 10.0, -1600.0), Some(Detent::Large));
	}

	#[test]
	fn far_or_flicked_down_past_the_lowest_detent_closes() {
		let g = phone();
		let medium = g.medium.expect("room for Medium");
		let shown = g.h - medium;
		assert_eq!(g.land(medium + shown * 0.35, 0.0), None);
		assert_eq!(g.land(medium + 12.0, 1400.0), None);
	}

	#[test]
	fn the_scrim_fades_only_below_the_lowest_detent() {
		let g = phone();
		let medium = g.medium.expect("room for Medium");
		assert_eq!(g.shade(0.0), 1.0);
		assert_eq!(g.shade(medium), 1.0);
		assert_eq!(g.shade(g.out()), 0.0);
		// The foot stays at the window's foot down to Medium, then leaves.
		assert_eq!(g.foot(medium * 0.5), -medium * 0.5);
		assert_eq!(g.foot(g.out()), -medium);
	}
}
