//! World commands for sessions and blocks (see `world`).

use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_thread::{Qos, blocking};
use stencil_window::grammar::Grammar;

use super::{Tern, palette, world};
use crate::{
	plugins::cx::agents,
	session::hosts,
	settings::{BlockKind, ConfirmClose, NewBlocks},
};

/// Settle after a command (ms).
const SETTLED_MS: f64 = 450.0;

/// A sessions and blocks world command.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Sess {
	/// Creates a session, switches to it and opens its first tab.
	///
	/// Without a name it gets a random one.
	#[op("session new [{name}]")]
	New(Option<String>),
	/// Switches to the session of that name.
	#[op("session switch {name}")]
	Switch(String),
	/// Renames the current session.
	#[op("session rename {name}")]
	Rename(String),
	/// Sets the current session's color (`none` clears it).
	#[op("session color {color}")]
	Color(String),
	/// Closes the current session.
	///
	/// Through [`super::guard`]: a locked session refuses, and Confirm before
	/// closing may ask.
	#[op("session close")]
	Close,
	/// Locks or unlocks the current session.
	///
	/// Doesn't wait for the session's programs to show their prompts.
	#[op("session lock")]
	Lock,
	/// Makes the focused block end its session once its program exits with
	/// status 0.
	///
	/// As `tern new … --end-on-success` starts one; the window then shows
	/// the session it showed before.
	#[op("session end-on-success")]
	EndOnSuccess,
	/// Sets Confirm before closing.
	#[op("confirm-close {policy}")]
	ConfirmClose(ConfirmClose),
	/// Opens the session switcher with the query typed.
	///
	/// The palette's Sessions scope; the query's words are joined.
	#[op("sessions {query...}")]
	Switcher(String),
	/// Opens a shell or agent block beside the focused pane (⇧⌘T, ⇧⌘A).
	#[op("block {kind}")]
	Block(BlockKind),
	/// Sets what agent blocks run.
	///
	/// Headless runs use something deterministic, such as `printf`.
	/// `{fixtures}` is the file fixtures' directory, as `run` writes it.
	#[op("agent-command {command}")]
	AgentCommand(String),
	/// Sets what new tabs and splits open.
	///
	/// `ask` opens a chooser block listing the block types.
	#[op("new-blocks {kind}")]
	NewBlocks(NewBlocks),
	/// Answers the window's agents as `agents`: the rows `cx.agents:list()`
	/// gives a plugin, whatever their session.
	///
	/// `tern agents` asks it of a window.
	#[op("agents list")]
	Agents,
	/// Answers one agent's row as `agent`.
	/// Its `wait` facts let a control client tell old replies from new ones.
	///
	/// The agent is a block id as `tern ls` shows it, `@focused`, a title or
	/// a program name. Fails when it names no agent.
	#[op("agents get {agent}")]
	Agent(String),
	/// Answers as `settled` whether no question in block `pane` waits for an
	/// answer, as its host's daemon knows: `false` while one does, `null`
	/// when the host is out of reach.
	///
	/// `ask` is a number the caller uses once. `tern agents wait` asks it of
	/// a window.
	#[op("agents settled {pane} {ask}")]
	Settled(u64, u64),
	/// Answers the last messages of an agent's conversation as `messages`
	/// (50 unless a count is given, at most 1000), as `cx.agents:transcript`
	/// gives a plugin.
	///
	/// Fails when the agent names no agent.
	#[op("agents transcript {agent} [{last}]")]
	Transcript(String, Option<u16>),
}

