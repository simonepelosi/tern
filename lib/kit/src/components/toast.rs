//! One transient notice per window. App commands and hosted surfaces share
//! the same priority, lifetime, sheet avoidance and dismissal policy.

use stencil_ui::{Document, EventKind, NodeId, RetainedComponent, Sheet, Tag, css::Length, sheet};

use super::popover::show_overlay;

/// The `data-component` identity of a toast (`.toast`): its message and
/// detail lines carry `::part()` hooks (`text`/`detail`).
pub const TOAST_HOST: &str = "kit-toast";

/// The [`ToastNote`] component sheet (`:host`/`::part`).
pub const TOAST_SHEET: Sheet = sheet!("../../styles/toast.css");

/// A toast's retained host: [`TOAST_SHEET`] styles it through
/// its `data-component` identity, and its message and detail lines are
/// `::part()` hooks. Mounted by [`ToastSpec::mount`].
struct ToastNote;

impl RetainedComponent for ToastNote {
	type Action = std::convert::Infallible;
	type Props<'a> = ();
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some((TOAST_HOST, &TOAST_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, (): ()) -> (NodeId, ()) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		(root, ())
	}

	fn patch(_: &mut Document, _: NodeId, _: &mut (), (): ()) {}
}

/// How long a success toast stays before fading, in ms.
const TOAST_MS: f64 = 2200.0;
/// How long an informational, warning or error toast stays, in ms.
const LONG_TOAST_MS: f64 = 5200.0;
/// How long a toast with an action button stays, in ms.
const ACTION_TOAST_MS: f64 = 6000.0;
/// Gap between a toast and a modal sheet it clears, CSS px.
const SHEET_GAP: f32 = 12.0;
/// Closest a toast raised over a sheet comes to the window's top, CSS px:
/// clear of a block's header; with less room it stays at the bottom.
const TOP_EDGE: f32 = 80.0;
/// How often a toast still up checks for a modal sheet opening or leaving
/// under it, ms.
const SHEET_CHECK_MS: f64 = 150.0;
/// Longest sub-line kept (chars); the first line of a multi-line detail.
const SUB_MAX: usize = 120;

/// What a toast reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToastLevel {
	/// Something happened as asked (check icon, 2.2 s).
	#[default]
	Success,
	/// Worth knowing (`.toast.info`, info icon, 5.2 s).
	Info,
	/// Something needs attention (amber warning icon).
	Warning,
	/// Something failed (red warning icon, assertive announcement).
	Error,
}

impl ToastLevel {
	/// Resolve the tone names used by surface programs and plugins.
	#[must_use]
	pub fn named(name: &str) -> Option<Self> {
		match name {
			"success" => Some(Self::Success),
			"info" | "accent" | "neutral" | "pending" | "muted" => Some(Self::Info),
			"warn" | "warning" => Some(Self::Warning),
			"error" => Some(Self::Error),
			_ => None,
		}
	}

	/// How long a toast of this level stays before fading, in ms: 6 s with
	/// an action button ([`toast_action`]).
	#[must_use]
	pub const fn stay(self, action: bool) -> f64 {
		match (self, action) {
			(_, true) => ACTION_TOAST_MS,
			(Self::Success, false) => TOAST_MS,
			(Self::Info | Self::Warning | Self::Error, false) => LONG_TOAST_MS,
		}
	}
}

/// A toast ready to present. A host replaying a live notice can supply its age,
/// a shorter lifetime, and the previous element of that same notice.
#[derive(Default)]
pub struct ToastSpec<'a> {
	/// The notice's importance and visual treatment.
	pub level:    ToastLevel,
	/// Main message.
	pub text:     &'a str,
	/// Optional detail; only its first line is shown.
	pub sub:      &'a str,
	/// Maximum lifetime from arrival, in milliseconds.
	pub ttl_ms:   Option<f64>,
	/// Milliseconds since the notice arrived in this window.
	pub age_ms:   f64,
	/// An update may replace its own previous action with an ordinary result.
	pub previous: Option<NodeId>,
}

/// Shows a success toast: [`toast_level`] with [`ToastLevel::Success`].
pub fn toast(doc: &mut Document, text: &str, sub: &str) {
	toast_level(doc, ToastLevel::Success, text, sub);
}

