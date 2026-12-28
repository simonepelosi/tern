//! What Tab puts in: commands, files, variables.

use std::fs;

use super::{commands, state::State};

/// Something that could stand at the cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Choice {
	/// The word, quoted as the line needs it.
	pub(super) text:  String,
	/// What follows it when nothing else fits: a blank, a closing quote.
	pub(super) end:   String,
	/// How it is listed.
	pub(super) label: String,
}

/// What could stand at the cursor.
#[derive(Debug, Default)]
pub(super) struct Choices {
	/// The byte where the word they replace starts.
	pub(super) start: usize,
	/// Them, sorted.
	pub(super) items: Vec<Choice>,
}

/// Git commands offered after `git`.
const GIT: &[&str] = &[
	"add",
	"bisect",
	"blame",
	"branch",
	"checkout",
	"cherry-pick",
	"clean",
	"commit",
	"config",
	"diff",
	"grep",
	"init",
	"log",
	"merge",
	"mv",
	"rebase",
	"reflog",
	"remote",
	"reset",
	"restore",
	"revert",
	"rm",
	"show",
	"stash",
	"status",
	"switch",
	"tag",
	"worktree",
];

/// The word at the cursor and what comes before it.
struct Word {
	/// The byte where it starts.
	start:  usize,
	/// It without its quotes.
	text:   String,
	/// The quote it stands in.
	quote:  Option<char>,
	/// The words of the command before it.
	before: Vec<String>,
}

/// Finds the word that ends `line`.
fn last_word(line: &str) -> Word {
	let mut word = Word { start: 0, text: String::new(), quote: None, before: Vec::new() };
	let mut open = false;
	let mut chars = line.char_indices();
	while let Some((at, c)) = chars.next() {
		match (word.quote, c) {
			(Some(quote), c) if c == quote => word.quote = None,
			(Some('\''), c) => word.text.push(c),
			(_, '\\') => {
				open = true;
				word.text.extend(chars.next().map(|(_, c)| c));
			},
			(Some(_), c) => word.text.push(c),
			(None, '\'' | '"') => {
				open = true;
				word.quote = Some(c);
			},
			(None, c) if c.is_whitespace() || ";|&()<>`".contains(c) => {
				if open {
					word.before.push(std::mem::take(&mut word.text));
				}
				open = false;
				if ";|&(\n`".contains(c) {
					word.before.clear();
				} else if "<>".contains(c) {
					// A file name follows, whatever comes before.
					word.before.push(c.to_string());
				}
				word.start = at + c.len_utf8();
			},
			(None, c) => {
				open = true;
				word.text.push(c);
			},
		}
	}
	// `NAME=value` before a command is not the command.
	let sets = word.before.iter().take_while(|word| {
		word
			.split_once('=')
			.is_some_and(|(name, _)| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
	});
	let sets = sets.count();
	word.before.drain(..sets);
	word
}

/// `text` with a backslash before what the shell would read as its own.
fn escaped(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	for c in text.chars() {
		if c.is_whitespace() || "'\"\\$`*?[](){}<>|&;#!~".contains(c) {
			out.push('\\');
		}
		out.push(c);
	}
	out
}

/// What could stand at byte `at` of `line`.
pub(super) fn complete(state: &State, line: &str, at: usize) -> Choices {
	let word = last_word(&line[..at]);
	let plain = |names: Vec<String>| Choices {
		start: word.start,
		items: names
			.into_iter()
			.map(|name| Choice { text: name.clone(), end: " ".to_owned(), label: name })
			.collect(),
	};
	if let Some(name) = word.text.strip_prefix('$')
		&& word.quote.is_none()
	{
		return plain(
			state
				.names()
				.filter(|known| known.starts_with(name))
				.map(|known| format!("${known}"))
				.collect(),
		);
	}
	let is_path = word.text.contains('/') || word.text.starts_with('~');
	let command = word.before.first().map(String::as_str);
	let named = match command {
		None if !is_path => Some(command_names(state)),
		Some("man" | "help" | "which" | "type") => Some(command_names(state)),
		Some("git") if word.before.len() == 1 => {
			Some(GIT.iter().map(|&name| name.to_owned()).collect())
		},
		_ => None,
	};
	if let Some(names) = named {
		let mut names: Vec<String> = names
			.into_iter()
			.filter(|name| name.starts_with(&word.text))
			.collect();
		names.sort_unstable();
		names.dedup();
		return plain(names);
	}
	let only_dirs = matches!(command, Some("cd" | "rmdir" | "tree"));
	Choices { start: word.start, items: files(state, &word, only_dirs) }
}

/// Every command there is.
fn command_names(state: &State) -> Vec<String> {
	commands::all()
		.iter()
		.flat_map(|group| group.commands)
		.map(|command| command.name)
		.chain(commands::PROGRAMS.iter().map(|(name, _)| *name))
		.chain(state.aliases.keys().map(String::as_str))
		.map(ToOwned::to_owned)
		.collect()
}

/// The files whose names go on from `word`.
fn files(state: &State, word: &Word, only_dirs: bool) -> Vec<Choice> {
	if word.text == "~" {
		return vec![Choice { text: "~/".to_owned(), end: String::new(), label: "~/".to_owned() }];
	}
	let split = word.text.rfind('/').map_or(0, |at| at + 1);
	let (dir, leaf) = word.text.split_at(split);
	let real = match dir.strip_prefix("~/") {
		Some(rest) => state.vfs.resolve(state.vfs.home(), &format!("./{rest}")),
		None if dir.is_empty() => Ok(state.cwd.clone()),
		None => state.vfs.resolve(&state.cwd, dir),
	};
	let Ok(entries) = real.and_then(fs::read_dir) else {
		return Vec::new();
	};
	let mut names: Vec<(String, bool)> = entries
		.flatten()
		.map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path().is_dir()))
		.filter(|(name, is_dir)| {
			(!name.starts_with('.') || leaf.starts_with('.')) && (*is_dir || !only_dirs)
		})
		.collect();
	if names.iter().any(|(name, _)| name.starts_with(leaf)) {
		names.retain(|(name, _)| name.starts_with(leaf));
	} else {
		// A phone's keyboard starts sentences with a capital.
		let lower = leaf.to_lowercase();
		names.retain(|(name, _)| name.to_lowercase().starts_with(&lower));
	}
	names.sort_unstable();
	names
		.into_iter()
		.map(|(name, is_dir)| {
			let slash = if is_dir { "/" } else { "" };
			let text = match word.quote {
				Some(quote) => format!("{quote}{dir}{name}{slash}"),
				None => match dir.strip_prefix('~') {
					Some(rest) => format!("~{}{}{slash}", escaped(rest), escaped(&name)),
					None => format!("{}{}{slash}", escaped(dir), escaped(&name)),
				},
			};
			let end = match word.quote {
				_ if is_dir => String::new(),
				Some(quote) => format!("{quote} "),
				None => " ".to_owned(),
			};
			Choice { text, end, label: format!("{name}{slash}") }
		})
		.collect()
}
