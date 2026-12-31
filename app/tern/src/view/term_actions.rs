//! The Terminal Actions sheet (phone): what the desktop's pane menu offers
//! a shell, for a thumb (`.ta-acts`, `styles/term-actions.css`).
//!
//! A long press on a terminal's blank space, or ⋯ in the selection's edit
//! menu, opens it in place of the desktop's pane menu ([`routes`]: the
//! phone shell, a shell pane that isn't a chat). It holds no layout
//! actions (splits, picture in picture, zoom, park: a phone shows one pane
//! at a time; the top bar's ⋯ sheet keeps the pane's and tab's own) and no
//! keycaps:
//!
//! - three tiles in thumb reach: Paste, Select Output (the latest command's
//!   output, with handles), Find;
//! - the keys the key row leaves out: Home, End, Page Up, Page Down;
//! - Command History…, Insert Path…, Open Scrollback in Editor and Fold Long
//!   Output, each naming what it acts on;
//! - the shell's own: Clear Screen & Scrollback (which confirms with its exact
//!   scope) and Restart Shell.
//!
//! Done, a swipe down, the scrim or Esc dismisses it.

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_ui::{NodeId, Tag, ui};
use tern_icons::Icon;

use super::{
	Tern,
	commands::Command,
	phone,
	phone_sheet::{self, Detent, Row, Spec, Tile},
	softkeys, term_history, term_run,
	touch::{self, Haptic},
};

/// The terminal sheets' stylesheet (`styles/term-actions.css`): the Actions
/// sheet (`.ta-acts`) and, for [`term_history`], the History sheet
/// (`.ta-hist`), on the phone shell (`html.tn-phone`).
const SHEET: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/term-actions.css");

/// Registers the terminal sheets' [stylesheet](SHEET) with the window, once,
/// bound to the phone sheet host (`tn-phone-sheet`): every `.ps-sheet` variant
/// — the Actions sheet (`.ta-acts`) and, for [`term_history`], the pushed
/// History page (`.ta-hist`) — is that host, so both are styled from startup.
pub(in crate::view) fn install(app: &mut Tern) {
	let errors = app.ui.add_component_sheet("tn-phone-sheet", &SHEET);
	debug_assert!(errors.is_empty(), "term-actions.css: {errors:?}");
}

/// The keys the sheet presses: label, accessible name, glyph and key.
const KEYS: [(&str, &str, &str, stencil_platform::Key); 4] = [
	("Home", "phone.term_actions.key_home", "⇤", stencil_platform::Key::Home),
	("End", "phone.term_actions.key_end", "⇥", stencil_platform::Key::End),
	("PgUp", "phone.term_actions.key_pgup", "⇞", stencil_platform::Key::PageUp),
	("PgDn", "phone.term_actions.key_pgdn", "⇟", stencil_platform::Key::PageDown),
];

/// Whether a press on pane `id`'s content opens the sheet rather than the
/// pane menu: on the phone shell, in a shell (running or ended) that shows
/// no chat.
pub fn routes(app: &Tern, id: u64) -> bool {
	if !phone::on(app) {
		return false;
	}
	let Some(pane) = app.session.pane(id) else {
		return false;
	};
	if pane.term.is_none() && pane.ended.is_none() {
		return false;
	}
	!app
		.stage
		.grid(&app.ui, id)
		.is_some_and(|grid| softkeys::chat(&app.ui, grid.root()))
}

/// Opens the sheet for pane `id` (focusing it), at Medium.
pub fn open(app: &mut Tern, id: u64) {
	if app.session.focus_id() != Some(id) {
		app.session.focus(id);
		app.render();
	}
	let spec = Spec::new(tr!("phone.term_actions.terminal_actions"))
		.at(Detent::Medium)
		.class("ta-acts");
	phone_sheet::open(app, spec, move |app, parts| build(app, parts.page, id));
}

