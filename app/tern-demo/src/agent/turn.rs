//! What a script is made of: thinking, writing, reading and changing files,
//! running a command, asking. Each step shows as the real omp shows it and
//! ends with [`Halt`] the moment the user interrupts.

use std::{
	path::PathBuf,
	time::{Duration, Instant},
};

use serde_json::Value;

use super::{
	Msg,
	chat::{Block, Chat, Halt, epoch, ms},
	draft::Prompt,
	intent,
	panels::{Answer, Asks},
	project::Project,
	script,
	view::{self, COMMANDS, Call, Card, Stage},
};
use crate::python::Interp;

/// What is being drawn at the end of the conversation, to finish as it
/// stands when the turn stops.
pub(super) enum Live {
	/// A thought.
	Thinking {
		/// Its key in the reply.
		key:   String,
		/// What was thought so far.
		text:  String,
		/// When it began.
		since: Instant,
	},
	/// Text of the reply.
	Prose {
		/// Its key in the reply.
		key:  String,
		/// What was written so far.
		text: String,
	},
	/// A tool call.
	Tool(Card),
}

/// How a command ended.
pub(super) struct Ran {
	/// Whether it succeeded.
	pub(super) ok:     bool,
	/// What it printed.
	pub(super) output: String,
}

/// What a running Python script tells.
enum News {
	/// It printed this.
	Out(String),
	/// It ended, with this traceback when it failed.
	End(Result<(), String>),
}

impl Chat {
	/// Answers `prompt`.
	pub(super) fn turn(&mut self, prompt: Prompt) -> Result<(), Halt> {
		if let Some(command) = prompt.text.trim().strip_prefix('/')
			&& prompt.files.is_empty()
		{
			return self.command(command);
		}
		let id = self.next_id();
		let time = self.clock();
		self.count(&prompt.text);
		self.push(Block {
			id,
			key: format!("u{id}"),
			node: view::user(id, &prompt, &time),
			parts: Vec::new(),
			closed: true,
			text: prompt.text.clone(),
			prompt: Some(prompt.clone()),
		});
		if let Some(intent) = intent::read(&prompt.text) {
			self.title(intent.title());
		}
		self.changed = false;
		self.begin();
		let ended = script::answer(self, &prompt);
		self.finish(ended)
	}

	/// Closes a turn that ended with `ended`.
	fn finish(&mut self, ended: Result<(), Halt>) -> Result<(), Halt> {
		if ended == Err(Halt::Quit) {
			return ended;
		}
		let stopped = ended.is_err();
		if stopped {
			for agent in &mut self.agents {
				if agent.took.is_none() {
					agent.took = Some(ms(agent.since.elapsed()));
					agent.stopped = true;
				}
			}
			self.draw_task();
			self.settle(Stage::Cancelled);
			self.part(view::interrupted(), "");
		}
		let took = self
			.busy
			.as_ref()
			.map_or(0, |busy| ms(busy.since.elapsed()));
		let id = self.reply().id;
		self.part(view::footer(id, took), "");
		self.end(stopped);
		Ok(())
	}

	/// Runs slash command `command`.
	fn command(&mut self, command: &str) -> Result<(), Halt> {
		match command.split_whitespace().next().unwrap_or_default() {
			"help" => {
				let mut text = String::from(script::ABOUT);
				text.push_str("\n\n| Command | What it does |\n| --- | --- |\n");
				for (name, what) in COMMANDS {
					text.push_str(&format!("| `/{name}` | {what} |\n"));
				}
				self.part(view::prose("help", &text, false), &text);
				let id = self.reply().id;
				self.part(view::suggestions(&format!("offers{id}"), &script::ALL), "");
				// The next thing said opens a reply of its own.
				self.reply().closed = true;
			},
			"clear" => {
				self.clear();
				self.title("Demo agent");
			},
			"compact" => return self.compact(),
			name => self.notice(
				"warning",
				&format!("There is no command /{name}. Type / to see the ones there are."),
			),
		}
		Ok(())
	}

