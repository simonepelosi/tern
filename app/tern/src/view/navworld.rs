//! World commands for tabs and navigation (see `world`).
//!
//! The tab orientation switches as ⇧⌘S switches it (the tabs travel). A
//! picker previews the style it is arrowed to. Go to directory and Insert
//! path open in the focused pane's directory; their query's `/`-separated
//! segments descend (as typing `/` does) and the rest filters, and they wait
//! for the background walk. `running` stands in for a shell's OSC 133;C, for
//! decks of programs a headless run cannot start. `drag-pane` counts panes of
//! the active tab in reading order from 1; the harness's `drop X Y text
//! "tern-pane:<id>" move` drops the pane it picked up.

use std::time::Instant;

use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_window::grammar::{Grammar, OnOff};

use super::{Tern, panedrag, picker, vtabs};
use crate::{
	layout::{Dir, Place},
	session::Running,
	settings::{CrossSessionClick, PaneHeaders, TabGrouping, TabOrientation, TabSorting},
};

/// Settle after a command (ms).
const SETTLED_MS: f64 = 450.0;
/// Settle after an orientation switch: the travel and its stagger (ms).
const TRAVEL_MS: f64 = 900.0;

/// A tabs and navigation world command.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Nav {
	/// Toggles the tab orientation.
	#[op("tabs")]
	#[op("tabs toggle")]
	TabsToggle,
	/// Sets the tab orientation.
	#[op("tabs {orientation}")]
	Tabs(TabOrientation),
	/// Groups the vertical tab list by session, git remote, directory or
	/// status.
	#[op("tabs group {by}")]
	TabsGroup(TabGrouping),
	/// Sorts each group of the vertical tab list: in the tabs' own order, by
	/// status or by name.
	#[op("tabs sort {by}")]
	TabsSort(TabSorting),
	/// Hides the vertical tab column at the window's edge, or shows it.
	#[op("tabs autohide {on}")]
	TabsAutohide(OnOff),
	/// Lets the side tab column be resized by dragging its edge, or locks it.
	#[op("tabs resizable {on}")]
	TabsResizable(OnOff),
	/// Resets the side tab column to its default width.
	#[op("tabs width default")]
	TabsWidthDefault,
	/// Sets the side tab column's width (px).
	#[op("tabs width {px}")]
	TabsWidth(u16),
	/// Numbers the side tabs through every session, or the current one's
	/// only.
	#[op("tabs global-numbers {on}")]
	TabsGlobalNumbers(OnOff),
	/// Shows what each tab's agent is doing under its name, or not.
	#[op("tabs activity {on}")]
	TabsActivity(OnOff),
	/// Types into the vertical tab list's filter (none: clears it).
	#[op("filter {query...}")]
	Filter(String),
	/// Sets when panes wear their headers.
	#[op("pane-headers {headers}")]
	PaneHeaders(PaneHeaders),
	/// Keeps an interface style option: a layout, material or density.
	#[op("style {option}")]
	Style(picker::StyleOption),
	/// Opens Change interface style.
	#[op("interface-style")]
	InterfaceStyle,
	/// Arrows, chooses (`split`: as ⌘↵) or cancels the open picker.
	#[op("picker {op...}")]
	Picker(PickerOp),
	/// Opens Go to directory with a path or query.
	#[op("goto {query...}")]
	Goto(String),
	/// Opens Insert path with a path or query.
	#[op("insert-path {query...}")]
	InsertPath(String),
	/// Makes the focused pane report a command line as running.
	#[op("running {line}")]
	Running(String),
	/// Picks up pane `n` of the active tab as a drag of its handle does.
	#[op("drag-pane {n}")]
	DragPane(usize),
	/// Picks up pane `n` and hovers it over pane `m`'s drop zone.
	///
	/// A corner floats the pane there.
	#[op("drag-pane {n} {m} {zone}")]
	DragPaneOver(usize, usize, Place),
	/// Picks up the glimpse by its header and hovers it over pane `m`'s
	/// drop zone.
	#[op("drag-glimpse {m} {zone}")]
	DragGlimpse(usize, Place),
	/// Moves the focused pane as ⇧⌥⌘ and an arrow do.
	#[op("move-pane {dir}")]
	MovePane(Dir),
	/// Moves the focused pane to the `n`th tab of this or the named session.
	#[op("move-pane tab {n} [{session}]")]
	MovePaneToTab(usize, Option<String>),
	/// Moves the focused pane to a new tab.
	#[op("move-pane new-tab")]
	MovePaneToNewTab,
	/// Moves the focused pane to a new tab in the named session.
	#[op("move-pane session {session}")]
	MovePaneToSession(String),
	/// Tidies the tab title.
	#[op("tidy")]
	Tidy,
	/// Shows the previous tab.
	#[op("previous-tab")]
	PreviousTab,
	/// Sets what a press on another session's tab does.
	#[op("cross-session-click {click}")]
	CrossSessionClick(CrossSessionClick),
}