impl Sess {
	/// Runs the command.
	///
	/// # Errors
	/// When `session switch` names no session, or an `agents` command no
	/// agent.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let s = &mut app.session;
		match self {
			Self::New(name) => {
				s.new_space(name.clone());
			},
			Self::Switch(name) => {
				let id = s
					.spaces
					.iter()
					.find(|x| x.name.eq_ignore_ascii_case(name))
					.map(|x| x.id)
					.ok_or_else(|| CommandError::Failed(format!("no session named “{name}”")))?;
				s.switch_space(id);
			},
			Self::Rename(name) => {
				let space = s.space;
				s.rename_space(space, name.clone());
			},
			Self::Color(name) => {
				let space = s.space;
				let color = if name.eq_ignore_ascii_case("none") {
					None
				} else {
					Some(
						crate::session::TabColor::ALL
							.into_iter()
							.find(|c| c.key().eq_ignore_ascii_case(name))
							.ok_or_else(|| {
								CommandError::Failed(format!("unknown session color “{name}”"))
							})?,
					)
				};
				s.color_space(space, color);
			},
			Self::Close => {
				let space = s.space;
				super::guard::close(app, super::guard::Target::Space(space));
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Lock => {
				// Locking starts nothing: no prompt to wait for, and the
				// session it guards usually runs a program.
				super::guard::toggle_lock(app);
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::EndOnSuccess => {
				let pane = s.focus_id().and_then(|id| s.pane_mut(id)).ok_or_else(|| {
					CommandError::Failed(tr!("stage.sessworld.no_focused_block").into_owned())
				})?;
				pane.end_on_success = true;
			},
			Self::ConfirmClose(policy) => s.settings.confirm_close = *policy,
			Self::Switcher(query) => {
				palette::open_scope(app, palette::Scope::Sessions);
				palette::set_query(app, query);
				return Ok(Settle::After(SETTLED_MS));
			},
			Self::Block(kind) => s.new_block(*kind),
			Self::AgentCommand(command) => world::with_fixtures(command)?
				.as_ref()
				.clone_into(&mut s.settings.agent_command),
			Self::NewBlocks(kind) => s.settings.new_blocks = *kind,
			Self::Agents => return Ok(Settle::NONE),
			&Self::Settled(pane, ask) => {
				return Ok(if settled(app, pane, ask) {
					Settle::NONE
				} else {
					Settle::Retry(|app| app.settled.answered())
				});
			},
			Self::Agent(agent) | Self::Transcript(agent, _) => {
				agents::named(app, agent).map_err(CommandError::Failed)?;
				return Ok(Settle::NONE);
			},
		}
		app.render();
		Ok(Settle::Until { done: world::ready, then: SETTLED_MS })
	}

	/// What the command answers a control client with
	/// ([`stencil_harness::scenario::World::answer`]): the `agents` commands
	/// what they read, the others nothing.
	pub fn answer(&self, app: &Tern) -> Option<serde_json::Value> {
		match self {
			Self::Agents => Some(serde_json::json!({ "agents": agents::rows(app) })),
			Self::Agent(agent) => {
				let pane = agents::named(app, agent).ok()?;
				Some(agents::wait_row(app, pane))
			},
			Self::Settled(..) => Some(serde_json::json!({ "settled": app.settled.told })),
			Self::Transcript(agent, last) => {
				let pane = agents::named(app, agent).ok()?;
				let messages = agents::recent(pane, last.map(usize::from));
				Some(serde_json::json!({ "messages": messages }))
			},
			_ => None,
		}
	}
}

/// What [`Sess::Settled`] asked the daemons of blocks' hosts.
#[derive(Default)]
pub(super) struct Settled {
	/// The questions on their way or not told yet, by their caller's number.
	asked: Vec<(u64, flume::Receiver<Option<bool>>)>,
	/// The answer the command run last tells.
	told:  Option<bool>,
}

impl Settled {
	/// Whether an answer came that was not told yet.
	fn answered(&self) -> bool {
		self
			.asked
			.iter()
			.any(|(_, answer)| !answer.is_empty() || answer.is_disconnected())
	}
}

/// Whether `app` can tell the answer to question `ask` about block `pane`
/// ([`Settled::told`]); asks the block's host when the question is new.
fn settled(app: &mut Tern, pane: u64, ask: u64) -> bool {
	let settled = &mut app.settled;
	if let Some(at) = settled.asked.iter().position(|&(asked, _)| asked == ask) {
		let answer = &settled.asked[at].1;
		if answer.is_empty() && !answer.is_disconnected() {
			return false;
		}
		settled.told = answer.try_recv().unwrap_or_default();
		settled.asked.swap_remove(at);
		return true;
	}
	// An answer nobody took was for a wait that ended; one still wanted is
	// asked for again.
	settled
		.asked
		.retain(|(_, answer)| answer.is_empty() && !answer.is_disconnected());
	let client = app
		.session
		.host(hosts::host_of(pane))
		.and_then(|host| host.link.client().cloned());
	let Some(client) = client else {
		app.settled.told = None;
		return true;
	};
	let (tx, rx) = flume::bounded(1);
	let query = move || {
		let native = hosts::native(pane);
		let settled = client.inspect().ok().and_then(|inspect| {
			let info = inspect.panes.iter().find(|info| info.pane == native)?;
			Some(info.settled)
		});
		// The window may have closed meanwhile.
		let _ = tx.send(settled);
	};
	if let Err(error) = blocking::run(Qos::User, query) {
		tracing::warn!(%error, "cannot ask a block's host about its question");
	}
	app.settled.asked.push((ask, rx));
	false
}

#[cfg(test)]
mod tests {
	use std::time::{Duration, Instant};

