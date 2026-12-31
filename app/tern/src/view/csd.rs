//! Tern's window controls: `stencil_kit::chrome`'s drawn
//! [`WindowControls`] on Tern's settings.
//!
//! Where the window shows no system controls, Tern draws its own. On macOS
//! (Preferences › Appearance › System traffic lights off) they are traffic
//! lights where the system's sit, at the top bar's leading end
//! (`html.csd-tl`): gray while the window is in the background, the close
//! light dotted while it has unsaved changes ([`sync`]); the green one
//! enters full screen, ⌥-clicked it zooms. On Linux, whose compositor Tern
//! asks for client-side decorations (GNOME and Weston have no others; sway
//! keeps its tiled windows' own), and on Windows, whose caption the host
//! removes, minimize, maximize and close sit at the trailing end
//! (`html.csd`); Preferences › Appearance › System title bar asks for the
//! system's instead ([`request`]). The top bar already moves the window
//! (`app-region: drag`: drag, double-click maximizes, right-click opens the
//! window menu on Linux), and the host resizes from the window's edges.
//!
//! macOS's own traffic lights sit in the top bar too, unless the window is
//! in full screen (`html.tl-sys`, [`apply`]): with either the bar's strip is
//! the controls', and float's terminal never takes it back from under them
//! (`layouts.css`).
//!
//! On Linux nothing but a shadow (Wayland) or nothing at all (X11) bounds a
//! window that decorates itself, so it draws its own edge (`html.win-edge`,
//! `style.css`) while it floats ([`edge`]).
//!
//! The host says which decorations the window got ([`apply`]); headless
//! shots have no window, so the `decorations system|lights|buttons` world
//! command forces them ([`force`]).

use stencil_kit::chrome::controls::{Controls, HasWindowControls, WindowControls};
use stencil_ui::{NodeId, css::Length};

use super::{
	Tern,
	reactive::{self, Change, Input, Phase, Reaction},
};

impl HasWindowControls for Tern {
	fn window_controls(&mut self) -> &mut WindowControls {
		&mut self.csd
	}
}

/// The installer the shell calls once, after the mounts and before the
/// first frame: the window's own controls.
pub(in crate::view) fn install(app: &mut Tern) {
	let owner = app.ui.root();
	reactive::install::<WindowChrome>(&mut app.ui, owner, ());
}

/// The window root's render-phase view ([`sync`]): the controls are the
/// window's, so they hang off the window root.
struct WindowChrome;

impl Reaction for WindowChrome {
	type Props = ();

	const INPUTS: &'static [Input] = &[Input::Session, Input::Local];
	const PHASE: Phase = Phase::Details;

	fn react(app: &mut Tern, _owner: NodeId, _props: &(), _change: Change) {
		sync(app);
	}
}

/// Gives the mounted controls their styles, once: they are
/// `stencil_kit::chrome`'s, so the tab bar's sheet holds them and is attached
/// to each control root ([`super::tabbar::TABS`]).
///
/// The controls mount with the root class their CSS hangs on (`show`), so
/// until that class sits on the window there is nothing to style and no
/// query runs.
fn style_controls(app: &mut Tern) {
	struct Styled;
	let html = app.ui.root();
	if app.ui.state::<Styled>(html).is_some() {
		return;
	}
	if !app.ui.has_class(html, "csd") && !app.ui.has_class(html, "csd-tl") {
		return;
	}
	let Ok(roots) = app.ui.query_all(".csd-ctl") else {
		return;
	};
	if roots.is_empty() {
		return;
	}
	for root in roots {
		app.ui
			.attach_component_sheets(root, "tn-csd", &[super::tabbar::TABS]);
	}
	app.ui.set_state(html, Styled);
}

/// `decorations system|lights|buttons`: shows these controls regardless
/// of the host, the buttons in a square floating window's edge.
pub fn force(app: &mut Tern, controls: Controls) {
	sync(app);
	app.csd.force(&mut app.ui, controls);
	edge(app, (controls == Controls::Buttons).then_some(0.0));
	style_controls(app);
}

/// Updates the Windows title-bar targets without enabling the phone shell.
pub(super) fn set_tablet_posture(app: &mut Tern, on: bool) {
	app.ui.toggle_class(app.ui.root(), "win-tablet", on);
}

/// Draws the window's edge with corners of `radius` points, or none.
fn edge(app: &mut Tern, radius: Option<f64>) {
	let html = app.ui.root();
	app.ui.toggle_class(html, "win-edge", radius.is_some());
	if let Some(radius) = radius {
		app.ui.style(html).var("--win-edge-r", Length::from(radius));
	}
}

