//! The pane & tab sheet on the phone: ⋯ in the top bar opens it over the
//! focused pane and its tab ([`phone_sheet`], at Large).
//!
//! Headed by the pane (its icon, then what it is called over its tab, when
//! that is named otherwise, and its directory, left-aligned out to Done),
//! it starts with a search field (the palette, for when you know the name but
//! not the place) and four quick tiles: Files and Git at the pane's folder,
//! Find, and the pane's Note. Then **This pane**: Watch in corner (picture in
//! picture), Park pane (with an Undo toast), Move to… (a page: another tab or
//! another session), Restart shell (red, asking first while a program runs), a
//! Text size stepper, and Close pane in a split tab. Then **This tab**:
//! Rename…, its color as a line of dots, Alerts (a switch: off mutes the tab),
//! Send to cloud (or Bring back), Limits (a page of vCPU and RAM steppers that
//! applies as you leave it) and Close tab, last and red. Each row runs the
//! command that does it from the palette and the desktop's menus; a row that
//! opens more UI closes the sheet first.

use std::{
	cell::Cell,
	num::{NonZeroU16, NonZeroU32},
	rc::Rc,
};

use stencil_i18n::tr;
use stencil_ui::{Document, EventKind, NodeId, Tag, ui};
use tern_icons::Icon;

use super::{
	Tern,
	commands::Command,
	deck::{self, Deck},
	guard, menus, palette, park,
	phone_sheet::{self, Detent, Parts, Row, Spec, Tile},
	tabbar, term_actions,
	touch::{self, Haptic},
};
use crate::{limits::Limits, session::TabColor};

/// Opens the sheet over the focused pane and its tab; with no tab, one
/// offering a new one.
pub fn open(app: &mut Tern) {
	if !super::phone::on(app) {
		return;
	}
	let s = &app.session;
	let Some(tab) = s.tab() else {
		let name = s.current_space().name.clone();
		phone_sheet::open(app, Spec::new(name).at(Detent::Medium), |app, parts| {
			let group =
				phone_sheet::group(&mut app.ui, parts.page, &tr!("phone.actions.this_session"));
			command_row(Command::NewTab).mount(&mut app.ui, group);
		});
		return;
	};
	let tab_title = s.tab_title(tab);
	let status = super::widgets::status(s);
	let pane = s.focused();
	let title = pane.map_or_else(|| tab_title.clone(), |p| p.label());
	// the line under the title adds what it doesn't say: the tab, unless it is
	// named like the pane, and the directory
	let tab_part = (tab_title != title).then_some(tab_title);
	let sub = match (tab_part, status.place.path.is_empty()) {
		(Some(tab), false) => format!("{tab} · {}", status.place.path),
		(Some(tab), true) => tab,
		(None, _) => status.place.path.clone(),
	};
	let deck = pane.map(|p| Deck::pane(s, p));
	// a file page heads the sheet with the file instead, leaving the tab unnamed
	let file = pane.and_then(|p| super::file::sheets::phone_more_title(app, p.id));
	let tab_named = file.is_none();
	let (title, sub) = file.unwrap_or((title, sub));
	let mut spec = Spec::new(title).class("ps-actions").at(Detent::Medium);
	if !sub.is_empty() {
		spec = spec.sub(sub);
	}
	phone_sheet::open(app, spec, move |app, parts| {
		build(app, parts, deck.as_ref(), tab_named);
	});
}

/// Fills the sheet; `tab_named` when its header already names the tab.
fn build(app: &mut Tern, parts: Parts, deck: Option<&Deck>, tab_named: bool) {
	if let Some(deck) = deck {
		deck::mount(&mut app.ui, parts.lead, deck, None);
	}
	super::phone_agent::actions(app, parts.page);
	search(&mut app.ui, parts.page);
	quick_tiles(app, parts.page);
	if let Some(pane) = app.session.focus_id() {
		super::file::sheets::phone_more(app, pane, parts.page);
	}
	this_pane(app, parts.page);
	this_tab(app, parts.page, tab_named);
}

