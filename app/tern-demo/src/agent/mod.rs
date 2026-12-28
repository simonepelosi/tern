//! The demo computer's coding agent: a script that Tern shows as a full omp
//! chat.
//!
//! It speaks the Tern Surface Protocol through [`tern_sdk::Session`] in omp's
//! nodes and roles ([`view`], [`panels`]), so the composer, tool cards,
//! approvals, subagents, needs-you notices and Live Activity are the ones a
//! real omp gets. What it answers comes from [`script`]: a prompt's words
//! pick a script ([`intent`]), and the scripts read and change the files of
//! the project they stand in ([`project`]). It says it is scripted, and never
//! pretends to be a model.

mod chat;
mod draft;
mod intent;
mod link;
mod panels;
mod project;
mod script;
#[cfg(test)]
mod tests;
mod turn;
mod view;

use tern_sdk::wire::Edit;

use crate::{Launch, Program, Tty};

/// The agent, under the name it was started by.
pub(crate) struct Agent {
	/// `omp`, or an agent this computer has no copy of.
	name: String,
	/// How long its pauses last, 1 being natural.
	pace: f64,
}

impl Agent {
	/// The agent started as `name`.
	pub(crate) fn new(name: &str) -> Self {
		Self { name: name.to_owned(), pace: 1.0 }
	}
}

impl Program for Agent {
	fn run(&mut self, tty: &Tty, launch: &Launch) -> i32 {
		match Start::read(&launch.args) {
			Start::Help => {
				tty.print(&help(&self.name));
				0
			},
			Start::Version => {
				tty.print(&format!("{} (demo agent) {}\n", self.name, env!("CARGO_PKG_VERSION")));
				0
			},
			Start::Unknown(option) => {
				tty.print(&format!(
					"{name}: the demo agent has no option {option}\nTry '{name} --help'.\n",
					name = self.name
				));
				2
			},
			Start::Chat(prompt) => chat::run(tty, launch, &self.name, self.pace, prompt),
		}
	}
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Start {
	/// The usage.
	Help,
	/// The version.
	Version,
	/// An option it does not have.
	Unknown(String),
	/// A chat, with a first prompt when one is given.
	Chat(Option<String>),
}

impl Start {
	/// Reads `args`. Options the real programs take to pick a model or a
	/// session change nothing here, so a chat still opens with them.
	fn read(args: &[String]) -> Self {
		let mut words = Vec::new();
		let mut args = args.iter();
		while let Some(arg) = args.next() {
			match arg.as_str() {
				"-h" | "--help" | "help" => return Self::Help,
				"-v" | "-V" | "--version" => return Self::Version,
				"-c" | "--continue" => {},
				"--model" | "--thinking" | "--effort" => {
					args.next();
				},
				"--" => words.extend(args.by_ref().map(String::as_str)),
				option if option.starts_with('-') && option.len() > 1 => {
					return Self::Unknown(option.to_owned());
				},
				word => words.push(word),
			}
		}
		Self::Chat((!words.is_empty()).then(|| words.join(" ")))
	}
}

/// The usage of the agent started as `name`.
fn help(name: &str) -> String {
	let stands_in = if name == "omp" {
		String::new()
	} else {
		format!("{name} is not on the demo computer; the demo agent answers in its place.\n\n")
	};
	format!(
		"{stands_in}The demo agent: a scripted stand-in for a coding agent. It works offline \
		 and\nreally changes the files of the folder it starts in.\n\nUsage:\n  {name}            \
		 Open the chat\n  {name} \"prompt\"   Open the chat and send a prompt\n  {name} --help     \
		 Show this help\n\nIn the chat, type / for commands. Connect a computer in Tern to run the \
		 real {name}.\n"
	)
}

/// What a node of the chat reports.
#[derive(Clone, Debug)]
enum Msg {
	/// Native editing changed the draft.
	Edit(Edit),
	/// Take back the last change to the draft.
	Undo,
	/// A tap in the composer.
	Compose,
	/// Send the draft.
	Submit,
	/// Send this text.
	Send(String),
	/// Stop the turn.
	Stop,
	/// Pick a model.
	Model,
	/// Set the thinking level, or step to the next.
	Effort(Option<String>),
	/// Take the waiting prompts back into the draft.
	Unqueue,
	/// Take off the attachment with this id.
	Detach(u64),
	/// List the subagents.
	Agents,
	/// Show this subagent's transcript.
	View(String),
	/// Back to the conversation.
	Back,
	/// Copy the message or reply with this id.
	Copy(u64),
	/// Go back to before message `id`, sending it again or drafting it.
	Rewind {
		/// The message.
		id:     u64,
		/// Send it again as it was.
		resend: bool,
	},
	/// The question with this key reported.
	Dialog(String, panels::Act),
	/// The open sheet reported.
	Sheet(panels::Act),
	/// The completion list reported.
	Complete(panels::Act),
}