	/// Folds the conversation into a summary.
	fn compact(&mut self) -> Result<(), Halt> {
		let asked: Vec<String> = self
			.blocks
			.iter()
			.filter_map(|block| block.prompt.as_ref())
			.map(|prompt| {
				let line = prompt.text.split_whitespace().collect::<Vec<_>>().join(" ");
				format!("- {line}\n")
			})
			.collect();
		if asked.is_empty() {
			self.notice("info", "There is nothing to compact yet.");
			return Ok(());
		}
		let summary = format!("You asked, in this order:\n\n{}", asked.concat());
		self.begin();
		self.label("Compacting context");
		let id = self.next_id();
		let key = format!("c{id}");
		self.push(Block {
			id,
			node: view::compaction(&key, None),
			key: key.clone(),
			parts: Vec::new(),
			closed: true,
			text: summary.clone(),
			prompt: None,
		});
		let rested = self.rest(1_600);
		if rested == Err(Halt::Quit) {
			return rested;
		}
		if rested.is_ok() {
			self.forget(&summary);
			if let Some(block) = self.blocks.last_mut() {
				block.node = view::compaction(&key, Some(&summary));
			}
		} else {
			self.blocks.pop();
			self.notice("info", "Compaction stopped. The conversation is as it was.");
		}
		self.end(rested.is_err());
		Ok(())
	}

	// ------------------------------------------------------------ replies

	/// The reply being written, opened when the last block is none.
	fn reply(&mut self) -> &mut Block {
		if self.blocks.last().is_none_or(|block| block.closed) {
			let id = self.next_id();
			let key = format!("r{id}");
			self.push(Block {
				id,
				node: view::reply(&key, &[]),
				key,
				parts: Vec::new(),
				closed: false,
				text: String::new(),
				prompt: None,
			});
		}
		let last = self.blocks.len() - 1;
		&mut self.blocks[last]
	}

	/// Adds `node`, which says `text`, to the reply.
	pub(super) fn part(&mut self, node: tern_sdk::Node<Msg>, text: &str) {
		let reply = self.reply();
		reply.parts.push(node);
		reply.text.push_str(text);
		reply.node = view::reply(&reply.key, &reply.parts);
		self.touch();
	}

	/// Draws the reply's last part as `node`.
	fn redraw(&mut self, node: tern_sdk::Node<Msg>) {
		if let Some(block) = self.blocks.last_mut()
			&& let Some(part) = block.parts.last_mut()
		{
			*part = node;
			block.node = view::reply(&block.key, &block.parts);
			self.touch();
		}
	}

	/// A key for the next part of the reply.
	fn part_key(&mut self) -> String {
		let reply = self.reply();
		format!("p{}", reply.parts.len())
	}

	/// Finishes what is being drawn: as it should be, or cut short
	/// (`stage`).
	fn settle(&mut self, stage: Stage) {
		match self.live.take() {
			None => {},
			Some(Live::Thinking { key, text, since }) => {
				self.redraw(view::thought(&key, &text, ms(since.elapsed())));
			},
			Some(Live::Prose { key, text }) => {
				self.redraw(view::prose(&key, &text, false));
				if let Some(block) = self.blocks.last_mut() {
					if !block.text.is_empty() {
						block.text.push_str("\n\n");
					}
					block.text.push_str(&text);
				}
				self.count(&text);
			},
			Some(Live::Tool(mut card)) => {
				card.stage = stage;
				card.took = Some(epoch().saturating_sub(card.at));
				self.draw_tool(&card);
			},
		}
	}

	/// Thinks `text`, as much of it as the thinking level goes for.
	pub(super) fn think(&mut self, text: &str) -> Result<(), Halt> {
		let sentences = match self.depth() {
			0 => return Ok(()),
			1 => 1,
			2 => 2,
			_ => usize::MAX,
		};
		let end = text
			.match_indices(". ")
			.nth(sentences - 1)
			.map_or(text.len(), |(at, _)| at + 1);
		self.label("Thinking");
		let key = self.part_key();
		self.part(view::thinking(&key, ""), "");
		self.live = Some(Live::Thinking { key, text: String::new(), since: Instant::now() });
		self.rest(260)?;
		self.stream(&text[..end], 80)?;
		self.rest(200)?;
		self.settle(Stage::Done);
		Ok(())
	}

	/// Writes `text`, Markdown, as part of the reply.
	pub(super) fn say(&mut self, text: &str) -> Result<(), Halt> {
		self.label("Writing");
		let key = self.part_key();
		self.part(view::prose(&key, "", true), "");
		self.live = Some(Live::Prose { key, text: String::new() });
		self.stream(text, 75)?;
		self.settle(Stage::Done);
		Ok(())
	}

	/// Adds `text` to what is being drawn, a few words every `beat` ms.
	fn stream(&mut self, text: &str, beat: u64) -> Result<(), Halt> {
		const WORDS: usize = 3;
		let mut rest = text;
		while !rest.is_empty() {
			let end = rest
				.match_indices([' ', '\n'])
				.nth(WORDS - 1)
				.map_or(rest.len(), |(at, _)| at + 1);
			let (words, left) = rest.split_at(end);
			rest = left;
			let node = match &mut self.live {
				Some(Live::Thinking { key, text, .. }) => {
					text.push_str(words);
					view::thinking(key, text)
				},
				Some(Live::Prose { key, text }) => {
					text.push_str(words);
					view::prose(key, text, true)
				},
				_ => return Ok(()),
			};
			self.redraw(node);
			self.rest(beat)?;
		}
		Ok(())
	}