/// Keeps the traffic lights in step with the window: gray while it is in
/// the background, the close light dotted while it has unsaved changes.
pub fn sync(app: &mut Tern) {
	let focused = app.session.window_focused;
	let edited = app.system.edited();
	app.csd.sync(&mut app.ui, focused, edited);
}

/// Whether the settings pick the system's controls: Preferences ›
/// Appearance › System traffic lights on macOS, System title bar elsewhere.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const fn system(app: &Tern) -> bool {
	let s = &app.session.settings;
	if cfg!(target_os = "macos") {
		s.system_traffic_lights
	} else {
		s.system_title_bar
	}
}

/// Asks `host` for the decorations the settings pick; the host ignores a
/// repeated request. The window asks as it attaches too, so it opens with
/// them.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn request(app: &Tern, host: &mut stencil_platform::Host) {
	WindowControls::request(host, system(app));
}

/// Applies the window decorations; returns whether their Close was clicked.
///
/// Asks for the decorations the settings pick ([`request`]), shows the
/// controls for the ones `host` reports, marks the root `tl-sys` while
/// macOS's own traffic lights sit in the top bar (the host reports their
/// inset) and `win-square` on Windows 10, which leaves the window's corners
/// square (`style.css`), draws the window's [`edge`] where Linux leaves it to
/// the app, and carries out a clicked control ([`WindowControls::apply`]);
/// the window handles the Close request.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn apply(app: &mut Tern, host: &mut stencil_platform::Host) -> bool {
	sync(app);
	let html = app.ui.root();
	app.ui
		.toggle_class(html, "tl-sys", host.traffic_lights_inset() > 0.0);
	#[cfg(windows)]
	app.ui
		.toggle_class(html, "win-square", !host.rounds_corners());
	#[cfg(target_os = "linux")]
	edge(app, host.edge_radius());
	let system = system(app);
	let close = app.csd.apply(&mut app.ui, host, system);
	// The controls may have just mounted their stylesheet's host.
	style_controls(app);
	close
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::{
		session::Session,
		settings::{Layout, Settings},
	};

	#[test]
	fn tablet_posture_resizes_only_the_title_bar_targets() {
		for (width, ui_font) in [(1440.0, 13), (1280.0, 10), (390.0, 13)] {
			for layout in Layout::ALL {
				let settings = Settings { layout, ui_font_size: Some(ui_font), ..Settings::default() };
				let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
				app.ui.set_viewport(width, 844.0, 1.0);
				app.render();
				force(&mut app, Controls::Buttons);
				app.ui.update(1000.0);

				let selectors = [".csd-min", ".csd-max", ".csd-close", "#tabbar .tb-add"];
				let nodes = selectors.map(|sel| app.ui.query_all(sel).unwrap()[0]);
				let rects = |app: &mut Tern| nodes.map(|node| app.ui.rect(node).raw());
				let laptop = rects(&mut app);

				set_tablet_posture(&mut app, true);
				app.ui.update(2000.0);
				let folded = rects(&mut app);
				for ((selector, node), rect) in selectors.into_iter().zip(nodes).zip(folded) {
					if node == nodes[3] && matches!(layout, Layout::Rail | Layout::Dock) {
						assert_eq!(rect.h, laptop[3].h, "{layout:?}: unchanged non-title-bar tool");
						continue;
					}
					assert!(
						rect.w >= 43.9 && rect.h >= 43.9,
						"{layout:?} at {width}px and {ui_font}pt: {selector} {rect:?}"
					);
					let hit = app
						.ui
						.hit_test(rect.x + rect.w / 2.0, rect.y + rect.h - 4.0);
					assert_eq!(
						hit.and_then(|hit| app.ui.closest(hit, selector)),
						Some(node),
						"{layout:?} at {width}px and {ui_font}pt: {selector} must be hittable"
					);
				}

				if width == 390.0 && layout == Layout::Studio {
					let label = app.ui.query_all("#tabbar .tt.on .nm").unwrap()[0];
					let r = app.ui.rect(label).raw();
					let hit = app.ui.hit_test(r.x + 8.0, r.y + r.h / 2.0);
					assert!(
						hit.and_then(|hit| app.ui.closest(hit, "#tabbar .tt.on"))
							.is_some(),
						"the active tab stays visible beside the expanded tools"
					);
				}

				set_tablet_posture(&mut app, false);
				app.ui.update(3000.0);
				assert_eq!(rects(&mut app), laptop, "{layout:?}: unfolding restores the targets");
			}
		}
	}
}
