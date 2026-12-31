//! The Files pane's segmented view switcher.
//!
//! Tiles with horizontal tabs keep the band of the tab bar over the Files
//! pane free (the lead's `--ft-free`, files-layout.css). While the pane
//! shows a git checkout, its views sit there as a small segmented control
//! (`.tb-fv`, files.css), right aligned a gap before where the pane's edge
//! lands, fading in there as the pane slides in: Files, Changes and
//! Branches & tags (unless `file_tree.view_tabs` is off). A click on
//! another view shows it; on the one shown, it hides the pane, and the
//! control fades out where it stands: the pane tools' Files toggle opens it
//! again.
//!
//! Where the band has no room for it beside the session button's name, the
//! name folds away and the button keeps its glyph (its name still its
//! tooltip and accessible name). Where it has no room even so (a narrow
//! pane, a large avatar: [`fit`] measures each frame), it leaves the band,
//! the name comes back and the header's title drops the views down instead
//! ([`super::switch`]). With Side tabs, or the pane on the right, where the
//! title bar over it holds the pane tools and the window's buttons, the same
//! control sits in the Files pane's header beside Hide (`.ft-fv`), where that
//! leaves the folder name [`HEAD_NAME`] with every header tool shown. With
//! either placement, the Changes sheet omits its duplicate ±.

use stencil_ui::{Document, NodeId, RetainedComponent, Tag, css::Length, ui};
use tern_icons::Icon;

use super::{FilesTab, Tern};
use crate::{
	settings::FilesSide,
	view::{tabbar, vtabs, zoom},
};

/// Room (CSS px, the tab bar's zoom) kept between the lead's last button
/// and the control.
const TO: f32 = 4.0;

/// The session name's room (CSS px) beyond the name: 6 before it, 2 after
/// (files-layout.css, `.tn-session-tab .nm`).
const NAME_ROOM: f32 = 8.0;

/// The least room (CSS px) the header's control leaves the folder name in
/// the pane's header while the tools show: what the narrowest pane leaves
/// it without the control. At rest the name has the tools' room as well.
const HEAD_NAME: f32 = 56.0;

/// A header tool and the gap after it (CSS px; files.css, `--ft-hs`).
const HEAD_TOOL: f32 = 33.0;

/// Between the folder name's room and the control (CSS px): the title's end
/// padding and the gap before the tools (files.css, `.ft-title`, `--ft-hg`).
const HEAD_GAP: f32 = 10.0;

/// The host chip at its narrowest and the gap before it (CSS px; files.css,
/// `.ft-host`, `--ft-gap`).
const HEAD_HOST: f32 = 51.0;

/// The control in the band ([`mount`], [`fit`]).
#[derive(Debug, Default)]
pub struct Band {
	/// `div.tb-fv`.
	root:   NodeId,
	/// `span.tb-fv-at`.
	at:     NodeId,
	/// The layout has the band: the control shows (as measured).
	here:   bool,
	/// How the control stands beside the shown pane.
	fit:    Fit,
	/// The pane's header has room for the control.
	header: bool,
	/// The session name's frame width last given (`--st-nm`, CSS px).
	name:   f32,
	/// The lead's width without that frame last given (`--tb-lead-bare`,
	/// viewport px).
	bare:   f32,
}

/// Whether the band beside the shown pane has room for the control.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Fit {
	/// Beside the session button whole.
	#[default]
	Full,
	/// Only with the session button's name folded away.
	Icon,
	/// Not at all: the header's title drops the views down.
	Out,
}

/// Where the segmented control is mounted.
#[derive(Clone, Copy)]
pub(super) enum Placement {
	Band,
	Header,
}

/// The three Files views as accessible toggle buttons in either placement.
pub(super) struct Segments;

impl RetainedComponent for Segments {
	type Action = std::convert::Infallible;
	type Props<'a> = (Placement, Option<FilesTab>);
	type State = ();

	fn mount(doc: &mut Document, parent: NodeId, props: Self::Props<'_>) -> (NodeId, ()) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		Self::patch(doc, root, &mut (), props);
		doc.on_action::<Pick>(root, |doc, pick| {
			let tab = pick.0;
			crate::view::defer(doc, move |app| self::pick(app, tab));
			true
		});
		(root, ())
	}

	fn patch(doc: &mut Document, root: NodeId, (): &mut (), (placement, shown): Self::Props<'_>) {
		doc.memo::<Self, _>(root, (shown, stencil_i18n::revision()), |doc, root| {
			let class = match placement {
				Placement::Band => "fv-switch tb-fv",
				Placement::Header => "fv-switch ft-fv",
			};
			let hide = shown.map_or_default(|_| super::toggle_title(true));
			let views = VIEWS
				.into_iter()
				.map(|(tab, icon)| (tab, icon, view_name(tab), shown == Some(tab)));
			ui!(patch doc, root =>
				<div class={class} class:out={shown.is_none()} inert={shown.is_none()} role="group"
					aria-label={stencil_i18n::tr!("files_carly.files_mod.files_pane")}>
					for (i, (tab, icon, name, on)) in views.enumerate(), key = i {
						<button class="fv-b" class:on={on} type="button" aria-label={name.as_ref()}
							aria-pressed={if on { "true" } else { "false" }}
							title={if on { hide.as_str() } else { name.as_ref() }}
							on:click={Pick(tab)}><Icon props={icon}/></button>
					}
				</div>
			);
		});
	}
}