/// What `picker` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum PickerOp {
	/// Arrows up that many rows (none: one).
	#[op("up [{rows}]")]
	Up(Option<u16>),
	/// Arrows down that many rows (none: one).
	#[op("down [{rows}]")]
	Down(Option<u16>),
	/// Chooses the selected row, as ↵ does.
	#[op("enter")]
	Enter,
	/// Chooses the selected row in a split, as ⌘↵ does.
	#[op("split")]
	Split,
	/// Cancels, as Esc does.
	#[op("esc")]
	Esc,
}

/// The id of the session named `name` (any case).
fn space_named(s: &crate::session::Session, name: &str) -> Result<u64, CommandError> {
	s.spaces
		.iter()
		.find(|x| x.name.eq_ignore_ascii_case(name))
		.map(|x| x.id)
		.ok_or_else(|| CommandError::Failed(format!("no session named “{name}”")))
}

/// Pane `n` of the active tab's tree (reading order, from 1).
fn leaf(app: &Tern, n: usize) -> Result<u64, CommandError> {
	app.session
		.tab()
		.and_then(|t| t.root.leaves().get(n.wrapping_sub(1)).copied())
		.ok_or_else(|| CommandError::Failed(tr!("stage.navworld.no_such_pane").into_owned()))
}

/// Picks up pane `pane` and hovers it over pane `m`'s `place` when given.
fn drag_pane(
	app: &mut Tern,
	pane: u64,
	over: Option<(usize, Place)>,
) -> Result<Settle<Tern>, CommandError> {
	let target = over
		.map(|(m, place)| leaf(app, m).map(|t| (t, place)))
		.transpose()?;
	app.render();
	panedrag::begin(app, panedrag::Dragged::Pane(pane));
	if let Some((target, place)) = target {
		panedrag::set_hover(app, Some(panedrag::Hover { pane: target, place }));
	}
	Ok(Settle::After(SETTLED_MS))
}