	// ------------------------------------------------------------ tools

	/// Draws tool call `card` where it is, or as a new block.
	fn draw_tool(&mut self, card: &Card) {
		let node = card.node();
		if let Some(block) = self
			.blocks
			.iter_mut()
			.rev()
			.find(|block| block.key == card.key)
		{
			block.node = node;
			self.touch();
			return;
		}
		let id = self.next_id();
		self.push(Block {
			id,
			key: card.key.clone(),
			node,
			parts: Vec::new(),
			closed: true,
			text: String::new(),
			prompt: None,
		});
	}

	/// Starts tool call `call`, about the file at `path` when it is.
	pub(super) fn call(&mut self, call: Call, stage: Stage, path: Option<PathBuf>) {
		let id = self.next_id();
		let card = Card {
			key: format!("tool{id}"),
			call,
			stage,
			href: path.and_then(|path| stencil_os::path::file_url(&path)),
			at: epoch(),
			took: None,
		};
		self.draw_tool(&card);
		self.live = Some(Live::Tool(card));
	}

	/// Changes the tool call under way.
	pub(super) fn change(&mut self, with: impl FnOnce(&mut Card)) {
		if let Some(Live::Tool(card)) = &mut self.live {
			with(card);
			let card = card.clone();
			self.draw_tool(&card);
		}
	}

	/// Ends the tool call under way.
	pub(super) fn done(&mut self, ok: bool) {
		self.settle(if ok { Stage::Done } else { Stage::Failed });
	}

	/// Draws the Task card's agents as they are now.
	pub(super) fn draw_task(&mut self) {
		let model = self.model_name();
		let rows: Vec<_> = self
			.agents
			.iter()
			.map(|agent| agent.face(model).row())
			.collect();
		self.change(|card| {
			if let Call::Task { agents } = &mut card.call {
				*agents = rows;
			}
		});
		self.touch();
	}

	/// Lists the project's files.
	pub(super) fn list(&mut self, project: &Project) -> Result<Vec<String>, Halt> {
		self.label("Looking around");
		self.call(
			Call::Glob { pattern: project.shown("**"), found: Vec::new() },
			Stage::Running,
			None,
		);
		self.rest(420)?;
		let files = project.files();
		let shown = files.clone();
		self.change(|card| {
			if let Call::Glob { found, .. } = &mut card.call {
				*found = shown;
			}
		});
		self.done(true);
		Ok(files)
	}

	/// Reads the project's file `path`; `None` when it is not there.
	pub(super) fn read(&mut self, project: &Project, path: &str) -> Result<Option<String>, Halt> {
		let shown = project.shown(path);
		self.label(&format!("Reading {path}"));
		self.call(
			Call::Read { path: shown, lines: 0 },
			Stage::Running,
			Some(project.root.join(path)),
		);
		self.rest(520)?;
		let text = project.read(path);
		let count = text.as_ref().map_or(0, |text| text.lines().count());
		self.change(|card| {
			if let Call::Read { lines, .. } = &mut card.call {
				*lines = count;
			}
		});
		self.done(text.is_some());
		self.count(text.as_deref().unwrap_or_default());
		Ok(text)
	}

	/// Writes `text` to the project's file `path`, shown as an edit or a new
	/// file; whether it could.
	pub(super) fn write(
		&mut self,
		project: &Project,
		path: &str,
		text: String,
	) -> Result<bool, Halt> {
		let shown = project.shown(path);
		let full = project.root.join(path);
		let old = project.read(path);
		let call = if let Some(old) = &old {
			let (diff, added, removed) = unified(old, &text);
			Call::Edit { path: shown, diff, added, removed }
		} else {
			Call::Write { path: shown, text: text.clone() }
		};
		self.label(&format!("Editing {path}"));
		self.call(call, Stage::Running, Some(full.clone()));
		self.rest(1_200)?;
		let written = full
			.parent()
			.map_or(Ok(()), std::fs::create_dir_all)
			.and_then(|()| std::fs::write(&full, &text));
		self.done(written.is_ok());
		if let Err(error) = written {
			self.say(&format!("I could not write `{path}`: {error}."))?;
			return Ok(false);
		}
		if !std::mem::replace(&mut self.changed, true) {
			self.before.clear();
		}
		if self.before.iter().all(|(path, _)| *path != full) {
			self.before.push((full, old));
		}
		self.count(&text);
		Ok(true)
	}