/// The search field: the palette, scoped to everything (its pill on Home is
/// the shell's).
fn search(ui: &mut Document, page: NodeId) {
	ui!(retain ui, page =>
		<button class="ps-search" type="button" on:click={|doc, _| crate::view::defer(doc, |app| {
			phone_sheet::close(app);
			palette::open(app);
		})}>
			<i:search/><span class="ps-search-t">{tr!("phone.actions.search_actions_files_branches")}</span>
		</button>
	);
}

/// Files, Git, Find and Note.
fn quick_tiles(app: &mut Tern, page: NodeId) {
	let s = &app.session;
	let status = super::widgets::status(s);
	let folder = status
		.place
		.label
		.rsplit(['/', '\\'])
		.next()
		.filter(|leaf| !leaf.is_empty())
		.map_or_else(|| tr!("phone.actions.this_folder").into_owned(), |leaf| format!("{leaf}/"));
	let git = status.git.as_ref().map_or_else(
		|| tr!("phone.actions.this_checkout").into_owned(),
		|g| {
			let counts: Vec<String> = [("●", g.modified), ("+", g.staged), ("?", g.untracked)]
				.into_iter()
				.filter(|&(_, n)| n > 0)
				.map(|(mark, n)| format!("{mark}{n}"))
				.collect();
			if counts.is_empty() {
				g.branch
					.clone()
					.unwrap_or_else(|| tr!("phone.actions.clean").into_owned())
			} else {
				counts.join(" ")
			}
		},
	);
	let has_pane = s.focus_id().is_some();
	let git_ok = Command::NewGitBlock.available(app);
	let ui = &mut app.ui;
	let tiles = phone_sheet::tiles(ui, page);
	Tile::new(tr!("phone.actions.files"), Icon::Files)
		.meta(folder)
		.key("files")
		.on_click(|doc| crate::view::defer(doc, |app| run(app, Command::Files)))
		.mount(ui, tiles);
	Tile::new(tr!("phone.actions.git"), Icon::Branch)
		.meta(git)
		.key("git")
		.disabled(!git_ok)
		.on_click(|doc| crate::view::defer(doc, |app| run(app, Command::NewGitBlock)))
		.mount(ui, tiles);
	Tile::new(tr!("phone.actions.find"), Icon::Search)
		.meta(tr!("phone.actions.in_output"))
		.key("find")
		.disabled(!has_pane)
		.on_click(|doc| crate::view::defer(doc, |app| run(app, Command::Find)))
		.mount(ui, tiles);
	Tile::new(tr!("phone.actions.note"), Icon::Note)
		.meta(tr!("phone.actions.this_pane"))
		.key("note")
		.disabled(!has_pane)
		.on_click(|doc| crate::view::defer(doc, |app| run(app, Command::PaneNote)))
		.mount(ui, tiles);
}

/// This pane: Watch, Park, Move to…, Restart shell, Text size, Close pane.
fn this_pane(app: &mut Tern, page: NodeId) {
	let s = &app.session;
	let Some(pane) = s.focus_id() else {
		return;
	};
	let split = s.tab().is_some_and(|t| t.root.leaves().len() > 1);
	let parks = Command::ParkPane.available(app);
	let restartable = s.restartable(pane);
	let ui = &mut app.ui;
	phone_sheet::section(ui, page, &tr!("phone.actions.this_pane_2"));
	let group = phone_sheet::group(ui, page, &tr!("phone.actions.this_pane_2"));
	Row::new(tr!("phone.actions.watch_in_corner"))
		.icon(Command::Pip.icon())
		.value(tr!("phone.actions.stays_live"))
		.key("watch")
		.on_click(move |doc| {
			crate::view::defer(doc, move |app| {
				phone_sheet::close(app);
				super::phone_watch::watch(app, pane);
			})
		})
		.mount(ui, group);
	Row::new(tr!("phone.actions.park_pane"))
		.icon(Command::ParkPane.icon())
		.key("park")
		.disabled(!parks)
		.on_click(move |doc| crate::view::defer(doc, move |app| park_pane(app, pane)))
		.mount(ui, group);
	Row::new(tr!("phone.actions.move_to"))
		.icon(Command::MovePaneToTab.icon())
		.value(tr!("phone.actions.tab_session"))
		.chevron()
		.key("move")
		.on_click(|doc| crate::view::defer(doc, move_page))
		.mount(ui, group);
	Row::new(Command::Restart.label())
		.icon(Icon::Refresh)
		.destructive()
		.key("restart")
		.disabled(!restartable)
		.on_click(move |doc| crate::view::defer(doc, move |app| term_actions::restart(app, pane)))
		.mount(ui, group);
	text_size(app, group);
	if split {
		command_row(Command::ClosePane)
			.destructive()
			.key("close-pane")
			.mount(&mut app.ui, group);
	}
}

