//! New, on the phone (`+` in the top bar).
//!
//! One sheet for creating every kind of block. Its scope bar says where the
//! block starts (the folder pill, which pushes a folder picker inside the
//! sheet) and where it lands (one toggle, New tab or In tab: a tab of its own,
//! or a pane added to this tab, which is Split on a phone). Six tiles create
//! the common kinds at once (Terminal, Agent, Git, Files, Note, Carly);
//! Workspace blocks lists the rest, and Plugins the block types the current
//! host's plugins offer. One tap creates: the sheet drops and the block arrives
//! where it lives, with a light impact. A long press on `+` asks Carly instead,
//! as one on the bell does (`super::phone`).

use std::{fmt::Write as _, path::PathBuf};

use stencil_i18n::tr;
use stencil_ui::{NodeId, ui};
use tern_icons::Icon;

use super::{
	Tern,
	commands::Command,
	phone_sheet::{self, Detent, Row, Spec, Tile},
	touch::{self, Haptic},
};
use crate::{
	layout::Dir,
	session::{Landing, Launch, display_path, file::Where},
};

/// The New sheet's choices (a field of the phone shell).
#[derive(Default)]
pub struct New {
	/// The block lands in this tab (In tab) rather than a tab of its own.
	in_tab: bool,
	/// An explicit starting folder; `None` leaves each tile's default intact.
	dir:    Option<PathBuf>,
	/// The sheet's first page, whose scope bar tracks the choices.
	page:   NodeId,
}

/// A kind the sheet creates.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
	/// A shell.
	Terminal,
	/// The agent command.
	Agent,
	/// Any other block, which its command opens.
	Block(Command),
	/// A block type (`plugin.block`) of the current host's plugins.
	Plugin(String),
}

#[derive(Clone)]
enum NewAction {
	PickFolder,
	Place(bool),
	Create(Kind),
}

/// Opens New with New tab chosen.
pub fn open(app: &mut Tern) {
	show(app, false);
}

/// Opens New with In tab chosen: the switcher's Add pane.
pub fn open_in_tab(app: &mut Tern) {
	show(app, true);
}

/// Opens the sheet, `in_tab` chosen.
fn show(app: &mut Tern, in_tab: bool) {
	app.phone_ui.bar.new.in_tab = in_tab;
	app.phone_ui.bar.new.dir = None;
	let name = app.session.current_space().name.clone();
	phone_sheet::open(
		app,
		Spec::new(tr!("phone.new.new_in", name = &name))
			.class("pn-new")
			.at(Detent::Medium),
		|app, parts| {
			app.phone_ui.bar.new.page = parts.page;
			fill(app);
		},
	);
}

/// The folder shown in the sheet: the chosen one, else the focused pane's.
fn folder(app: &Tern) -> PathBuf {
	app.phone_ui
		.bar
		.new
		.dir
		.clone()
		.unwrap_or_else(|| app.session.start_dir())
}

/// Only the scope bar changes when a folder or landing place is chosen.
fn scope_bar(app: &mut Tern) {
	let page = app.phone_ui.bar.new.page;
	let in_tab = app.phone_ui.bar.new.in_tab;
	let dir = display_path(&folder(app));
	let ui = &mut app.ui;
	let (new_tab, here) = (tr!("phone.new.new_tab"), tr!("phone.new.in_tab"));
	let (now, next, place_icon) = if in_tab {
		(&here, &new_tab, Icon::Split)
	} else {
		(&new_tab, &here, Icon::TabsH)
	};
	let place = tr!("phone.new.place_toggle", now = now, next = next);
	ui!(retain ui, page =>
		<div class="pn-bar">
			<button class="pn-dir tp-press tp-btn" type="button" aria-haspopup="dialog"
				aria-label={tr!("phone.new.starts_in", dir = &dir)}
				on:click={NewAction::PickFolder}>
				<i:folder/><span class="pn-dl">{dir}</span><i:chev class="pn-chev"/>
			</button>
			<button class="pn-place tp-press tp-btn" type="button" title={place.as_str()}
				aria-label={place.as_str()}
				on:click={NewAction::Place(!in_tab)}><i:{place_icon}/></button>
		</div>
	);
}

