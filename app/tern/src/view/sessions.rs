//! The session button: the current session's name first in the tab bar.
//! The only session's leaves a strip of tabs to the tabs; a vertical
//! column keeps it as its head's title.
//!
//! A press opens the palette's Sessions scope, the session switcher (⌃⌘K); a
//! pane dropped on it breaks out into a new tab of the session.

use std::convert::Infallible;

use stencil_ui::{Document, EventKind, NodeId, PointerButton, RetainedComponent, Sheet, sheet, ui};
use tern_icons::Icon;

use super::{Tern, commands::Command, menus, palette, panedrag, tabbar};
use crate::session::TabColor;

pub(in crate::view) const SESSIONS: Sheet = sheet!("../../styles/sessions.css");

/// Session button inputs provided on the document root for [`Sessions`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SessionChip {
	pub name:   String,
	pub color:  Option<TabColor>,
	pub hidden: bool,
}

/// Snapshot of the session button's inputs.
pub(super) fn chip(app: &Tern) -> SessionChip {
	let space = app.session.current_space();
	SessionChip { name: space.name.clone(), color: space.color, hidden: hidden(app) }
}

/// The mounted session button.
#[derive(Clone, Debug, Default)]
pub struct Sessions;

#[derive(Clone, Copy)]
struct SwitchSession;

/// Mounts the button (after the tab bar).
pub fn mount(app: &mut Tern) {
	let lead = tabbar::lead(app);
	let ui = &mut app.ui;
	let bar = ui!(retain ui, lead =>
		<button id="tn-session-tab" class="tn-session-tab" on:click={SwitchSession}/>
	);
	ui.on_action::<SwitchSession>(bar, |doc, _| {
		super::defer(doc, |app| palette::open_scope(app, palette::Scope::Sessions));
		true
	});
	ui.on_event(bar, EventKind::PointerDown, move |doc, ev| {
		if ev.button == PointerButton::Secondary {
			ev.prevent();
			ev.stop();
			let (x, y) = (ev.x, ev.y);
			super::defer(doc, move |app| {
				let space = app.session.space;
				menus::session_menu(app, space, bar, x, y);
			});
		}
	});
	panedrag::attach_space(ui, bar, None);
	app.sessions = Sessions;
}

pub(in crate::view) fn install(app: &mut Tern) {
	let bar = bar(app);
	app.ui.mount_component::<Sessions>(bar, ());
	app.ui.add_component_sheet("tn-session", &tabbar::TABS);
}

impl RetainedComponent for Sessions {
	type Action = Infallible;
	type Props<'a> = ();
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("tn-session", &SESSIONS));

	fn mount(_doc: &mut Document, bar: NodeId, (): ()) -> (NodeId, ()) {
		(bar, ())
	}

	fn patch(_doc: &mut Document, _bar: NodeId, _state: &mut (), (): ()) {}

	fn render(doc: &mut Document, bar: NodeId, _state: &mut ()) {
		let Some(chip) = doc.use_context::<SessionChip>(bar).cloned() else {
			return;
		};
		ui!(patch doc, bar =>
			<button hidden={chip.hidden} data-tc={chip.color.map(TabColor::key)}
				title={format!("{} · {}", chip.name, Command::SwitchSession.title())}
				aria-label={chip.name.as_str()}
				aria-description={stencil_i18n::tr!("core.sessions.switch_session")} aria-haspopup="dialog">
				<i:stack/>
				<span class="tn-tc" aria-hidden="true"/>
				<span class="nmw"><span class="nm">{chip.name.as_str()}</span></span>
			</button>
		);
	}
}

/// The tab bar session button (the host button mounts before it).
pub(super) fn bar(app: &Tern) -> NodeId {
	app.ui
		.get_element_by_id("tn-session-tab")
		.expect("session button mounted")
}

/// Where the session switcher's popovers open: the button, else (while
/// [`hidden`]) the active tab.
pub fn anchor(app: &Tern) -> NodeId {
	if hidden(app) {
		tabbar::anchor(app)
	} else {
		bar(app)
	}
}

/// Whether the button stays out of a strip of tabs: the window holds one
/// session, whose button would only stand where a press means a tab.
/// Switching and creating sessions stay on ⌃⌘K and the palette.
fn hidden(app: &Tern) -> bool {
	app.session.spaces.len() == 1 && !super::vtabs::vertical(app)
}