/// Fills the sheet's first page for pane `id`.
fn build(app: &mut Tern, page: NodeId, id: u64) {
	let facts = Facts::of(app, id);
	#[cfg(native)]
	if let Some(share) = super::received::manual(app, id) {
		let group = phone_sheet::group(&mut app.ui, page, "");
		Row::new(tr!("stage.received.paste_shared_item"))
			.icon(Icon::Clipboard)
			.key("paste-shared")
			.on_click(move |doc| {
				super::defer(doc, move |app| {
					phone_sheet::close(app);
					super::received::paste_shared(app, share);
				})
			})
			.mount(&mut app.ui, group);
	}
	let ui = &mut app.ui;
	let tiles = phone_sheet::tiles(ui, page);
	Tile::new(tr!("phone.term_actions.paste"), Icon::Clipboard)
		.key("paste")
		.disabled(facts.kept)
		.on_click(move |doc| super::defer(doc, move |app| run(app, Command::Paste)))
		.mount(ui, tiles);
	Tile::new(tr!("phone.term_actions.select_output"), Icon::Selection)
		.key("select-output")
		.disabled(!facts.blocks)
		.on_click(move |doc| {
			super::defer(doc, move |app| {
				phone_sheet::close(app);
				super::term_select::select_output(app, id);
			});
		})
		.mount(ui, tiles);
	Tile::new(tr!("phone.term_actions.find"), Icon::Search)
		.key("find")
		.on_click(move |doc| super::defer(doc, move |app| run(app, Command::Find)))
		.mount(ui, tiles);
	let nav = ui.create(Tag::Div);
	ui.append(page, nav);
	ui!(patch ui, nav => <div class="ta-nav" role="group" aria-label={tr!("phone.term_actions.keys")}/>);
	for (label, name, glyph, key) in KEYS {
		let btn = ui.create(Tag::Button);
		ui.append(nav, btn);
		ui!(patch ui, btn =>
			<button class="ta-key tp-press tp-btn" type="button" aria-label={crate::i18n::t(name)}
				on:click={move |doc, _| super::defer(doc, move |app| press(app, key))}>
				<span class="ta-glyph" aria-hidden="true">{glyph}</span>
				<span aria-hidden="true">{label}</span>
			</button>
		);
	}
	let group = phone_sheet::group(ui, page, &tr!("phone.term_actions.scrollback"));
	Row::new(tr!("phone.term_actions.command_history"))
		.icon(Icon::History)
		.value(tr!("phone.term_actions.command_count", count = facts.commands))
		.chevron()
		.key("history")
		.on_click(move |doc| super::defer(doc, move |app| term_history::push(app, id)))
		.mount(ui, group);
	Row::new(tr!("phone.term_actions.insert_path"))
		.icon(Icon::PathInsert)
		.value(facts.folder.clone())
		.key("insert-path")
		.disabled(facts.kept)
		.on_click(|doc| super::defer(doc, |app| run(app, Command::InsertPath)))
		.mount(ui, group);
	Row::new(tr!("phone.term_actions.open_scrollback_in_editor"))
		.icon(Icon::File)
		.value(tr!("phone.term_actions.line_count", count = grouped(facts.lines)))
		.key("open-scrollback")
		.disabled(!facts.text)
		.on_click(|doc| super::defer(doc, |app| run(app, Command::OpenScrollback)))
		.mount(ui, group);
	Row::new(tr!("phone.term_actions.fold_long_output"))
		.icon(Icon::List)
		.value("nearest")
		.key("fold")
		.disabled(!facts.blocks)
		.on_click(|doc| super::defer(doc, |app| run(app, Command::FoldOutput)))
		.mount(ui, group);
	let shell = phone_sheet::group(ui, page, &tr!("phone.term_actions.shell"));
	Row::new(tr!("phone.term_actions.clear_screen_scrollback"))
		.icon(Icon::Eraser)
		.value(tr!("phone.term_actions.line_count", count = grouped(facts.lines)))
		.key("clear")
		.disabled(!facts.live)
		.on_click(|doc| super::defer(doc, |app| run(app, Command::Clear)))
		.mount(ui, shell);
	Row::new(tr!("phone.term_actions.restart_shell"))
		.icon(Icon::Refresh)
		.value(facts.shell)
		.destructive()
		.key("restart")
		.disabled(!facts.restarts)
		.on_click(move |doc| super::defer(doc, move |app| restart(app, id)))
		.mount(ui, shell);
}

/// What a restart will launch. A remote daemon picks its own login shell;
/// the phone's environment cannot name it.
fn restart_name(app: &Tern, pane: Option<&crate::session::Pane>) -> String {
	use crate::session::hosts;

	if let Some(word) = pane.and_then(|p| p.block_word()) {
		return word.to_owned();
	}
	if pane.is_some_and(|p| hosts::on_this_machine(hosts::host_of(p.id))) {
		let shell = app.session.settings.shell_program();
		return shell
			.rsplit(['/', '\\'])
			.next()
			.unwrap_or(&shell)
			.to_owned();
	}
	tr!("phone.term_actions.shell_fallback").into_owned()
}