	/// Shows the todo list `phases`, `progress` of it done.
	pub(super) fn todos(&mut self, phases: &Value, progress: String) -> Result<(), Halt> {
		self.todo = Some(phases.clone());
		self.call(Call::Todo { phases: phases.clone(), progress }, Stage::Running, None);
		self.rest(200)?;
		self.done(true);
		Ok(())
	}

	/// Runs the project's Python script `path`, for `intent`, once the user
	/// allows it; `None` when they do not.
	pub(super) fn python(
		&mut self,
		project: &Project,
		path: &str,
		intent: &str,
	) -> Result<Option<Ran>, Halt> {
		let command = project.command(path);
		self.call(
			Call::Bash {
				command: command.clone(),
				intent:  intent.to_owned(),
				output:  String::new(),
				exit:    None,
			},
			Stage::Pending,
			None,
		);
		if !self.trusted {
			self.label("Waiting for your approval");
			let question = format!("Run `python3 {path}`?");
			let answer = self.ask(&question, Asks::Run(command))?;
			match answer {
				Answer::Allow => {},
				Answer::Always => self.trusted = true,
				_ => {
					self.settle(Stage::Cancelled);
					return Ok(None);
				},
			}
		}
		self.label(intent);
		self.change(|card| {
			card.stage = Stage::Running;
			card.at = epoch();
		});
		self.rest(350)?;
		let ran = self.interpret(project, path)?;
		self.count(&ran.output);
		self.done(ran.ok);
		Ok(Some(ran))
	}

	/// Runs script `path` on a thread of its own, so a script that never
	/// ends can still be interrupted, and shows what it prints.
	fn interpret(&mut self, project: &Project, path: &str) -> Result<Ran, Halt> {
		/// Most output kept, in bytes.
		const MOST: usize = 64_000;
		const BEAT: Duration = Duration::from_millis(15);
		let mut output = String::new();
		let mut ended = None;
		if let Some(source) = project.read(path) {
			let (tell, news) = flume::unbounded();
			let root = project.root.clone();
			let spawned = stencil_thread::Builder::new("tern-demo-python", stencil_thread::Qos::User)
				.spawn(move || {
					let out = tell.clone();
					let end = Interp::new(root).exec(&source, &mut |text| {
						let _ = out.send(News::Out(text.to_owned()));
					});
					let _ = tell.send(News::End(end.map(drop)));
				});
			if let Err(error) = spawned {
				ended = Some(Err(format!("python3: {error}")));
			}
			while ended.is_none() {
				self.pump(Some(BEAT))?;
				if self.stopping() {
					return Err(Halt::Stop);
				}
				let mut printed = false;
				while ended.is_none() {
					match news.try_recv() {
						Ok(News::Out(text)) => {
							if output.len() < MOST {
								output.push_str(&text);
								printed = true;
							}
						},
						Ok(News::End(end)) => ended = Some(end),
						Err(flume::TryRecvError::Empty) => break,
						Err(flume::TryRecvError::Disconnected) => {
							ended = Some(Err("python3: the script stopped".to_owned()));
						},
					}
				}
				if printed {
					self.print(&output, None);
				}
			}
		} else {
			ended = Some(Err(format!("python3: can't open file '{path}': No such file or directory")));
		}
		let ok = match ended {
			Some(Err(traceback)) => {
				output.push_str(&traceback);
				false
			},
			_ => true,
		};
		self.print(&output, Some(i32::from(!ok)));
		Ok(Ran { ok, output })
	}

	/// Shows `printed` as the output of the command under way, and how it
	/// ended.
	fn print(&mut self, printed: &str, ended: Option<i32>) {
		self.change(|card| {
			if let Call::Bash { output, exit, .. } = &mut card.call {
				printed.clone_into(output);
				*exit = ended;
			}
		});
	}
}

/// The unified diff from `old` to `new`, and the lines it adds and removes.
fn unified(old: &str, new: &str) -> (String, usize, usize) {
	let (mut text, mut added, mut removed) = (String::new(), 0, 0);
	for hunk in stencil_diff::structured_patch_hunks(old, new, Some(3)) {
		if !text.is_empty() {
			text.push('\n');
		}
		text.push_str(&format!(
			"@@ -{},{} +{},{} @@",
			hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
		));
		for line in hunk.lines {
			added += usize::from(line.starts_with('+'));
			removed += usize::from(line.starts_with('-'));
			text.push('\n');
			text.push_str(&line);
		}
	}
	(text, added, removed)
}