	use super::*;
	use crate::{
		daemon::{
			client::Client,
			wire::{ClientKind, Spawn},
		},
		session::Session,
		settings::Settings,
	};

	/// Runs `agents settled` for `pane` as question `ask` until it answers.
	fn ask(app: &mut Tern, pane: u64, ask: u64) -> serde_json::Value {
		let command = Sess::Settled(pane, ask);
		let deadline = Instant::now() + Duration::from_secs(5);
		while let Settle::Retry(ready) = command.run(app).expect("it runs") {
			while !ready(app) {
				assert!(Instant::now() < deadline, "no answer");
				std::thread::sleep(Duration::from_millis(5));
			}
		}
		command.answer(app).expect("an answer")["settled"].clone()
	}

	/// A block of another host: its own daemon tells that its question was
	/// answered, and an answer nobody took goes to no later question.
	#[test]
	fn the_daemon_of_a_blocks_host_tells_whether_its_question_was_answered() {
		let dir = tempfile::tempdir().expect("tmp");
		let socket = crate::daemon::private_socket(dir.path());
		let served = socket.clone();
		stencil_thread::Builder::new("tern-test-daemon", Qos::User)
			.spawn(move || crate::daemon::serve(&served))
			.expect("daemon thread");
		let deadline = Instant::now() + Duration::from_secs(5);
		let (client, welcome) = loop {
			match Client::connect_as(&socket, ClientKind::Window, "2") {
				Ok(attached) => break attached,
				Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
			}
			std::thread::sleep(Duration::from_millis(5));
		};
		let native = welcome.ids + 2;
		let program = r"printf '\033]7501;state=blocked:msg=T25lPw==\007'; read a; read b";
		client.start(Spawn {
			pane:      native,
			cwd:       dir.path().to_string_lossy().into_owned(),
			program:   String::from("/bin/sh"),
			args:      vec![String::from("-c"), String::from(program)],
			cols:      80,
			rows:      24,
			theme:     None,
			keep_open: false,
			prompt:    None,
			plugin:    None,
			limits:    None,
			reopens:   None,
			folder_of: None,
		});
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
		let host = app
			.session
			.attach_client("box", client.clone(), welcome)
			.expect("attached");
		let pane = hosts::tagged(host, native);

		let mut asks = 0;
		while ask(&mut app, pane, asks) != false {
			assert!(Instant::now() < deadline, "it never asked");
			asks += 1;
		}

		// Its wait ended before it took this answer.
		let Settle::Retry(ready) = Sess::Settled(pane, 1000).run(&mut app).expect("it runs") else {
			panic!("the host was not asked");
		};
		while !ready(&app) {
			assert!(Instant::now() < deadline, "no answer");
			std::thread::sleep(Duration::from_millis(5));
		}

		client.input(native, b"\r");
		assert_eq!(ask(&mut app, pane, 1001), true);
		assert_eq!(ask(&mut app, hosts::tagged(host + 1, native), 1002), serde_json::Value::Null);
	}
}