/// Shows a toast under `<body>`. Passive updates never displace a live
/// action, warning or error. There is no backlog of stale confirmations.
///
/// DOM: `<div class="toast [info|warn|err] [swap]" role="status|alert"
/// aria-live= "polite|assertive"><svg class="ico"
/// aria-hidden="true"/><span>text</span> <span class="toast-sub">sub</span></
/// div>`; `sub` keeps its first line (at most 120 characters, an ellipsis where
/// it is cut). In a window at most 600px wide the text stands over `sub`, both
/// wrapping, `sub` at body size. Errors are alerts, the others polite status
/// messages. It leaves after 2.2 s (successes) or 5.2 s with the exit its
/// stylesheet gives it ([`crate::motion::leave`]) and is then removed.
/// Replacing a toast still up swaps it in place (`.swap`: no second entrance),
/// so a notice updated in quick succession reads as one toast changing its
/// text. A host raises it over chrome at the window's bottom by setting
/// `--toast-bottom` on it; a sheet placing toasts at the top ignores that.
/// While a modal sheet (`[aria-modal=true]`, a kit dialog) covers where it
/// would land, it rises to sit 12px above the topmost one, never over its
/// action row (a sheet too tall for that holds it until the sheet leaves,
/// then it shows for its full time), and goes back down once the sheet leaves
/// ([`clear_sheet`], checked again while the toast is up, so a sheet opening
/// over a toast already shown lifts it too).
pub fn toast_level(doc: &mut Document, level: ToastLevel, text: &str, sub: &str) {
	let _ = ToastSpec { level, text, sub, ..ToastSpec::default() }.show(doc);
}

/// A button of a toast ([`ToastSpec::actions`]).
pub struct ToastAction<'a> {
	/// What the button says.
	pub label:    &'a str,
	/// Its shortcut after the label (`⌘Z`); none when empty.
	pub keys:     &'a str,
	/// The toast's main action (`.primary`): solid accent under white ink,
	/// where the others are tinted.
	pub primary:  bool,
	/// Runs once the click has taken the toast away.
	pub on_click: Box<dyn Fn(&mut Document)>,
}

/// Shows a toast with one action button (e.g. **Undo ⌘Z**) that stays 6 s.
///
/// It is [`toast_level`]'s toast plus `<button class="toast-act">label<kbd>keys
/// </kbd></button>` (no `kbd` when `keys` is empty). Clicking the button
/// removes the toast and runs `on_click`.
pub fn toast_action(
	doc: &mut Document,
	level: ToastLevel,
	text: &str,
	sub: &str,
	label: &str,
	keys: &str,
	on_click: impl Fn(&mut Document) + 'static,
) {
	let _ =
		ToastSpec { level, text, sub, ..ToastSpec::default() }.action(doc, label, keys, on_click);
}

impl ToastSpec<'_> {
	/// Show a passive notice, returning its element unless expired or
	/// superseded.
	pub fn show(self, doc: &mut Document) -> Option<NodeId> {
		self.mount(doc, Interaction::Passive)
	}

	/// Show a notice with a button, returning its element unless already
	/// expired.
	pub fn action(
		self,
		doc: &mut Document,
		label: &str,
		keys: &str,
		on_click: impl Fn(&mut Document) + 'static,
	) -> Option<NodeId> {
		let on_click = Box::new(on_click);
		self.actions(doc, [ToastAction { label, keys, primary: false, on_click }])
	}

	/// Show a notice with buttons in the given order (a primary one last),
	/// returning its element unless already expired. Each is a `<button
	/// class="toast-act [primary]">` as [`toast_action`]'s; a click on any
	/// removes the toast and runs its [`ToastAction::on_click`].
	pub fn actions<'a>(
		self,
		doc: &mut Document,
		actions: impl IntoIterator<Item = ToastAction<'a>>,
	) -> Option<NodeId> {
		let root = self.mount(doc, Interaction::Button)?;
		for ToastAction { label, keys, primary, on_click } in actions {
			let btn = doc.create(Tag::Button);
			doc.add_class(btn, "toast-act");
			doc.toggle_class(btn, "primary", primary);
			doc.set_attr(btn, "part", "action");
			doc.set_attr(btn, "type", "button");
			doc.append_text(btn, label);
			if !keys.is_empty() {
				let kbd = doc.create(Tag::Kbd);
				doc.append_text(kbd, keys);
				doc.append(btn, kbd);
			}
			doc.append(root, btn);
			doc.on_event(btn, EventKind::Click, move |doc, _| {
				close_toast(doc, root);
				on_click(doc);
			});
		}
		clear_sheet(doc, root);
		Some(root)
	}
}