/// Mounts the first page once; each choice keeps its press and focus.
fn fill(app: &mut Tern) {
	scope_bar(app);
	let page = app.phone_ui.bar.new.page;
	let space = app.session.space;
	let git = git_line(app);
	let carly = super::carly::offered(app);
	let agent = app.session.settings.agent_command.trim().to_owned();
	let screen = Command::NewScreenBlock.available(app);
	let ui = &mut app.ui;
	ui.on_action::<NewAction>(page, move |doc, action| {
		let action = action.clone();
		super::defer(doc, move |app| match action {
			NewAction::PickFolder => pick_folder(app),
			NewAction::Place(in_tab) => choose_place(app, in_tab),
			NewAction::Create(kind) => create(app, space, kind),
		});
		true
	});
	let tiles = phone_sheet::tiles(ui, page);
	let common = [
		(
			tr!("phone.new.terminal"),
			Icon::TileShell,
			tr!("phone.new.login_shell").into_owned(),
			Kind::Terminal,
			"terminal",
		),
		(
			tr!("phone.new.agent"),
			Icon::TileAgent,
			if agent.is_empty() {
				tr!("phone.new.agent_chat").into_owned()
			} else {
				agent
			},
			Kind::Agent,
			"agent",
		),
		(tr!("phone.new.git"), Icon::TileGit, git, Kind::Block(Command::NewGitBlock), "git"),
		(
			tr!("phone.new.files"),
			Icon::Files,
			tr!("phone.new.full_page_tree").into_owned(),
			Kind::Block(Command::Files),
			"files",
		),
		(
			tr!("phone.new.note"),
			Icon::TileNote,
			tr!("phone.new.markdown").into_owned(),
			Kind::Block(Command::NewNote),
			"note",
		),
		(
			tr!("phone.new.carly"),
			Icon::TileCarly,
			tr!("phone.new.assistant").into_owned(),
			Kind::Block(Command::NewCarlyBlock),
			"carly",
		),
	];
	for (label, icon, meta, kind, key) in common {
		if key == "carly" && !carly {
			continue;
		}
		Tile::new(label, icon)
			.meta(meta)
			.key(key)
			.on_click(move |doc| {
				doc.emit(page, NewAction::Create(kind.clone()));
			})
			.mount(ui, tiles);
	}
	phone_sheet::section(ui, page, &tr!("phone.new.workspace_blocks"));
	let group = phone_sheet::group(ui, page, &tr!("phone.new.workspace_blocks"));
	let more = [
		(
			tr!("phone.new.browser_preview"),
			Icon::Globe,
			tr!("phone.new.url_localhost"),
			Command::NewBrowserBlock,
		),
		(tr!("phone.new.task_board"), Icon::Kanban, "TODO.md".into(), Command::NewBoardBlock),
		(
			tr!("phone.new.sqlite_database"),
			Icon::Database,
			tr!("phone.new.database_file_or_memory"),
			Command::NewDatabase,
		),
		(tr!("phone.new.notebook"), Icon::AppPython, ".ipynb".into(), Command::NewNotebook),
		(tr!("phone.new.canvas"), Icon::Canvas, tr!("phone.new.sketch"), Command::NewCanvasBlock),
		(
			tr!("phone.new.processes"),
			Icon::Activity,
			tr!("phone.new.task_manager"),
			Command::NewTaskManagerBlock,
		),
		(
			tr!("phone.new.remote_screen"),
			Icon::Monitor,
			tr!("phone.new.live_display"),
			Command::NewScreenBlock,
		),
	];
	let more = more
		.into_iter()
		.filter(|(.., command)| screen || *command != Command::NewScreenBlock);
	for (label, icon, value, command) in more {
		Row::new(label)
			.icon(icon)
			.value(value)
			.on_click(move |doc| {
				doc.emit(page, NewAction::Create(Kind::Block(command)));
			})
			.mount(ui, group);
	}
	let mut offers = app.session.block_offers().peekable();
	if offers.peek().is_none() {
		return;
	}
	let heading = tr!("core.palette_group.plugins");
	phone_sheet::section(ui, page, &heading);
	let group = phone_sheet::group(ui, page, &heading);
	for offer in offers {
		let kind = Kind::Plugin(offer.kind);
		let mut row = Row::new(offer.title).icon(offer.icon);
		// Two plugins may title their blocks alike.
		if offer.plugin != offer.title {
			row = row.value(offer.plugin);
		}
		row.on_click(move |doc| {
			doc.emit(page, NewAction::Create(kind.clone()));
		})
		.mount(ui, group);
	}
}

/// The Git tile's line: the focused checkout's branch and changes.
fn git_line(app: &Tern) -> String {
	let Some(sum) = app.session.focus_id().and_then(|id| app.session.git_of(id)) else {
		return tr!("phone.new.no_checkout_here").into_owned();
	};
	let mut line = sum
		.branch
		.clone()
		.unwrap_or_else(|| String::from("detached"));
	if sum.modified > 0 {
		let _ = write!(line, " ●{}", sum.modified);
	}
	if sum.staged > 0 {
		let _ = write!(line, " +{}", sum.staged);
	}
	line
}