/// This tab: Rename…, Color, Alerts, Send to cloud, Limits, Close tab. Its
/// heading names the tab only when the header (`tab_named`) doesn't already.
fn this_tab(app: &mut Tern, page: NodeId, tab_named: bool) {
	let s = &app.session;
	let Some((id, color, limits)) = s.tab().map(|t| (t.id, t.color, t.limits)) else {
		return;
	};
	let heading = if tab_named {
		tr!("phone.actions.this_tab").into_owned()
	} else {
		let title = s.tab().map_or_default(|t| s.tab_title(t));
		tr!("phone.actions.this_tab_title", title = &title)
	};
	let alerts = !s.inbox.muted(id);
	// Bring back stands in for Send where the tab is in the cloud.
	let cloud = [Command::BringBackFromCloud, Command::SendToCloud]
		.into_iter()
		.find(|c| c.available(app));
	let ui = &mut app.ui;
	phone_sheet::section(ui, page, &heading);
	let group = phone_sheet::group(ui, page, &tr!("phone.actions.this_tab"));
	Row::new(tr!("phone.actions.rename"))
		.icon(Command::Rename.icon())
		.key("rename")
		.on_click(|doc| crate::view::defer(doc, |app| run(app, Command::Rename)))
		.mount(ui, group);
	colors(ui, group, id, color);
	Row::new(tr!("core.menus.alerts"))
		.icon(Icon::Bell)
		.key("alerts")
		.switch(alerts, move |doc, on| {
			crate::view::defer(doc, move |app| super::attention::set_alerts(app, id, on));
		})
		.mount(ui, group);
	if let Some(command) = cloud {
		command_row(command).key("cloud").mount(ui, group);
	}
	Row::new(tr!("phone.actions.limits"))
		.icon(Icon::Cpu)
		.value(limits_text(limits))
		.chevron()
		.key("limits")
		.on_click(move |doc| crate::view::defer(doc, move |app| limits_page(app, id)))
		.mount(ui, group);
	// Close tab closes the tabs picked together, as the tab menu's does.
	let close = match tabbar::picked(app).len() {
		0 => command_row(Command::CloseTab),
		picked => Row::new(tr!("phone.actions.close_tabs", count = picked))
			.icon(Command::CloseTab.icon())
			.on_click(|doc| crate::view::defer(doc, |app| run(app, Command::CloseTab))),
	};
	close
		.destructive()
		.key("close-tab")
		.mount(&mut app.ui, group);
}

/// Sets the open sheet's Alerts switch to how its tab stands (Undo turned
/// its alerts back on).
pub(super) fn sync_alerts(app: &mut Tern) {
	let Some(on) = app.session.tab().map(|t| !app.session.inbox.muted(t.id)) else {
		return;
	};
	for row in app
		.ui
		.query_all(".ps-row[data-key=alerts]")
		.unwrap_or_default()
	{
		app.ui
			.set_attr(row, "aria-checked", if on { "true" } else { "false" });
	}
}

/// A row running `command`, labeled and iconed as the palette shows it.
fn command_row(command: Command) -> Row {
	Row::new(command.label())
		.icon(command.icon())
		.on_click(move |doc| crate::view::defer(doc, move |app| run(app, command)))
}

/// Closes the sheet and runs `command`.
fn run(app: &mut Tern, command: Command) {
	phone_sheet::close(app);
	command.run(app);
}