/// Restarts the focused pane `id`'s shell, from here and the pane & tab
/// sheet: at once at a prompt; while a program runs only after a confirmation
/// naming it, as restarting ends it. Does nothing once `id` lost focus: its
/// program can exit and close it while the sheet or the question is up, and
/// the pane focused next was never asked about.
pub(super) fn restart(app: &mut Tern, id: u64) {
	phone_sheet::close(app);
	let Some(pane) = app.session.focused().filter(|p| p.id == id) else {
		return;
	};
	// A restored screen can have the start mark without a command line.
	// Without shell integration the program may only announce its title.
	let asleep = pane.hibernated;
	let running = asleep
		|| pane.commands.running.is_some()
		|| pane.agent.command.is_some()
		|| pane
			.term
			.as_ref()
			.is_some_and(|t| t.screen().command_running())
		|| pane.runs_program();
	if !pane.alive() || !running {
		Command::Restart.run(app);
		return;
	}
	let target = pane.restart_target();
	let name = restart_name(app, Some(pane));
	let line = pane
		.commands
		.running
		.as_ref()
		.map(|r| r.line.as_str())
		.filter(|line| !line.is_empty())
		.or(pane.agent.command.as_deref())
		.map(std::borrow::Cow::Borrowed)
		.or_else(|| pane.title())
		.map_or_else(|| name.clone(), std::borrow::Cow::into_owned);
	let ask = term_run::Confirm::new(
		tr!("phone.term_actions.restart_shell_question"),
		tr!("phone.term_actions.restart", name = &name),
		move |app: &mut Tern| {
			if app
				.session
				.focused()
				.is_some_and(|p| p.restart_target() == target)
			{
				Command::Restart.run(app);
			}
		},
	);
	let ask = if asleep {
		ask.machine(line)
			.prose(tr!("phone.term_actions.is_asleep_and_restarting_starts_fresh"))
	} else {
		ask.prose(tr!("phone.term_actions.ends"))
			.machine(line)
			.prose(tr!("phone.term_actions.which_is_still_running_and_starts_a_fresh"))
			.machine(name)
			.prose(tr!("phone.term_actions.scrollback_is_cleared"))
	};
	term_run::confirm(app, ask);
}

/// What the sheet's rows say about pane `id`.
struct Facts {
	/// Commands in the history log.
	commands: usize,
	/// The pane's folder, as the history's scope names it.
	folder:   String,
	/// Lines in the scrollback and on the screen.
	lines:    usize,
	/// It has text to save: its terminal's, or a lost host's.
	text:     bool,
	/// The shell runs (it has a terminal to clear).
	live:     bool,
	/// It shows a lost host's text ([`crate::session::Pane::keeps_text`]),
	/// with no program to paste into.
	kept:     bool,
	/// Its shell can start again ([`crate::session::Session::restartable`]).
	restarts: bool,
	/// The shell marks its commands (OSC 133), so output can be selected
	/// and folded by command.
	blocks:   bool,
	/// The shell's name: `zsh`.
	shell:    String,
}

impl Facts {
	/// Reads them off pane `id`.
	fn of(app: &Tern, id: u64) -> Self {
		let pane = app.session.pane(id);
		let term = pane.and_then(crate::session::Pane::navigable);
		let lines = term.map_or(0, |t| {
			let screen = t.screen();
			screen.history_len() + usize::from(screen.rows())
		});
		let blocks = pane.is_some_and(|p| p.commands.running.is_some() || p.commands.last.is_some());
		let shell = restart_name(app, pane);
		Self {
			commands: term_history::count(app),
			folder: term_history::folder_label(app, id),
			lines,
			text: term.is_some(),
			live: pane.is_some_and(|p| p.term.is_some()),
			kept: pane.is_some_and(crate::session::Pane::keeps_text),
			restarts: app.session.restartable(id),
			blocks,
			shell,
		}
	}
}

/// `n` with thousands grouped: `2,048`.
fn grouped(n: usize) -> String {
	let digits = n.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (i, c) in digits.chars().enumerate() {
		if i > 0 && (digits.len() - i).is_multiple_of(3) {
			out.push(',');
		}
		out.push(c);
	}
	out
}

/// Closes the sheet and runs `command` on the focused pane.
fn run(app: &mut Tern, command: Command) {
	phone_sheet::close(app);
	command.run(app);
}

/// Presses `key` in the focused pane, the sheet staying up: a selection
/// tick per press.
fn press(app: &mut Tern, key: stencil_platform::Key) {
	touch::haptic(app, Haptic::Selection);
	super::extrakeys::press_key(app, key);
}

/// Where the sheet stands (automation state).
pub fn state(app: &Tern) -> Value {
	json!({ "open": phone_sheet::is_open(app) && !app.ui.query_all(".ps-sheet.ta-acts").unwrap_or_default().is_empty() })
}

#[cfg(all(test, native))]
mod restart_tests {
	use super::{super::stage::tests, *};
	use crate::view::{phone, phone_actions};

