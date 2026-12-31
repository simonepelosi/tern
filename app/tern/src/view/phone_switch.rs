//! The phone's switcher.
//!
//! A press on the top bar's title raises it. One pane
//! fills the screen at a time, so the switcher lists this tab's panes
//! (desktop splits; Add pane opens New with In tab chosen), the session's
//! other tabs, and Parked for later, where each saved pane opens as a tab
//! of its own or in this tab. The drawer's Parked row opens Parked for
//! later alone ([`open_parked`]); a session head's `⋯` opens its actions
//! ([`session_actions`]).

use stencil_i18n::tr;
use stencil_ui::{Document, EventKind, NodeId, Tag, ui};
use tern_icons::Icon;

use super::{
	Tern,
	commands::Command,
	deck::{self, Card, Deck},
	phone_sheet::{self, Row, Spec},
	tabbar,
	touch::{self, Haptic},
};

/// Actions the switcher's buttons emit to `page`.
#[derive(Clone, Copy)]
enum SwitchAction {
	/// Show the pane this row stands for in this tab.
	Focus(u64),
	/// Show the session's tab at this index.
	Select(usize),
	/// Open New with In tab chosen.
	AddPane,
	/// Bring parked pane `pane` back (`own`: into a tab of its own).
	Unpark { pane: u64, own: bool },
}

/// Opens the switcher.
pub fn open(app: &mut Tern) {
	let Some(tab) = app.session.tab() else {
		return;
	};
	let leaves = tab.root.leaves();
	let n = leaves.len();
	let title = if n > 1 {
		tr!("phone.switch.panes_in_tab_count", count = n)
	} else {
		tr!("phone.switch.switch_tab").into_owned()
	};
	let spec = Spec::new(title)
		.class("pw-switch")
		.at(phone_sheet::Detent::Medium);
	phone_sheet::open(app, spec, |app, parts| {
		fill(app, parts.page);
	});
}

/// Opens Parked for later alone (the drawer's Parked row).
pub fn open_parked(app: &mut Tern) {
	phone_sheet::open(
		app,
		Spec::new(tr!("phone.switch.parked_for_later"))
			.class("pw-switch")
			.at(phone_sheet::Detent::Medium),
		|app, parts| {
			wire(&mut app.ui, parts.page);
			parked(app, parts.page, false);
		},
	);
}

/// Receives the switcher's [`SwitchAction`]s on `page`.
fn wire(ui: &mut Document, page: NodeId) {
	ui.on_action::<SwitchAction>(page, |doc, action| {
		let action = *action;
		crate::view::defer(doc, move |app| handle(app, action));
		true
	});
}

/// Runs one switch action.
fn handle(app: &mut Tern, action: SwitchAction) {
	match action {
		SwitchAction::Focus(id) => {
			phone_sheet::close(app);
			if app.session.focus_id() != Some(id) {
				touch::haptic(app, Haptic::Selection);
				app.session.focus(id);
			}
			app.render();
		},
		SwitchAction::Select(index) => {
			phone_sheet::close(app);
			touch::haptic(app, Haptic::Selection);
			app.session.select_tab(index);
			app.render();
		},
		SwitchAction::AddPane => {
			phone_sheet::close(app);
			super::phone_new::open_in_tab(app);
		},
		SwitchAction::Unpark { pane, own } => unpark(app, pane, own),
	}
}

