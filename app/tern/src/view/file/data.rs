//! Structured data files' ties to the window: what their views may fetch
//! ([`Net`]), package scripts and commands run in terminal panes beside
//! them, and files opened beside them at a key.

use stencil_data::{Format, NodeId, Seg, Tree, Value};
use stencil_editor::data::{Net, ScriptState};

use super::*;
use crate::{layout::Dir, session::Launch};

/// A package script or command a file block runs in a terminal pane.
pub(super) struct Run {
	/// The block that asked.
	block:      u64,
	/// The script's name (`None`: a one-off command, forgotten once typed).
	script:     Option<String>,
	/// The pane it runs in.
	pane:       u64,
	/// The command line still to type at the pane's prompt.
	pending:    Option<String>,
	/// The pane's command generation when the line was typed: a command
	/// finished after it is this run's.
	generation: u64,
	/// What the block was last told.
	state:      ScriptState,
}

/// A file opened beside a block, waiting for its text to reveal `key`.
pub(super) struct Reveal {
	/// The block showing it.
	block: u64,
	/// The key path to reveal.
	key:   Vec<String>,
}

/// Runs package script `script` (`command`) of block `block` in folder
/// `cwd`: in the pane its last run used while that still shows a shell
/// (shown only while the run goes on), else in a new pane beside the block.
pub(super) fn run_script(app: &mut Tern, block: u64, script: &str, command: &str, cwd: &Path) {
	let earlier = app
		.files
		.runs
		.iter()
		.position(|r| r.block == block && r.script.as_deref() == Some(script));
	if let Some(i) = earlier {
		let pane = app.files.runs[i].pane;
		if let Some(p) = app
			.session
			.pane(pane)
			.filter(|p| p.alive() && p.term.is_some())
		{
			let busy = p.commands.running.is_some() || app.files.runs[i].pending.is_some();
			if !busy {
				let moved = p.dir.path != cwd;
				app.files.runs[i].pending = Some(line(command, moved.then_some(cwd)));
			}
			app.session.focus(pane);
			app.render();
			return;
		}
		app.files.runs.swap_remove(i);
	}
	let Some(pane) = split(app, block, cwd) else {
		return;
	};
	app.files.runs.push(Run {
		block,
		script: Some(script.to_owned()),
		pane,
		pending: Some(line(command, None)),
		generation: 0,
		state: ScriptState::Idle,
	});
	app.render();
}

/// Runs `command` (an install) in folder `cwd`, in a new pane beside block
/// `block`.
pub(super) fn run_command(app: &mut Tern, block: u64, command: &str, cwd: &Path) {
	let Some(pane) = split(app, block, cwd) else {
		return;
	};
	app.files.runs.push(Run {
		block,
		script: None,
		pane,
		pending: Some(line(command, None)),
		generation: 0,
		state: ScriptState::Idle,
	});
	app.render();
}

/// A shell in folder `cwd` in a new pane right of block `block`.
fn split(app: &mut Tern, block: u64, cwd: &Path) -> Option<u64> {
	let launch = Launch { cwd: Some(cwd.to_path_buf()), ..Launch::default() };
	let pane = app.session.split_at(block, Dir::Right, launch);
	if pane.is_none() {
		tracing::debug!(block, cwd = %cwd.display(), "no pane for a data file's command");
	}
	pane
}

/// `command` as typed at a prompt, changing to `cwd` first when given.
fn line(command: &str, cwd: Option<&Path>) -> String {
	match cwd {
		Some(cwd) => format!("cd {} && {command}", crate::browse::quote(&cwd.to_string_lossy())),
		None => command.to_owned(),
	}
}

/// Opens `path` beside block `block`, on its host, revealing key path `key`
/// once its text is in (`key` empty: the top).
pub(super) fn open_beside(app: &mut Tern, block: u64, path: &Path, key: &[String]) {
	let Some(host) = app
		.session
		.pane(block)
		.and_then(Pane::file)
		.map(|b| b.file.host)
	else {
		return;
	};
	let file = FileRef { host, path: path.to_path_buf() };
	let Some(opened) = super::open(app, Open::new(file, Where::Split(block, Dir::Right))) else {
		return;
	};
	if !key.is_empty() {
		app.files.reveals.retain(|r| r.block != opened);
		app.files
			.reveals
			.push(Reveal { block: opened, key: key.to_vec() });
	}
}

/// A headless window neither fetches nor reads earlier answers. An offline
/// window may still read its cache.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Access {
	online: bool,
	cache:  bool,
}

pub(super) fn online(session: &crate::session::Session) -> bool {
	session.settings.files.online && !session.ephemeral()
}

pub(super) fn publish_access(
	ui: &mut UiDocument,
	owner: stencil_ui::NodeId,
	session: &crate::session::Session,
) {
	ui.provide(owner, Access { online: online(session), cache: !session.ephemeral() });
}

/// FileView keeps the actual policy across mode changes and document resets.
pub(super) fn watch_access(ui: &mut UiDocument, root: stencil_ui::NodeId) {
	ui.watch_context::<Access>(root, |ui, root| {
		let Some(&access) = ui.context::<Access>(root) else {
			return;
		};
		let net =
			Net { online: access.online, cache: if access.cache { cache_dir() } else { None } };
		FileHandle::from_root(root).with_view(ui, |ui, view| view.set_net(ui, net));
	});
}

/// Where the data views cache schemas and registry answers.
pub(super) fn cache_dir() -> Option<PathBuf> {
	#[cfg(native)]
	{
		stencil_os::user::Env::current()
			.cache_dir("Tern")
			.map(|dir| dir.join("data"))
	}
	#[cfg(not(native))]
	{
		None
	}
}