/// Parks pane `pane`; an Undo toast offers it back.
fn park_pane(app: &mut Tern, pane: u64) {
	let s = &app.session;
	let name = s.pane(pane).map_or_default(|p| p.label());
	let Some((tab, lone)) = s.tab().map(|t| (t.id, t.root.leaves().len() == 1)) else {
		return;
	};
	phone_sheet::close(app);
	park::park(app, pane);
	if !app.session.parked(pane) {
		return;
	}
	phone_sheet::undo_toast(app, &tr!("phone.actions.parked_item", name = &name), move |app| {
		unpark(app, pane, tab, lone);
	});
}

/// Undoes parking pane `pane` from tab `tab`: back into that tab beside its
/// focused pane, or (`lone`: it was the tab's only pane, which went with
/// it) into a tab of its own, shown.
fn unpark(app: &mut Tern, pane: u64, tab: u64, lone: bool) {
	if !app.session.parked(pane) {
		return;
	}
	if lone && app.session.move_pane_to_new_tab(pane) {
		if let Some(at) = app.session.tab_of(pane) {
			app.session.select_tab(at);
		}
		app.render();
		return;
	}
	if let Some(at) = app.session.tab_index(tab) {
		app.session.select_tab(at);
	}
	park::deal(app, pane);
}

/// Move to…: a page of where the pane can go.
fn move_page(app: &mut Tern) {
	phone_sheet::push(app, tr!("phone.actions.move_to_2"), |app, page| {
		let other_tab = Command::MovePaneToTab.available(app);
		let other_session = Command::MovePaneToSession.available(app);
		let ui = &mut app.ui;
		let group = phone_sheet::group(ui, page, &tr!("phone.actions.move_the_pane"));
		Row::new(tr!("phone.actions.another_tab"))
			.icon(Command::MovePaneToTab.icon())
			.value(tr!("phone.actions.or_a_new_one"))
			.key("move-tab")
			.disabled(!other_tab)
			.on_click(|doc| super::defer(doc, |app| run(app, Command::MovePaneToTab)))
			.mount(ui, group);
		Row::new(tr!("phone.actions.another_session"))
			.icon(Command::MovePaneToSession.icon())
			.key("move-session")
			.disabled(!other_session)
			.title(if other_session {
				tr!("phone.actions.move_the_pane_to_a_new_tab_in")
			} else {
				tr!("phone.actions.no_other_session_on_this_host")
			})
			.on_click(|doc| super::defer(doc, |app| run(app, Command::MovePaneToSession)))
			.mount(ui, group);
	});
}

/// Text size: a stepper over the font size, a selection tick per step and
/// a rigid tap at the ends.
fn text_size(app: &mut Tern, group: NodeId) {
	let font = super::zoom::font_size(app);
	let ui = &mut app.ui;
	let row = phone_sheet::control_row(ui, group, &tr!("phone.actions.text_size"), Some(Icon::Type));
	let parts = Rc::new(Cell::new(None));
	let (minus, plus) = (parts.clone(), parts.clone());
	let step = phone_sheet::stepper(
		ui,
		row,
		&tr!("phone.actions.text_size_2"),
		&font.to_string(),
		move |doc| {
			let step = minus.get();
			super::defer(doc, move |app| step_font(app, Command::FontDown, step));
		},
		move |doc| {
			let step = plus.get();
			super::defer(doc, move |app| step_font(app, Command::FontUp, step));
		},
	);
	parts.set(Some(step));
	show_font(ui, step, font);
}

/// Runs `command` (Increase or Decrease font size) from stepper `step`,
/// showing the new size.
fn step_font(app: &mut Tern, command: Command, step: Option<phone_sheet::Stepper>) {
	command.run(app);
	let now = super::zoom::font_size(app);
	let (min, max) = stencil_termview::FONT_RANGE;
	touch::haptic(
		app,
		if now == min || now == max {
			Haptic::Rigid
		} else {
			Haptic::Selection
		},
	);
	if let Some(step) = step.filter(|s| app.ui.contains(s.value)) {
		show_font(&mut app.ui, step, now);
	}
}