	/// A sleeping `FOO=1 claude` block on a phone, Restart shell just tapped
	/// in the sheet `open` shows.
	fn restart_tapped_asleep(open: fn(&mut Tern, u64)) -> tests::Asleep {
		let mut asleep = tests::asleep();
		let tests::Asleep { app, pane, .. } = &mut asleep;
		app.ui.set_viewport(393.0, 852.0, 1.0);
		phone::Script::Phone(None)
			.run(app)
			.expect("the phone client");
		app.session.pane_mut(*pane).expect("the pane").agent.command =
			Some(String::from("FOO=1 claude"));
		app.render();
		assert_eq!(app.session.focus_id(), Some(*pane));
		open(app, *pane);
		click(app, "[data-key=restart]");
		asleep
	}

	fn click(app: &mut Tern, selector: &str) {
		let found = app.ui.query_all(selector).expect("parses");
		assert_eq!(found.len(), 1, "{selector}");
		app.ui.click(found[0]);
		app.drain_deferred();
	}

	fn text(app: &Tern, selector: &str) -> Option<String> {
		let found = app.ui.query_all(selector).expect("parses");
		found.first().map(|&node| app.ui.text_content(node))
	}

	/// The command lines and program names the open question sets in mono.
	fn named(app: &Tern) -> Vec<String> {
		let found = app.ui.query_all(".ta-cf-mono").expect("parses");
		found.iter().map(|&n| app.ui.text_content(n)).collect()
	}

	/// The terminal's sheet and the pane & tab sheet.
	const SHEETS: [fn(&mut Tern, u64); 2] = [open, |app, _| phone_actions::open(app)];

	#[test]
	fn restart_shell_on_a_sleeping_pane_restarts_only_once_confirmed() {
		for sheet in SHEETS {
			let tests::Asleep { mut app, pane, client, .. } = restart_tapped_asleep(sheet);
			// The question for a running program names the fresh one as well.
			assert_eq!(named(&app), ["FOO=1 claude"], "it asks first, as of a sleeping pane");
			let action = text(&app, ".ta-cf-act").expect("an action");
			assert!(
				action.contains("claude") && !action.contains("FOO"),
				"it names the program: {action}"
			);
			let p = app.session.pane(pane).expect("the pane");
			assert!(p.hibernated && p.restart_id.is_none(), "nothing happens before the answer");

			click(&mut app, ".ta-cf-act");
			assert!(
				app.session
					.pane(pane)
					.expect("the pane")
					.restart_id
					.is_some()
			);
			tests::confirm_restart(&mut app, &client, pane);
			let p = app.session.pane(pane).expect("the pane");
			assert!(!p.hibernated && p.hibernate_meta.is_none(), "a fresh program runs");
		}
	}

	#[test]
	fn cancelling_restart_shell_leaves_a_sleeping_pane_asleep() {
		for sheet in SHEETS {
			let tests::Asleep { mut app, pane, .. } = restart_tapped_asleep(sheet);
			click(&mut app, ".ta-cf-cancel");
			let p = app.session.pane(pane).expect("the pane");
			assert!(p.hibernated && !p.waking && p.restart_id.is_none(), "it sleeps on");
			assert!(p.hibernate_meta.is_some(), "with what its daemon saved of it");
			let screen = p.term.as_ref().expect("its frozen screen").screen();
			assert!(screen.surfaces().hibernated().is_some(), "and its transcript");
		}
	}

	#[test]
	fn a_restart_question_does_not_cover_the_next_command_in_the_same_pane() {
		use stencil_term::{Inbox, Screen, Terminal};

		use crate::{
			session::{Session, tests::Played},
			settings::Settings,
		};

		let settings = Settings { shell: String::from("/bin/fish"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(393.0, 852.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		let id = app.session.focus_id().expect("a shell");
		// Attached after a command started without reporting its line.
		let mut screen = Screen::new(80, 24);
		screen.feed(b"\x1b]133;C\x07");
		let screen = Screen::restore(&screen.save(), stencil_term::Config::default()).unwrap();
		let inbox = Inbox::new();
		app.session.pane_mut(id).unwrap().term = Some(Terminal::remote(screen, Played, &inbox));
		open(&mut app, id);
		click(&mut app, "[data-key=restart]");
		assert_eq!(named(&app), ["fish", "fish"]);

		// The other window starts another command before this one answers.
		inbox.push(b"\x1b]133;D;0\x07\x1b]133;C;cmdline=make\x07");
		app.session.poll();
		click(&mut app, ".ta-cf-act");
		let pane = app.session.pane(id).expect("the pane");
		assert_eq!(pane.commands.running.as_ref().map(|r| r.line.as_str()), Some("make"));
	}
}

#[cfg(test)]
mod tests {
	use super::grouped;

	#[test]
	fn counts_group_thousands() {
		assert_eq!(grouped(7), "7");
		assert_eq!(grouped(2048), "2,048");
		assert_eq!(grouped(1_234_567), "1,234,567");
	}
}