/// New tab or In tab chosen (the toggle flips it), with a selection tick.
fn choose_place(app: &mut Tern, in_tab: bool) {
	if app.phone_ui.bar.new.in_tab == in_tab {
		return;
	}
	app.phone_ui.bar.new.in_tab = in_tab;
	touch::haptic(app, Haptic::Selection);
	scope_bar(app);
}

/// Pushes the folder picker: where the focused pane is and the folders
/// above it, then the other folders this session's panes are in.
fn pick_folder(app: &mut Tern) {
	let here = app.session.start_dir();
	let mut dirs: Vec<PathBuf> = here.ancestors().take(5).map(PathBuf::from).collect();
	for pane in &app.session.panes {
		if !dirs.contains(&pane.dir.path) {
			dirs.push(pane.dir.path.clone());
		}
	}
	let chosen = folder(app);
	phone_sheet::push(app, tr!("phone.new.start_in"), move |app, page| {
		let ui = &mut app.ui;
		let group = phone_sheet::group(ui, page, &tr!("phone.new.folders"));
		for dir in dirs {
			let label = display_path(&dir);
			let mut row = Row::new(label).icon(Icon::Folder);
			if dir == chosen {
				row = row.value("✓");
			}
			row.on_click(move |doc| {
				let dir = dir.clone();
				super::defer(doc, move |app| {
					app.phone_ui.bar.new.dir = Some(dir);
					touch::haptic(app, Haptic::Selection);
					phone_sheet::pop(app);
					scope_bar(app);
				});
			})
			.mount(ui, group);
		}
	});
}

/// Creates `kind` where the choices say; the sheet drops first.
fn create(app: &mut Tern, space: u64, kind: Kind) {
	if matches!(kind, Kind::Terminal) && space != app.session.space {
		phone_sheet::close(app);
		return;
	}
	let in_tab = app.phone_ui.bar.new.in_tab;
	let dir = app.phone_ui.bar.new.dir.take();
	phone_sheet::close(app);
	touch::haptic(app, Haptic::Light);
	match kind {
		Kind::Terminal => launch(app, dir, None, in_tab),
		Kind::Agent => {
			let command = app.session.settings.agent_command.trim().to_owned();
			if command.is_empty() {
				block(app, Command::NewAgentBlock, in_tab);
			} else {
				launch(app, dir, Some(command), in_tab);
			}
		},
		// Files is a page over the pane, wherever it was asked from.
		Kind::Block(Command::Files) => Command::Files.run(app),
		Kind::Block(command) => block(app, command, in_tab),
		Kind::Plugin(kind) => land(app, in_tab, |app| {
			let host = app.session.current_host();
			app.session
				.new_plugin_block(host, &kind, Vec::new(), dir, Where::Beside);
			app.render();
		}),
	}
}

/// Starts `command` (`None`: a shell) in `dir` (`None`: where a new tab or
/// pane would), in a tab of its own or beside the focused pane.
fn launch(app: &mut Tern, dir: Option<PathBuf>, command: Option<String>, in_tab: bool) {
	let launch = Launch { cwd: dir, command, ..Launch::default() };
	let s = &mut app.session;
	if let Some(focus) = s.focus_id().filter(|_| in_tab) {
		s.split_at(focus, Dir::Right, launch);
	} else {
		let implicit_terminal = !in_tab && launch.cwd.is_none() && launch.command.is_none();
		s.nav.landing = Landing::Tab;
		// The Terminal tile opens a shell, not the configured chooser.
		if implicit_terminal {
			s.new_tab_terminal();
		} else {
			s.new_tab_with(launch);
		}
		s.nav.landing = Landing::Beside;
	}
	app.render();
}

/// Runs block `command`, its block landing where `in_tab` says.
fn block(app: &mut Tern, command: Command, in_tab: bool) {
	land(app, in_tab, |app| command.run(app));
}

/// Runs `open` with the block it opens landing beside the focused pane
/// (`in_tab`), or in a tab of its own.
fn land(app: &mut Tern, in_tab: bool, open: impl FnOnce(&mut Tern)) {
	app.session.nav.landing = if in_tab {
		Landing::Beside
	} else {
		Landing::Tab
	};
	open(app);
	app.session.nav.landing = Landing::Beside;
}