#[derive(Clone, Copy)]
struct Pick(FilesTab);

/// The views, in their segments' order.
const VIEWS: [(FilesTab, Icon); 3] = [
	(FilesTab::Files, Icon::Files),
	(FilesTab::Changes, Icon::Diff),
	(FilesTab::Refs, Icon::Branch),
];

fn view_name(tab: FilesTab) -> std::borrow::Cow<'static, str> {
	match tab {
		FilesTab::Files => stencil_i18n::tr!("files_carly.files_mod.files"),
		FilesTab::Changes => stencil_i18n::tr!("files_carly.files_mod.changes"),
		FilesTab::Refs => stencil_i18n::tr!("files_carly.files_mod.branches_and_tags"),
	}
}

/// Mounts the control at the end of the tab bar's lead (after the session
/// button, [`crate::view::sessions::mount`]).
pub fn mount(app: &mut Tern) {
	let lead = tabbar::lead(app);
	let ui = &mut app.ui;
	let root = ui.mount_component::<Segments>(lead, (Placement::Band, None));
	let at = ui!(retain ui, lead => <span class="tb-fv-at" aria-hidden="true"/>);
	app.tree.band = Band { root, at, ..Band::default() };
	sync(app);
}

/// A click on `tab`'s segment: the view shown hides the pane; another view
/// shows.
fn pick(app: &mut Tern, tab: FilesTab) {
	if tab == super::tab(app) {
		super::toggle(app);
	} else {
		super::switch::choose(app, tab);
	}
}

/// Whether the pane has views to switch: a git checkout, with View tabs on.
fn views(app: &Tern) -> bool {
	super::in_repo(app) && app.session.settings.file_tree.view_tabs
}

/// Whether the control's place is the pane's header, not the title bar: with
/// Side tabs, or the pane on the right.
fn headed(app: &Tern) -> bool {
	vtabs::vertical(app) || app.session.settings.file_tree.side == FilesSide::Right
}

/// Whether the pane's header should offer segments.
pub(super) fn in_header(app: &Tern) -> bool {
	headed(app) && views(app)
}

/// Whether one of the segmented controls replaces the title dropdown.
pub(super) fn holds(app: &Tern) -> bool {
	let band = &app.tree.band;
	if headed(app) {
		band.header && views(app)
	} else {
		band.here && band.fit != Fit::Out && super::shows(app) && views(app)
	}
}

/// Brings the control up to the pane: its views with the one shown marked
/// while it [`holds`] them, else faded out of the band.
pub fn sync(app: &mut Tern) {
	let root = app.tree.band.root;
	if root == NodeId::default() {
		return;
	}
	let shown = (!headed(app) && holds(app)).then(|| super::tab(app));
	let lead = tabbar::lead(app);
	app.ui
		.toggle_class(lead, "st-icon", shown.is_some() && app.tree.band.fit == Fit::Icon);
	app.ui
		.patch_component::<Segments>(root, (Placement::Band, shown));
}