/// Deliver outstanding commands, script results and key reveals once the
/// corresponding views are ready.
pub(super) fn sync(app: &mut Tern) {
	sync_runs(app);
	sync_reveals(app);
}

/// Types pending command lines once their pane's shell shows its prompt,
/// and tells the blocks how their scripts' runs went (from the commands
/// the pane's shell reported).
fn sync_runs(app: &mut Tern) {
	if app.files.runs.is_empty() {
		return;
	}
	let now = app.ui.now;
	let Tern { ui, stage, files, session, .. } = app;
	files.runs.retain_mut(|run| {
		let Some(pane) = session.pane_mut(run.pane).filter(|p| p.alive()) else {
			// Its pane closed (or its shell ended): a run under way is no
			// longer followed; a finished one keeps its result.
			if matches!(run.state, ScriptState::Running { .. })
				&& let (Some(name), Some(handle)) = (
					&run.script,
					stage
						.registered::<stencil_editor::FileHandle>(run.block)
						.copied(),
				) {
				handle.with_view(ui, |ui, view| view.set_script(ui, name, ScriptState::Idle));
			}
			return false;
		};
		if let Some(line) = &run.pending {
			if !pane.at_prompt() {
				return true;
			}
			let Some(term) = pane.term.as_mut() else {
				return true;
			};
			term.write(format!("{line}\r").as_bytes());
			run.pending = None;
			run.generation = pane.commands.generation;
			if run.script.is_none() {
				return false;
			}
		}
		let commands = &pane.commands;
		let state = match (&commands.last, commands.finished) {
			(Some(last), Some(done)) if done > run.generation => match run.state {
				// A later command in the same pane must not replace this result.
				ScriptState::Passed { .. } | ScriptState::Failed { .. } => run.state,
				_ => {
					let elapsed = last.took.as_secs_f64() * 1000.0;
					if last.status == 0 {
						ScriptState::Passed { elapsed }
					} else {
						ScriptState::Failed { elapsed }
					}
				},
			},
			_ => match run.state {
				ScriptState::Running { .. } => run.state,
				_ => ScriptState::Running { since: now },
			},
		};
		if state != run.state {
			run.state = state;
			if let (Some(name), Some(handle)) = (
				&run.script,
				stage
					.registered::<stencil_editor::FileHandle>(run.block)
					.copied(),
			) {
				handle.with_view(ui, |ui, view| view.set_script(ui, name, state));
			}
		}
		session.pane(run.block).is_some()
	});
}

/// Reveals the keys files opened beside a block asked for, once their text
/// is in: the outline or form selects the entry, the code view puts the
/// caret on it.
fn sync_reveals(app: &mut Tern) {
	if app.files.reveals.is_empty() {
		return;
	}
	let Tern { ui, stage, files, session, .. } = app;
	let Files { reveals, blocks, block_index, docs, doc_index, .. } = files;
	reveals.retain(|reveal| {
		let Some(block) = session.pane(reveal.block).and_then(Pane::file) else {
			return false;
		};
		let Some(doc) = block_index
			.get(&reveal.block)
			.and_then(|&i| blocks.get(i))
			.and_then(|s| doc_index.get(&s.doc))
			.and_then(|&i| docs.get(i))
		else {
			return true;
		};
		let (Load::Ready, Some(text)) = (&doc.load, &doc.text) else {
			return true;
		};
		let Some(handle) = stage
			.registered::<stencil_editor::FileHandle>(reveal.block)
			.copied()
		else {
			return true;
		};
		let Some(format) = Format::from_path(&block.file.path) else {
			return false;
		};
		let text = text.borrow();
		let tree = stencil_data::parse(format, &text.text.to_string());
		let Some((path, node)) = find(&tree, &reveal.key) else {
			tracing::debug!(key = ?reveal.key, "no entry at the key a file opened beside asked for");
			return false;
		};
		let data_mode =
			matches!(block.mode, Mode::Outline | Mode::Form | Mode::Packages | Mode::Rules);
		let data_h = handle
			.view(ui)
			.and_then(stencil_editor::FileView::data)
			.filter(|_| data_mode);
		if let Some(data) = data_h {
			data.with(ui, |ui, data| data.reveal_path(ui, &path));
		} else {
			let at = tree.node(node).entry.start.min(text.text.len());
			let line = text.text.byte_to_line(at);
			let col = text
				.text
				.text(text.text.line_to_byte(line)..at)
				.chars()
				.count();
			let line = u32::try_from(line + 1).unwrap_or(u32::MAX);
			let col = u32::try_from(col + 1).unwrap_or(u32::MAX);
			handle.with_view(ui, |ui, view| view.goto(ui, &text, line.into(), Some(col)));
		}
		false
	});
}

/// The entry at key path `key` (a list's items by their index) and its
/// steps from the root.
fn find(tree: &Tree, key: &[String]) -> Option<(Vec<Seg>, NodeId)> {
	let mut path = Vec::with_capacity(key.len());
	let mut at = NodeId::ROOT;
	for step in key {
		let node = tree.node(at);
		let (seg, next) = match &node.value {
			Value::List => {
				let i = step.parse::<usize>().ok()?;
				(Seg::Index(i), node.children.get(i).copied()?)
			},
			_ => (Seg::Key(step.clone()), tree.child(at, step)?),
		};
		path.push(seg);
		at = next;
	}
	Some((path, at))
}