/// Fills the switcher's page: this tab's panes, the session's other tabs,
/// then Parked for later.
fn fill(app: &mut Tern, page: NodeId) {
	let s = &app.session;
	let Some(tab) = s.tab() else {
		return;
	};
	let tab_id = tab.id;
	let leaves = tab.root.leaves();
	let n = leaves.len();
	let panes: Vec<(u64, Card, String, String, bool, bool)> = leaves
		.iter()
		.enumerate()
		.filter_map(|(i, &id)| {
			let p = s.pane(id)?;
			let sub = if let Some(run) = p.commands.running.as_ref().filter(|_| p.busy()) {
				tr!("phone.switch.pane_position", position = i + 1, count = n, detail = &run.line,)
			} else {
				tr!(
					"phone.switch.pane_position",
					position = i + 1,
					count = n,
					detail = s.place(p).label
				)
			};
			Some((id, Card::of(s, p), p.label(), sub, id == tab.focus, p.busy()))
		})
		.collect();
	let space = s.current_space().name.clone();
	let others: Vec<_> = tabbar::tab_rows(app, app.session.space)
		.into_iter()
		.filter(|row| row.id != tab_id)
		.collect();
	wire(&mut app.ui, page);
	let ui = &mut app.ui;
	ui!(retain ui, page =>
		<div class="pw-head">
			<h3 class="ps-section">{if n > 1 { tr!("phone.switch.panes_in_this_tab") } else { tr!("phone.switch.this_tab") }}</h3>
			<button class="pw-add tp-press tp-btn" type="button" data-key="add-pane"
				on:click={SwitchAction::AddPane}><i:plus/>{tr!("phone.switch.add_pane")}</button>
		</div>
	);
	super::phone_peek::switch_row(app, page);
	let ui = &mut app.ui;
	let group = phone_sheet::group(ui, page, &tr!("phone.switch.panes_in_this_tab"));
	for (id, card, label, sub, on, busy) in panes {
		let deck = Deck { cards: vec![card], ..Deck::default() };
		let row = item(ui, group, &deck, &label, &sub, on, busy);
		ui.on_event(row, EventKind::Click, move |doc, _| {
			doc.emit(row, SwitchAction::Focus(id));
		});
	}
	if !others.is_empty() {
		phone_sheet::section(ui, page, &tr!("phone.switch.other_tabs_in", space = &space));
		let group = phone_sheet::group(ui, page, &tr!("phone.switch.other_tabs"));
		for row in others {
			let index = row.index;
			let sub = if row.sub == row.title {
				String::new()
			} else {
				row.sub.clone()
			};
			let node = item(ui, group, &row.deck, &row.title, &sub, false, false);
			ui.on_event(node, EventKind::Click, move |doc, _| {
				doc.emit(node, SwitchAction::Select(index));
			});
		}
	}
	parked(app, page, true);
}

/// Lists the session's parked panes into `page`, each with Open tab and In
/// tab (under a heading when `headed`; an empty list says so unless
/// `headed`, where it shows nothing).
fn parked(app: &mut Tern, page: NodeId, headed: bool) {
	let s = &app.session;
	let cards: Vec<(u64, Card, String, String)> = s
		.park()
		.cards()
		.filter_map(|id| {
			let p = s.pane(id)?;
			let sub = s.place(p).label;
			Some((id, Card::of(s, p), p.label(), sub))
		})
		.collect();
	let ui = &mut app.ui;
	if cards.is_empty() {
		if !headed {
			ui!(retain ui, page =>
				<p class="pw-none">{tr!("phone.switch.nothing_is_parked_park_a_pane_from_or")}</p>
			);
		}
		return;
	}
	if headed {
		phone_sheet::section(ui, page, &tr!("phone.switch.parked_count", count = cards.len()));
	}
	let group = phone_sheet::group(ui, page, &tr!("phone.switch.parked_for_later"));
	for (id, card, label, sub) in cards {
		let r = ui.create(Tag::Div);
		ui.append(group, r);
		ui!(patch ui, r =>
			<div class="ps-row lg pw-row pw-parked" role="group" aria-label={label.clone()}>
				<span class="pw-dk" aria-hidden="true">
					{deck::IconStack(&Deck { cards: vec![card], ..Deck::default() })}
				</span>
				<span class="pw-tx"><span class="pw-tt">{label.clone()}</span><span class="pw-sub">{sub}</span></span>
				<button class="pw-deal tp-press tp-btn" type="button"
					aria-label={tr!("phone.switch.open_as_tab", label = &label)}
					on:click={SwitchAction::Unpark { pane: id, own: true }}>{tr!("phone.switch.open_tab")}</button>
				<button class="pw-deal pw-in tp-press tp-btn" type="button"
					aria-label={tr!("phone.switch.open_in_tab", label = &label)}
					on:click={SwitchAction::Unpark { pane: id, own: false }}>{tr!("phone.switch.in_tab")}</button>
			</div>
		);
	}
}

/// Brings parked pane `pane` back: into a tab of its own, or this tab.
fn unpark(app: &mut Tern, pane: u64, own_tab: bool) {
	phone_sheet::close(app);
	touch::haptic(app, Haptic::Light);
	super::park::deal(app, pane);
	if own_tab && app.session.tab().is_some_and(|t| t.root.leaves().len() > 1) {
		app.session.move_pane_to_new_tab(pane);
		app.render();
	}
}

/// A switcher row (`.ps-row.lg.pw-row`): icon, title, line, a check while
/// it shows (`on`) and a live dot while it runs (`busy`). The chats shared
/// pictures can go to are listed in them too ([`super::received`]).
pub(super) fn item(
	ui: &mut Document,
	group: NodeId,
	deck: &Deck,
	title: &str,
	sub: &str,
	on: bool,
	busy: bool,
) -> NodeId {
	let root = ui.create(Tag::Button);
	ui.append(group, root);
	patch_item(ui, root, deck, title, sub, on, busy);
	root
}