/// Measures whether the control has room in the band beside the shown pane
/// (each frame, after layout): from the lead's last button and [`TO`] to
/// where it ends (`.tb-fv-at`, a gap before the pane's edge), counted as if
/// the session button showed its name whole, then as if it showed none
/// ([`Fit`]). The name keeps its width however much of it shows and nothing
/// else in the lead hangs on the answer, so the room measured is the same
/// whatever the answer: no answer flips the next. Also fits the header's
/// control against the pane header's room.
pub fn fit(app: &mut Tern) {
	let Band { root, at, here, fit, header, .. } = app.tree.band;
	if root == NodeId::default() {
		return;
	}
	measure_lead(app);
	let now_here = app.ui.rendered(root);
	let mut now_fit = fit;
	let zoom = zoom::factor(app);
	let name = now_here.then(|| session_name(app)).flatten();
	// The name's frame is as wide as the name and its room, so its fold
	// glides from there.
	if let Some((_, full)) = name {
		let px = full / zoom;
		if (px - app.tree.band.name).abs() > 0.01 {
			app.tree.band.name = px;
			let lead = tabbar::lead(app);
			app.ui.style(lead).var("--st-nm", Length::Px(px));
		}
	}
	// Measured once the pane's room is the stage's (`sync_width`), not in
	// a frame between the pane turning on and its sync. Read from the round's
	// committed layout (`rect_now`) so pending writes from `stage::fit` do
	// not trigger extra synchronous style+layout flushes mid-`view_fit`.
	if now_here && !headed(app) && app.tree.open && super::shows(app) && views(app) {
		let lead = tabbar::lead(app);
		let mut start = app.ui.rect_now(lead).raw().x;
		// Its buttons, not the session hairline (`::after`), which stands
		// past the room.
		for &n in app.ui.children(lead) {
			if n != root && n != at && app.ui.node(n).pseudo.is_none() && app.ui.rendered(n) {
				let r = app.ui.rect_now(n).raw();
				if r.w > 0.0 {
					start = start.max(r.x + r.w);
				}
			}
		}
		let end = app.ui.rect_now(at).raw().x;
		let need = app.ui.rect_now(root).raw().w - 0.5;
		// The name's frame shows `shown` of its `full` width now.
		let (shown, full) = name.unwrap_or_default();
		let whole = end - start - TO * zoom - (full - shown);
		now_fit = if whole >= need {
			Fit::Full
		} else if whole + full >= need {
			Fit::Icon
		} else {
			Fit::Out
		};
	}
	let header_fits = fits_header(app, zoom);
	if (now_here, now_fit, header_fits) == (here, fit, header) {
		return;
	}
	app.tree.band.here = now_here;
	app.tree.band.fit = now_fit;
	app.tree.band.header = header_fits;
	sync(app);
	app.render();
}

/// Whether the pane's header has room for the control, which stands in
/// one place shown or not: [`HEAD_NAME`] before it with every tool shown
/// (More, a pressed pin, the plugins'), and the host chip when there is one.
/// The Files tab's tools count on every tab, so switching views never moves
/// it. A pane that isn't laid out keeps the last answer, right again the
/// moment it shows.
fn fits_header(app: &mut Tern, zoom: f32) -> bool {
	let last = app.tree.band.header;
	if !headed(app) || !super::shows(app) {
		return last;
	}
	let plugins = app.plugins.files_buttons().len();
	let ui = &mut app.ui;
	let Some(head) = super::part(ui, app.tree.root, &["ft-head"]) else {
		return last;
	};
	let (Some(segments), Some(name), Some(host)) = (
		super::part(ui, head, &["ft-tools", "ft-fv"]),
		super::part(ui, head, &["ft-title", "ft-name"]),
		super::part(ui, head, &["ft-title", "ft-host"]),
	) else {
		return last;
	};
	if !ui.rendered(segments) {
		return last;
	}
	let tools = 1 + usize::from(ui.has_class(head, "pinned")) + plugins;
	let host = if ui.has_class(host, "on") {
		HEAD_HOST
	} else {
		0.0
	};
	let need = HEAD_NAME + host + HEAD_GAP + tools as f32 * HEAD_TOOL;
	ui.rect_now(segments).raw().x - ui.rect_now(name).raw().x >= need * zoom
}

/// Gives the band's room (files-layout.css) the lead's width from the last
/// layout: `--tb-lead-w` as it stands, which tiles' tabs keep clear of the
/// pane by, and `--tb-lead-bare` without the session name's frame, which a
/// glide beside the sliding pane counts at its landing width instead. The
/// name folds on its own spring meanwhile; a target measured from it each
/// frame would restart the glide every frame.
fn measure_lead(app: &mut Tern) {
	let lead = tabbar::lead(app);
	let w = app.ui.box_size(lead).w;
	let name = name_frame(app).map_or(0.0, |frame| app.ui.box_size(frame).w);
	app.ui.style(lead).var("--tb-lead-w", Length::Px(w));
	// Lead and frame both move as the name folds: their difference only
	// stands still within layout's rounding.
	let bare = w - name;
	if (bare - app.tree.band.bare).abs() > 0.25 {
		app.tree.band.bare = bare;
		app.ui.style(lead).var("--tb-lead-bare", Length::Px(bare));
	}
}

/// The session button's name frame (`.nmw`, files-layout.css); `None` while
/// the button is hidden (one session).
fn name_frame(app: &Tern) -> Option<NodeId> {
	let bar = crate::view::sessions::bar(app);
	if !app.ui.rendered(bar) {
		return None;
	}
	app.ui
		.children(bar)
		.iter()
		.copied()
		.find(|&n| app.ui.has_class(n, "nmw"))
}

/// The session button's name frame ([`name_frame`]): the width it shows now
/// and the name's own with its room, viewport px.
fn session_name(app: &Tern) -> Option<(f32, f32)> {
	let frame = name_frame(app)?;
	let name = app.ui.children(frame).first().copied()?;
	let shown = app.ui.rect_now(frame).raw().w;
	let full = app.ui.rect_now(name).raw().w + NAME_ROOM * zoom::factor(app);
	Some((shown, full))
}