/// Shows font size `font` in stepper `step`, its − and + off at the ends.
fn show_font(ui: &mut Document, step: phone_sheet::Stepper, font: u16) {
	let (min, max) = stencil_termview::FONT_RANGE;
	ui.set_text(step.value, &font.to_string());
	ui.set_attr(step.minus, "disabled", font <= min);
	ui.set_attr(step.plus, "disabled", font >= max);
}

/// Color: a line of dots (none, then each color); a tap applies `apply` and
/// draws the ring round its dot.
pub(super) fn color_dots(
	ui: &mut Document,
	group: NodeId,
	aria_label: &str,
	current: Option<TabColor>,
	apply: impl Fn(&mut Tern, Option<TabColor>) + Copy + 'static,
) {
	let row = phone_sheet::control_row(ui, group, &tr!("phone.actions.color"), Some(Icon::Palette));
	ui.add_class(row, "ps-colors");
	let dots = ui.create(Tag::Span);
	ui.append(row, dots);
	ui!(patch ui, dots =>
		<span class="ps-dots" role="radiogroup" aria-label={aria_label}/>
	);
	for color in std::iter::once(None).chain(TabColor::ALL.map(Some)) {
		let (key, label) = color
			.map_or_else(|| ("none", tr!("phone.actions.no_color")), |c| (c.key(), c.label().into()));
		let on = color == current;
		let dot = ui.create(Tag::Button);
		ui.append(dots, dot);
		ui!(patch ui, dot =>
			<button class="ps-dot" class:on={on} type="button" data-tc={key} role="radio"
				aria-checked={on.to_string()} aria-label={label.clone()} title={label}/>
		);
		ui.on(dot, EventKind::Click, move |doc, _| {
			crate::view::defer(doc, move |app| {
				apply(app, color);
				let ui = &mut app.ui;
				for &other in &ui.children(dots).to_vec() {
					let on = other == dot;
					ui.toggle_class(other, "on", on);
					ui.set_attr(other, "aria-checked", on.to_string());
				}
				touch::haptic(app, Haptic::Selection);
				app.render();
			})
		});
	}
}

/// Color: the tab's color as a line of dots (none, then each color).
fn colors(ui: &mut Document, group: NodeId, tab: u64, current: Option<TabColor>) {
	color_dots(ui, group, &tr!("phone.actions.tab_color"), current, move |app, color| {
		app.session.color_tab(tab, color);
	});
}

/// What a tab's limits read as in its row: `2 vCPU · 8 GB`, or Off.
fn limits_text(limits: Limits) -> String {
	let parts: Vec<String> = [
		limits
			.cpus
			.map(|c| tr!("phone.actions.vcpu_count", count = c.get())),
		limits.memory_mib.map(|m| tabbar::memory_text(m.get())),
	]
	.into_iter()
	.flatten()
	.collect();
	if parts.is_empty() {
		tr!("phone.actions.limits_off").into_owned()
	} else {
		parts.join(" · ")
	}
}

/// Limits: a page of vCPU and RAM steppers for tab `tab` (Off, then each
/// step the host has room for); what they say applies as the page is left
/// ([`guard::limit`], which asks before ending busy programs).
fn limits_page(app: &mut Tern, tab: u64) {
	let Some(was) = app.session.tab_by_id(tab).map(|t| t.limits) else {
		return;
	};
	let room = app.session.limits_room(tab);
	phone_sheet::push(app, tr!("phone.actions.limits"), move |app, page| {
		let ui = &mut app.ui;
		let group = phone_sheet::group(ui, page, &tr!("phone.actions.limits"));
		let draft = Rc::new(Cell::new(was));
		match room {
			Ok(room) => {
				limit_stepper(
					ui,
					group,
					&tr!("phone.actions.vcpu"),
					Icon::Cpu,
					menus::cpu_steps(room),
					was.cpus,
					cpu_text,
					{
						let draft = draft.clone();
						move |v| {
							let mut l = draft.get();
							l.cpus = v;
							draft.set(l);
						}
					},
				);
				limit_stepper(
					ui,
					group,
					&tr!("phone.actions.ram"),
					Icon::Ram,
					menus::ram_steps(room),
					was.memory_mib,
					ram_text,
					{
						let draft = draft.clone();
						move |v| {
							let mut l = draft.get();
							l.memory_mib = v;
							draft.set(l);
						}
					},
				);
				ui!(retain ui, page =>
					<p class="ps-note">{tr!("phone.actions.a_limited_tab_s_programs_restart_held_to")}</p>
				);
			},
			Err(why) => {
				Row::new(tr!("phone.actions.limits"))
					.icon(Icon::Cpu)
					.value(limits_text(was))
					.disabled(true)
					.mount(ui, group);
				ui!(retain ui, page => <p class="ps-note">{why}</p>);
			},
		}
		phone_sheet::on_leave(app, move |app| {
			let now = draft.get();
			if now != was {
				guard::limit(app, tab, now);
			}
		});
	});
}