/// Patches the row [`item`] made (or one reused across renders) from the
/// same inputs. Its deck retains the tiles for panes that stay.
pub(super) fn patch_item(
	ui: &mut Document,
	root: NodeId,
	deck: &Deck,
	title: &str,
	sub: &str,
	on: bool,
	busy: bool,
) {
	ui!(patch ui, root =>
		<button class="ps-row lg pw-row tp-press" class:on={on} type="button"
			aria-current={if on { "true" } else { "false" }}
			aria-label={if sub.is_empty() { title.to_owned() } else { tr!(
				"phone.switch.tab_description",
				title = title,
				sub = sub,
			) }}>
			<span class="pw-dk" aria-hidden="true">{deck::IconStack(deck)}</span>
			<span class="pw-tx"><span class="pw-tt">{title}</span><span class="pw-sub" hidden={sub.is_empty()}>{sub}</span></span>
			<span class="pw-live" aria-hidden="true" hidden={!busy || on}/>
			<span class="pw-check" aria-hidden="true" hidden={!on}><i:check/></span>
		</button>
	);
}

/// Session `id`'s actions (its drawer head's `⋯`): rename, color,
/// start folder, note, lock, move, close.
pub fn session_actions(app: &mut Tern, id: u64) {
	let Some(space) = app.session.space_of(id) else {
		return;
	};
	let (name, color, locked) = (space.name.clone(), space.color, space.locked);
	let ids: Vec<u64> = app
		.session
		.host_spaces(crate::session::hosts::host_of(id))
		.iter()
		.map(|s| s.id)
		.collect();
	let at = ids.iter().position(|&s| s == id).unwrap_or(0);
	let (first, last) = (at == 0, at + 1 == ids.len());
	phone_sheet::open(
		app,
		Spec::new(name)
			.sub(tr!("phone.switch.session"))
			.at(phone_sheet::Detent::Medium)
			.class("pw-space"),
		move |app, parts| {
			let ui = &mut app.ui;
			let group = phone_sheet::group(ui, parts.page, &tr!("phone.switch.session"));
			Row::new(tr!("phone.switch.rename"))
				.icon(Icon::Pen)
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						let anchor = super::phone::top_bar(app);
						super::menus::rename_session(app, id, anchor);
					});
				})
				.mount(ui, group);
			super::phone_actions::color_dots(
				ui,
				group,
				&tr!("phone.actions.color"),
				color,
				move |app, pick| app.session.color_space(id, pick),
			);
			let folder = Row::new(tr!("core.commands.set_session_start_folder"))
				.icon(Icon::FolderOpen)
				.chevron()
				.key("set-session-start-folder")
				.mount(ui, group);
			ui.on_event(folder, EventKind::Click, move |doc, _| {
				crate::view::defer(doc, move |app| {
					super::phone_start_folder::push(app, id, parts, folder);
				});
			});
			Row::new(tr!("phone.switch.session_note"))
				.icon(Icon::Note)
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::phone::close(app);
						app.session.switch_space(id);
						Command::SessionNote.run(app);
					});
				})
				.mount(ui, group);
			Row::new(tr!("phone.switch.locked"))
				.icon(Icon::Lock)
				.switch(locked, move |doc, on| {
					crate::view::defer(doc, move |app| {
						app.session.set_locked(id, on);
						app.render();
					});
				})
				.mount(ui, group);
			let group = phone_sheet::group(ui, parts.page, &tr!("phone.switch.order"));
			Row::new(tr!("phone.switch.move_up"))
				.icon(Icon::ArrowUp)
				.disabled(first)
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						app.session.move_space(id, -1);
						phone_sheet::close(app);
						app.render();
					});
				})
				.mount(ui, group);
			Row::new(tr!("phone.switch.move_down"))
				.icon(Icon::ArrowDown)
				.disabled(last)
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						app.session.move_space(id, 1);
						phone_sheet::close(app);
						app.render();
					});
				})
				.mount(ui, group);
			let group = phone_sheet::group(ui, parts.page, &tr!("phone.switch.close"));
			Row::new(tr!("phone.switch.close_session"))
				.icon(Icon::X)
				.destructive()
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						super::guard::close(app, super::guard::Target::Space(id));
						app.render();
					});
				})
				.mount(ui, group);
		},
	);
}
