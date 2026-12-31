//! The static skeleton and the layout, pane-header and touch-client classes
//! the session drives.
//!
//! The skeleton is the ambient glow, the vertical tab column's `#sidebar`, the
//! panel, the drag band an auto-hidden column leaves in rail and studio, the
//! tab bar and the widget bar, and the phone shell's top bar and drawer; the
//! tab column, the tab strip and the widget bar each paint into a retained
//! fragment, nested in the window's own (`<body>`).

use stencil_ui::{NodeId, Retention, sheet, ui};

use super::{
	Regions, ShellMode, Tern,
	reactive::{self, Change, Phase, Reaction},
};
use crate::settings::{Layout, PaneHeaders};

/// Mounts the skeleton into `<body>` in page order, then every view, after
/// the keymap, whose keys they show.
pub fn mount(app: &mut Tern) {
	let ui = &mut app.ui;
	// These policies span the window, from the layout classes on <html> to
	// independently mounted panes, chrome and top layers. Load before their
	// skins.
	stencil_kit::add_sheets(ui, &[
		sheet!("../../styles/overlays.css"),
		sheet!("../../styles/layouts.css"),
		super::tabbar::LAYOUT,
		sheet!("../../styles/style.css"),
		sheet!("../../styles/studio.css"),
		sheet!("../../styles/dock.css", effects),
	]);
	let body = ui.body();
	// The window paints into a retained fragment, as a browser's root layer
	// does: the panes, the tab strip and the tab column are fragments drawn in
	// it at a plain translation, which record alone when something in them
	// changes while the window's recording is kept, so a frame no longer
	// paints the whole window again.
	ui.set_retention(body, Retention::FRAGMENT);
	ui!(retain ui, body => <div id="ambient"/>);
	let sidebar = ui!(retain ui, body => <aside id="sidebar" aria-label={stencil_i18n::tr!("core.shell.tabs")}/>);
	// The tab column paints into a retained fragment (see `tabbar::mount`).
	ui.set_retention(sidebar, Retention::FRAGMENT);
	let panel = ui!(retain ui, body => <main id="panel"/>);
	// Rail's and studio's top bar is the tab column's head: while an
	// auto-hidden column is in, this keeps the traffic lights' place and a
	// window drag region (`tabs.css`).
	ui!(retain ui, body => <div id="tn-band" aria-hidden="true"/>);
	use tern_plugins::replica::slots::{Slot, register};
	for (slot, node) in [
		(Slot::Sidebar, sidebar),
		(Slot::Popover, body),
		(Slot::Modal, body),
		(Slot::Panel, body),
		(Slot::Menu, body),
	] {
		register(ui, body, slot, node);
	}
	app.regions = Regions { sidebar, panel };
	super::keys::install(app);
	super::sidebar::mount(app);
	super::stage::mount(app);
	super::tabbar::mount(app);
	super::widgets::mount(app);
	super::phone::mount(app);
	super::find::mount(app);
	super::palette::mount(app);
	super::search::mount(app);
}

/// The layout framing the terminals ([`chrome`]), none while the phone
/// shell stands in for it ([`super::phone`]).
pub fn layout(app: &Tern) -> Option<Layout> {
	(!app.is_embed() && !super::phone::on(app)).then_some(chrome(app))
}

/// The layout window `app`'s chrome follows: the setting's, but the quick
/// terminal's is always float, its tabs in a pill ([`super::quick`]).
pub const fn chrome(app: &Tern) -> Layout {
	if app.is_quick() {
		Layout::Float
	} else {
		app.session.settings.layout
	}
}

pub(in crate::view) fn install(app: &mut Tern) {
	let html = app.ui.root();
	reactive::install::<Regions>(&mut app.ui, html, ());
}

impl Reaction for Regions {
	type Props = ();

	const PHASE: Phase = Phase::Layout;

	fn react(app: &mut Tern, html: NodeId, (): &(), _: Change) {
		let mode = *app
			.ui
			.context::<ShellMode>(html)
			.expect("window shell mode");
		let layout = (!mode.embed && !mode.phone).then_some(chrome(app));
		if app.ui.has_class(html, "lay-rail") != (layout == Some(Layout::Rail))
			&& !super::vtabs::vertical(app)
		{
			super::keys::refresh_editor_keys(app);
		}
		let touch = super::phone::client(app);
		let heads = app.session.settings.pane_headers;
		let context = app.session.settings.context_bar;
		let space_color = app
			.session
			.current_space()
			.color
			.map(crate::session::TabColor::key);
		ui!(patch &mut app.ui, html =>
			<html class:tn-touch={touch} class:tn-embed={mode.embed} class:tn-no-context={!context}
				class:lay-rail={layout == Some(Layout::Rail)}
				class:lay-float={layout == Some(Layout::Float)}
				class:lay-tiles={layout == Some(Layout::Tiles)}
				class:lay-studio={layout == Some(Layout::Studio)}
				class:lay-dock={layout == Some(Layout::Dock)}
				data-sc={space_color}/>
		);
		super::tabbar::retain(app, layout);
		super::dock::sync_queries(app);
		for each in PaneHeaders::ALL {
			app.ui.toggle_class(html, each.class(), each == heads);
		}
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		super::quick::sync_classes(app);
	}
}