/// A vCPU step's text: the count, or Off.
fn cpu_text(cpus: Option<NonZeroU16>) -> String {
	cpus.map_or_else(|| tr!("phone.actions.off").into_owned(), |c| c.to_string())
}

/// A RAM step's text: `8 GB`, or Off.
fn ram_text(mib: Option<NonZeroU32>) -> String {
	mib.map_or_else(|| tr!("phone.actions.off").into_owned(), |m| tabbar::memory_text(m.get()))
}

/// A stepper row for one limit over `steps`, starting on the last not over
/// `now`; each step runs `set` with its value.
fn limit_stepper<T: Copy + Ord + 'static>(
	ui: &mut Document,
	group: NodeId,
	label: &str,
	icon: Icon,
	steps: Vec<Option<T>>,
	now: Option<T>,
	text: fn(Option<T>) -> String,
	set: impl Fn(Option<T>) + 'static,
) {
	let at = steps.iter().rposition(|&s| s <= now).unwrap_or(0);
	let last = steps.len().saturating_sub(1);
	let row = phone_sheet::control_row(ui, group, label, Some(icon));
	let state = Rc::new(LimitStep { at: Cell::new(at), parts: Cell::new(None), steps, text, set });
	let (down, up) = (state.clone(), state.clone());
	let step = phone_sheet::stepper(
		ui,
		row,
		label,
		&text(state.steps[at]),
		move |doc| {
			let down = Rc::clone(&down);
			crate::view::defer(doc, move |app| down.go(app, -1));
		},
		move |doc| {
			let up = Rc::clone(&up);
			crate::view::defer(doc, move |app| up.go(app, 1));
		},
	);
	state.parts.set(Some(step));
	ui.set_attr(step.minus, "disabled", at == 0);
	ui.set_attr(step.plus, "disabled", at >= last);
}

/// One limit stepper's state.
struct LimitStep<T, F> {
	/// The step it shows.
	at:    Cell<usize>,
	/// Its stepper.
	parts: Cell<Option<phone_sheet::Stepper>>,
	/// Off, then each value.
	steps: Vec<Option<T>>,
	/// A step's text.
	text:  fn(Option<T>) -> String,
	/// Writes a step into the draft.
	set:   F,
}

impl<T: Copy, F: Fn(Option<T>)> LimitStep<T, F> {
	/// Moves `by` steps: a selection tick, a rigid tap at the ends.
	fn go(&self, app: &mut Tern, by: isize) {
		let last = self.steps.len().saturating_sub(1);
		let at = self.at.get().saturating_add_signed(by).min(last);
		self.at.set(at);
		(self.set)(self.steps[at]);
		touch::haptic(
			app,
			if at == 0 || at == last {
				Haptic::Rigid
			} else {
				Haptic::Selection
			},
		);
		let Some(step) = self.parts.get() else {
			return;
		};
		let ui = &mut app.ui;
		ui.set_text(step.value, &(self.text)(self.steps[at]));
		ui.set_attr(step.minus, "disabled", at == 0);
		ui.set_attr(step.plus, "disabled", at >= last);
	}
}