impl Nav {
	/// Runs the command.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let fail = |text: &str| CommandError::Failed(text.to_owned());
		match self {
			Self::TabsToggle => {
				vtabs::toggle(app);
				return Ok(Settle::After(TRAVEL_MS));
			},
			Self::Tabs(want) => {
				if app.session.settings.tabs != *want {
					vtabs::toggle(app);
				}
				return Ok(Settle::After(TRAVEL_MS));
			},
			Self::TabsGroup(by) => {
				vtabs::group_by(app, *by);
				return Ok(Settle::Until {
					done: |app| app.session.remotes_settled(),
					then: SETTLED_MS,
				});
			},
			Self::TabsSort(by) => vtabs::sort_by(app, *by),
			Self::TabsAutohide(on) => super::sidebar::set_hidden(app, on.on()),
			Self::TabsResizable(on) => {
				app.session.settings.tabs_resizable = on.on();
				app.session.save_settings();
			},
			Self::TabsWidthDefault => super::sidebar::set_width(app, None),
			Self::TabsWidth(px) => super::sidebar::set_width(app, Some(*px)),
			Self::TabsGlobalNumbers(on) => {
				app.session.settings.global_tab_numbers = on.on();
				app.session.save_settings();
			},
			Self::TabsActivity(on) => {
				app.session.settings.tab_activity = on.on();
				app.session.save_settings();
			},
			Self::Filter(query) => vtabs::set_filter(app, query),
			Self::PaneHeaders(heads) => app.session.set_pane_headers(*heads),
			Self::Style(option) => {
				let s = &mut app.session.settings;
				match *option {
					picker::StyleOption::Layout(l) => s.layout = l,
					picker::StyleOption::Material(m) => s.material = m,
					picker::StyleOption::Density(d) => s.density = d,
				}
				app.session.save_settings();
			},
			Self::InterfaceStyle => {
				app.render();
				picker::open_style(app);
			},
			Self::Picker(op) => {
				if !picker::is_open(app) {
					return Err(fail("no picker is open"));
				}
				match op {
					PickerOp::Up(rows) => picker::step(app, -(rows.unwrap_or(1) as isize)),
					PickerOp::Down(rows) => picker::step(app, rows.unwrap_or(1) as isize),
					PickerOp::Enter => picker::choose_selected(app, false),
					PickerOp::Split => picker::choose_selected(app, true),
					PickerOp::Esc => picker::cancel(app),
				}
			},
			Self::Goto(query) | Self::InsertPath(query) => {
				// Run again with the rest: the listing it waited for landed.
				let query = if let Some(rest) = app.script.typing.take() {
					rest
				} else {
					let kind = match self {
						Self::Goto(_) => picker::Browse::Goto,
						_ => picker::Browse::Insert,
					};
					app.render();
					picker::open_browse(app, kind);
					if !picker::is_open(app) {
						return Err(fail("no pane has focus"));
					}
					query.clone()
				};
				if let Some(rest) = picker::set_query(app, &query) {
					app.script.typing = Some(rest.to_owned());
					return Ok(Settle::Retry(picker::settled));
				}
				return Ok(Settle::Until { done: picker::settled, then: SETTLED_MS });
			},
			Self::Running(line) => {
				let s = &mut app.session;
				let pane = s
					.focus_id()
					.and_then(|id| s.pane_mut(id))
					.ok_or_else(|| fail("no pane has focus"))?;
				pane.commands.running =
					Some(Running { line: line.clone(), started: Instant::now() });
				s.settings_changed();
			},
			Self::DragPane(n) => return drag_pane(app, leaf(app, *n)?, None),
			Self::DragPaneOver(n, m, place) => {
				return drag_pane(app, leaf(app, *n)?, Some((*m, *place)));
			},
			Self::DragGlimpse(m, place) => {
				let pane = app
					.session
					.glimpse()
					.ok_or_else(|| fail("no glimpse"))?
					.pane;
				return drag_pane(app, pane, Some((*m, *place)));
			},
			Self::MovePane(d) => {
				app.session.move_focused(*d);
			},
			Self::MovePaneToTab(n, session) => {
				let s = &mut app.session;
				let space = match session {
					Some(name) => space_named(s, name)?,
					None => s.space,
				};
				let index = s
					.space_tabs(space)
					.get(n.wrapping_sub(1))
					.copied()
					.ok_or_else(|| fail("no such tab"))?;
				let pane = s.focus_id().ok_or_else(|| fail("no pane has focus"))?;
				if !s.move_pane_to_tab(pane, index) {
					app.render();
					return Err(fail("the pane is already in that tab, or it is on another host"));
				}
				s.focus(pane);
			},
			Self::MovePaneToSession(name) => {
				let s = &mut app.session;
				let space = space_named(s, name)?;
				let pane = s.focus_id().ok_or_else(|| fail("no pane has focus"))?;
				if !s.move_pane_to_space(pane, space) {
					app.render();
					return Err(fail(
						"the pane is its tab's only pane in that session, or it is on another host",
					));
				}
				s.focus(pane);
			},
			Self::MovePaneToNewTab => {
				let s = &mut app.session;
				let pane = s.focus_id().ok_or_else(|| fail("no pane has focus"))?;
				if !s.move_pane_to_new_tab(pane) {
					return Err(fail("the pane is its tab's only pane"));
				}
				s.focus(pane);
			},
			Self::Tidy => super::commands::Command::TidyTabTitle.run(app),
			Self::PreviousTab => {
				if !app.session.show_previous_tab() {
					return Err(fail("no previous tab"));
				}
			},
			Self::CrossSessionClick(click) => {
				app.session.settings.cross_session_click = *click;
				app.session.save_settings();
			},
		}
		app.render();
		Ok(Settle::After(SETTLED_MS))
	}
}