/// Takes toast `root` away with its exit ([`crate::motion::leave`]), unless
/// it is gone or going already. One held behind a sheet (`.held`), which never
/// showed, goes at once.
pub fn close_toast(doc: &mut Document, root: NodeId) {
	if !doc.contains(root) || doc.is_exiting(root) {
		return;
	}
	if doc.has_class(root, "held") {
		doc.remove(root);
		return;
	}
	crate::motion::leave(doc, root, move |doc| {
		if doc.contains(root) {
			doc.remove(root);
		}
	});
}

/// Places toast `root`: back where its sheet puts it, then raised to sit
/// [`SHEET_GAP`] above the topmost open modal sheet (`[aria-modal=true]`
/// not leaving) when it would land on it: a toast over a sheet's action
/// row hides the buttons it reports on. Only ever raises it from there, so
/// a host's `--toast-bottom` (clearing a status bar) holds; stays at the
/// bottom when the sheet leaves no room above it ([`TOP_EDGE`]). The raise
/// uses `--toast-raised` so it never overwrites the host's dock offset.
///
/// A sheet too tall to clear (less than [`TOP_EDGE`] above it) holds the
/// toast instead (`.held`: hidden, its time not running, [`expire`]) until
/// the sheet leaves: a toast never covers a sheet's buttons.
fn clear_sheet(doc: &mut Document, root: NodeId) {
	let had_raise = doc.has_class(root, "raised");
	let had_held = doc.has_class(root, "held");
	let has_modals = !doc.aria_modals().is_empty();
	if !has_modals && !had_raise && !had_held {
		return;
	}
	if had_raise {
		doc.remove_class(root, "raised");
		doc.style(root).clear_var("--toast-raised");
	}
	if had_held {
		doc.remove_class(root, "held");
	}
	if has_modals {
		doc.after_layout(root, move |doc| {
			place_over_sheet(doc, root);
		});
	}
}

/// Anchors toast `root` over any open modal sheet using post-layout bounds.
fn place_over_sheet(doc: &mut Document, root: NodeId) {
	if !doc.contains(root) || doc.is_exiting(root) {
		return;
	}
	let modals = doc.aria_modals();
	if modals.is_empty() {
		return;
	}
	let Some(sheet) = modals
		.into_iter()
		.rev()
		.filter(|&n| doc.closest(n, ".closing").is_none())
		// A sheet kept in the DOM while closed (hidden, or hidden from
		// assistive tech) covers nothing.
		.filter(|&n| {
			doc.closest(n, "[hidden], [aria-hidden=\"true\"], [inert]")
				.is_none()
		})
		.map(|n| (n, doc.rect_now(n).raw()))
		// Kept laid out but `visibility: hidden`, it covers nothing either.
		.find(|&(n, r)| r.w > 0.0 && r.h > 0.0 && doc.visible(n))
		.map(|(_, r)| r)
	else {
		return;
	};
	let toast = doc.rect_now(root).raw();
	if !toast.intersects(&sheet) {
		return;
	}
	if sheet.y - SHEET_GAP - toast.h < TOP_EDGE {
		doc.add_class(root, "held");
		return;
	}
	let vh = doc.viewport.h;
	let bottom = vh - (sheet.y - SHEET_GAP);
	let zoom = doc.current_zoom(root);
	doc.style(root)
		.var("--toast-raised", Length::Px(bottom / zoom));
	doc.add_class(root, "raised");
}

/// Takes toast `root` away `stay` ms from now; held then ([`clear_sheet`]),
/// it waits for its sheet to leave and then stays its full `stay` shown.
fn expire(doc: &mut Document, root: NodeId, stay: f64) {
	doc.after_for(root, stay, move |doc| {
		if doc.contains(root) && doc.has_class(root, "held") {
			wait_shown(doc, root, stay);
		} else {
			close_toast(doc, root);
		}
	});
}

/// Checks every [`SHEET_CHECK_MS`] whether held toast `root` shows again,
/// then gives it its `stay` ([`expire`]).
fn wait_shown(doc: &mut Document, root: NodeId, stay: f64) {
	doc.after_for(root, SHEET_CHECK_MS, move |doc| {
		if !doc.contains(root) || doc.is_exiting(root) {
			return;
		}
		if doc.has_class(root, "held") {
			wait_shown(doc, root, stay);
		} else {
			expire(doc, root, stay);
		}
	});
}

