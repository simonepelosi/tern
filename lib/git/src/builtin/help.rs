//! `git help`, `git version`, and which commands there are.

use super::{Cx, Die, Res, out};

/// What `git --version` says after `git version`.
pub const VERSION: &str = "2.50.0.builtin";

/// The first line of git's usage.
pub const USAGE: &str = "usage: git [-C <path>] [-c <name>=<value>] <command> [<args>]\n";

/// The commands and what each does; without a word, the ones only programs
/// use.
const COMMANDS: &[(&str, &str)] = &[
	("clone", "Clone a repository into a new directory"),
	("init", "Create an empty Git repository or reinitialize an existing one"),
	("add", "Add file contents to the index"),
	("mv", "Move or rename a file, a directory, or a symlink"),
	("restore", "Restore working tree files"),
	("rm", "Remove files from the working tree and from the index"),
	("diff", "Show changes between commits, commit and working tree, etc"),
	("log", "Show commit logs"),
	("show", "Show various types of objects"),
	("status", "Show the working tree status"),
	("branch", "List, create, or delete branches"),
	("commit", "Record changes to the repository"),
	("merge", "Join two or more development histories together"),
	("reset", "Reset current HEAD to the specified state"),
	("stash", "Stash the changes in a dirty working directory away"),
	("switch", "Switch branches"),
	("checkout", "Switch branches or restore working tree files"),
	("tag", "Create, list, or delete a tag"),
	("fetch", "Download objects and refs from another repository"),
	("pull", "Fetch from and integrate with another repository or a local branch"),
	("push", "Update remote refs along with associated objects"),
	("remote", "Manage set of tracked repositories"),
	("config", "Get and set repository or global options"),
	("clean", "Remove untracked files from the working tree"),
	("reflog", "Show reflog information"),
	("shortlog", "Summarize 'git log' output"),
	("format-patch", "Prepare patches for e-mail submission"),
	("apply", "Apply a patch to files and/or to the index"),
	("help", ""),
	("version", ""),
	("cat-file", ""),
	("check-ignore", ""),
	("check-ref-format", ""),
	("diff-tree", ""),
	("for-each-ref", ""),
	("ls-files", ""),
	("ls-remote", ""),
	("ls-tree", ""),
	("merge-base", ""),
	("rev-list", ""),
	("rev-parse", ""),
	("show-ref", ""),
	("symbolic-ref", ""),
	("update-ref", ""),
	("worktree", ""),
];

/// Commands of git this one leaves out.
const MISSING: &[&str] = &[
	"am",
	"annotate",
	"archive",
	"bisect",
	"blame",
	"bundle",
	"cherry-pick",
	"describe",
	"gc",
	"grep",
	"hash-object",
	"lfs",
	"notes",
	"rebase",
	"revert",
	"sparse-checkout",
	"submodule",
	"write-tree",
];

/// Whether `name` is a command here.
pub fn known(name: &str) -> bool {
	COMMANDS.iter().any(|(known, _)| *known == name)
}

/// Why `name` is no command here.
pub fn unknown(name: &str) -> Die {
	if MISSING.contains(&name) {
		return super::fatal(format_args!(
			"'git {name}' is not available on this computer: its git is built in and leaves this \
			 command out. Nothing was changed"
		));
	}
	let mut text = format!("git: '{name}' is not a git command. See 'git --help'.\n");
	let near: Vec<&str> = COMMANDS
		.iter()
		.map(|(known, _)| *known)
		.filter(|known| distance(known, name) <= 2)
		.collect();
	if !near.is_empty() {
		text += if near.len() == 1 {
			"\nThe most similar command is\n"
		} else {
			"\nThe most similar commands are\n"
		};
		for name in near {
			text += &format!("\t{name}\n");
		}
	}
	Die { code: 1, text }
}

/// How many letters differ between two words.
fn distance(a: &str, b: &str) -> usize {
	let b: Vec<char> = b.chars().collect();
	let mut row: Vec<usize> = (0..=b.len()).collect();
	for (at, x) in a.chars().enumerate() {
		let mut corner = row[0];
		row[0] = at + 1;
		for (n, y) in b.iter().enumerate() {
			let cost = corner + usize::from(x != *y);
			corner = row[n + 1];
			row[n + 1] = cost.min(corner + 1).min(row[n] + 1);
		}
	}
	row[b.len()]
}

/// `git version`.
pub fn version(cx: &Cx<'_>) -> Res {
	out!(cx, "git version {VERSION}\n");
	Ok(())
}

/// The usage and the commands.
pub fn overview() -> String {
	let mut text = format!("{USAGE}\nThese are the commands of this computer's git:\n\n");
	for (name, does) in COMMANDS.iter().filter(|(_, does)| !does.is_empty()) {
		text += &format!("   {name:<13} {does}\n");
	}
	text += "\nIt is built in: it starts no hooks, editors or other programs, and reaches \
	         repositories\non this computer only.\n";
	text
}

/// `git help [<command>]`.
pub fn help(cx: &Cx<'_>, name: Option<&str>) -> Res {
	match name {
		None => out!(cx, "{}", overview()),
		Some(name) => match COMMANDS.iter().find(|(known, _)| *known == name) {
			Some((_, does)) => {
				let does = if does.is_empty() {
					"A command for scripts"
				} else {
					does
				};
				out!(cx, "git {name} - {does}\n");
			},
			None => return Err(unknown(name)),
		},
	}
	Ok(())
}