/// While toast `root` is up, places it again every [`SHEET_CHECK_MS`]
/// ([`clear_sheet`]): it follows a sheet opening over it or leaving.
fn watch_sheets(doc: &mut Document, root: NodeId) {
	doc.after_for(root, SHEET_CHECK_MS, move |doc| {
		if !doc.contains(root) || doc.is_exiting(root) {
			return;
		}
		clear_sheet(doc, root);
		watch_sheets(doc, root);
	});
}

/// Shows a clickable toast (e.g. "the command finished" leading to its
/// pane): [`toast_level`]'s toast plus `.click`; clicking anywhere on it
/// removes it and runs `on_click`.
pub fn toast_click(
	doc: &mut Document,
	level: ToastLevel,
	text: &str,
	sub: &str,
	on_click: impl Fn(&mut Document) + 'static,
) {
	let spec = ToastSpec { level, text, sub, ..ToastSpec::default() };
	let Some(root) = spec.mount(doc, Interaction::Click) else {
		return;
	};
	doc.add_class(root, "click");
	doc.on_event(root, EventKind::Click, move |doc, _| {
		close_toast(doc, root);
		on_click(doc);
	});
}

#[derive(PartialEq, Eq)]
enum Interaction {
	Passive,
	Click,
	Button,
}

impl ToastSpec<'_> {
	fn mount(self, doc: &mut Document, interaction: Interaction) -> Option<NodeId> {
		let Self { level, text, sub, ttl_ms, age_ms, previous } = self;
		let limit = level.stay(interaction == Interaction::Button);
		let stay = ttl_ms.map_or(limit, |ttl| ttl.min(limit)) - age_ms;
		if stay <= 0.0 {
			return None;
		}
		let body = doc.body();
		let old = doc
			.children(body)
			.iter()
			.rev()
			.copied()
			.find(|&n| doc.has_class(n, "toast"));
		let swap = old.is_some_and(|n| !doc.is_exiting(n));
		let protected = interaction == Interaction::Button
			|| matches!(level, ToastLevel::Warning | ToastLevel::Error);
		if let Some(n) = old {
			if swap && !protected && Some(n) != previous && doc.has_class(n, "protected") {
				return None;
			}
			doc.remove(n);
		}
		let glyphs = crate::Glyphs::of(doc);
		let (icon, class) = match level {
			ToastLevel::Success => (glyphs.check, None),
			ToastLevel::Info => (glyphs.info, Some("info")),
			ToastLevel::Warning => (glyphs.warn, Some("warn")),
			ToastLevel::Error => (glyphs.warn, Some("err")),
		};
		let (role, live) = match level {
			ToastLevel::Success | ToastLevel::Info | ToastLevel::Warning => ("status", "polite"),
			ToastLevel::Error => ("alert", "assertive"),
		};
		let root = doc.create(Tag::Div);
		doc.add_class(root, "toast");
		doc.attach_component::<ToastNote>(root, ());
		doc.toggle_class(root, "protected", protected);
		doc.toggle_class(
			root,
			"receipt",
			!protected && interaction == Interaction::Passive && sub.is_empty(),
		);
		doc.toggle_class(root, "swap", swap);
		if let Some(class) = class {
			doc.add_class(root, class);
		}
		doc.set_attr(root, "role", role);
		doc.set_attr(root, "aria-live", live);
		doc.set_attr(root, "aria-atomic", "true");
		super::decorative_icon(doc, icon, root);
		let main = doc.create(Tag::Span);
		doc.set_attr(main, "part", "text");
		doc.append_text(main, text);
		doc.append(root, main);
		if let Some(line) = sub.lines().next().filter(|line| !line.is_empty()) {
			let detail = doc.create(Tag::Span);
			doc.add_class(detail, "toast-sub");
			doc.set_attr(detail, "part", "detail");
			if let Some((cut, _)) = line.char_indices().nth(SUB_MAX) {
				doc.append_text(detail, line[..cut].trim_end());
				doc.append_text(detail, "…");
			} else {
				doc.append_text(detail, line);
			}
			doc.append(root, detail);
		}
		doc.append(body, root);
		show_overlay(
			doc,
			root,
			None,
			stencil_ui::top_layer::LayerTier::Tooltip,
			stencil_ui::top_layer::InputTrap::None,
		);
		clear_sheet(doc, root);
		watch_sheets(doc, root);
		expire(doc, root, stay);
		Some(root)
	}
}
