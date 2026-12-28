//! Configuration files: reading them in git's order, editing them in place,
//! and `git config`.

use std::{
	io::Write as _,
	path::{Path, PathBuf},
};

use super::{
	Cx, Die, OrDie as _, Res,
	args::{Arg, Args},
	error, fatal,
	git::Git,
	out, quiet,
};

/// How deep `include.path` may nest.
const MAX_INCLUDES: usize = 10;

/// One variable of a file.
#[derive(Clone, Debug)]
struct Entry {
	/// `section`, or `section.subsection`; the section in lower case.
	section: String,
	/// The variable, in lower case.
	key:     String,
	/// Its value; `None` for a bare key (true).
	value:   Option<String>,
	/// The lines of the file it takes.
	lines:   std::ops::Range<usize>,
}

impl Entry {
	/// `section.subsection.key`.
	fn name(&self) -> String {
		format!("{}.{}", self.section, self.key)
	}
}

/// A parsed file.
#[derive(Clone, Debug, Default)]
struct File {
	/// Its lines, newlines kept.
	lines:   Vec<String>,
	entries: Vec<Entry>,
	/// Section headers: the line, and the section.
	headers: Vec<(usize, String)>,
}

/// `value` as a git boolean.
pub fn is_true(value: &str) -> bool {
	matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "on")
		|| value.trim().parse::<i64>().is_ok_and(|n| n != 0)
}

/// `key` with its section and variable in lower case.
///
/// # Errors
/// A key without a section or a variable, or with characters git refuses.
pub fn normal(key: &str) -> Res<String> {
	let (Some(first), Some(last)) = (key.find('.'), key.rfind('.')) else {
		return Err(Die { code: 1, text: format!("error: key does not contain a section: {key}\n") });
	};
	let (section, name) = (&key[..first], &key[last + 1..]);
	if name.is_empty() {
		return Err(Die {
			code: 1,
			text: format!("error: key does not contain variable name: {key}\n"),
		});
	}
	let word = |text: &str| text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
	if !word(section) || !word(name) || !name.as_bytes()[0].is_ascii_alphabetic() {
		return Err(Die { code: 1, text: format!("error: invalid key: {key}\n") });
	}
	if key.contains('\n') {
		return Err(Die { code: 1, text: format!("error: invalid key (newline): {key}\n") });
	}
	Ok(format!(
		"{}{}{}",
		section.to_ascii_lowercase(),
		&key[first..=last],
		name.to_ascii_lowercase()
	))
}

/// The section a header line opens, with the rest of the line.
fn header(line: &str) -> Option<(String, &str)> {
	let inner = line.trim_start().strip_prefix('[')?;
	let end = inner.find([']', '"'])?;
	if inner.as_bytes()[end] == b']' {
		// `[branch.main]`: the old spelling, all in lower case.
		return Some((inner[..end].trim().to_ascii_lowercase(), &inner[end + 1..]));
	}
	let mut sub = String::new();
	let mut chars = inner[end + 1..].char_indices();
	while let Some((at, c)) = chars.next() {
		match c {
			'"' => {
				let rest = inner[end + 1 + at + 1..].trim_start().strip_prefix(']')?;
				return Some((format!("{}.{sub}", inner[..end].trim().to_ascii_lowercase()), rest));
			},
			'\\' => sub.push(chars.next()?.1),
			c => sub.push(c),
		}
	}
	None
}

impl File {
	/// Parses `text`; `Err` holds the 1-based line git would complain of.
	fn parse(text: &str) -> Result<Self, usize> {
		let lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
		let mut file = Self { lines, ..Self::default() };
		let mut section: Option<String> = None;
		let mut at = 0;
		while at < file.lines.len() {
			let start = at;
			let mut rest = file.lines[at]
				.trim_end_matches(['\n', '\r'])
				.trim_start()
				.to_owned();
			at += 1;
			if rest.starts_with('[') {
				let (name, after) = header(&rest).ok_or(at)?;
				file.headers.push((start, name.clone()));
				section = Some(name);
				rest = after.trim_start().to_owned();
			}
			if rest.is_empty() || rest.starts_with(['#', ';']) {
				continue;
			}
			let end = rest
				.find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
				.unwrap_or(rest.len());
			let key = rest[..end].to_ascii_lowercase();
			let after = rest[end..].trim_start();
			if key.is_empty() || section.is_none() {
				return Err(at);
			}
			let value = if let Some(raw) = after.strip_prefix('=') {
				let mut raw = raw.to_owned();
				loop {
					match unquote(&raw).ok_or(at)? {
						Raw::Whole(value) => break Some(value),
						Raw::More(head) => {
							let next = file.lines.get(at).ok_or(at)?;
							raw = head + next.trim_end_matches(['\n', '\r']);
							at += 1;
						},
					}
				}
			} else if after.is_empty() || after.starts_with(['#', ';']) {
				None
			} else {
				return Err(at);
			};
			file.entries.push(Entry {
				section: section.clone().unwrap_or_default(),
				key,
				value,
				lines: start..at,
			});
		}
		Ok(file)
	}

	/// Reads the file at `path`; a missing one is empty.
	fn read(path: &Path) -> Res<Self> {
		let text = match std::fs::read(path) {
			Ok(bytes) => String::from_utf8_lossy_owned(bytes),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
			Err(error) => {
				return Err(fatal(format_args!("unable to access '{}': {error}", path.display())));
			},
		};
		Self::parse(&text)
			.map_err(|line| fatal(format_args!("bad config line {line} in file {}", path.display())))
	}

	/// Writes the lines back to `path`, whole or not at all.
	fn write(&self, path: &Path) -> Res {
		if let Some(dir) = path.parent() {
			std::fs::create_dir_all(dir).die()?;
		}
		let mut lock = gix::lock::File::acquire_to_update_resource(
			path,
			gix::lock::acquire::Fail::Immediately,
			None,
			0,
		)
		.map_err(|_| Die {
			code: 255,
			text: format!("error: could not lock config file {}: File exists\n", path.display()),
		})?;
		lock.write_all(self.lines.concat().as_bytes()).die()?;
		lock.commit().map_err(|error| fatal(error.error))?;
		Ok(())
	}

	/// Sets `section`.`key`: the entry `replace` (an index), else after the
	/// section's last line, else in a new section at the end.
	fn set(&mut self, section: &str, key: &str, value: &str, replace: Option<usize>) {
		let line = format!("\t{key} = {}\n", quote(value));
		if let Some(entry) = replace.map(|at| self.entries[at].clone()) {
			// A header may share the entry's line.
			let head = header(&self.lines[entry.lines.start]).map(|(_, rest)| {
				let first = &self.lines[entry.lines.start];
				format!("{}\n", &first[..first.len() - rest.len()])
			});
			self
				.lines
				.splice(entry.lines, head.into_iter().chain([line]));
		} else if let Some(end) = self.section_end(section) {
			if let Some(last) = self.lines[..end].last_mut()
				&& !last.ends_with('\n')
			{
				last.push('\n');
			}
			self.lines.insert(end, line);
		} else {
			if let Some(last) = self.lines.last_mut()
				&& !last.ends_with('\n')
			{
				last.push('\n');
			}
			self.lines.push(section_line(section));
			self.lines.push(line);
		}
		self.reparse();
	}

	/// The line after the last one that belongs to `section`'s last block:
	/// its last entry's, else its header's.
	fn section_end(&self, section: &str) -> Option<usize> {
		let (at, _) = self
			.headers
			.iter()
			.rev()
			.find(|(_, name)| name == section)?;
		let next = self
			.headers
			.iter()
			.map(|(line, _)| *line)
			.find(|line| line > at)
			.unwrap_or(self.lines.len());
		Some(
			self
				.entries
				.iter()
				.filter(|entry| entry.lines.start >= *at && entry.lines.start < next)
				.map(|entry| entry.lines.end)
				.max()
				.unwrap_or(at + 1),
		)
	}

	/// Drops the entry at `at`, and its section's header once nothing else
	/// stands under it.
	fn unset(&mut self, at: usize) {
		let entry = self.entries[at].clone();
		let shared = header(&self.lines[entry.lines.start]).map(|(_, rest)| {
			let first = &self.lines[entry.lines.start];
			format!("{}\n", &first[..first.len() - rest.len()])
		});
		self.lines.splice(entry.lines.clone(), shared);
		self.reparse();
		let Some(at) = self
			.headers
			.iter()
			.rposition(|(line, name)| *name == entry.section && *line <= entry.lines.start)
		else {
			return;
		};
		let start = self.headers[at].0;
		let end = self
			.headers
			.get(at + 1)
			.map_or(self.lines.len(), |(line, _)| *line);
		if self.lines[start + 1..end]
			.iter()
			.all(|line| line.trim().is_empty())
		{
			self.lines.drain(start..end);
			self.reparse();
		}
	}

	/// Drops every block of `section`; whether there was one.
	fn remove_section(&mut self, section: &str) -> bool {
		let mut found = false;
		while let Some(at) = self.headers.iter().position(|(_, name)| name == section) {
			let start = self.headers[at].0;
			let end = self
				.headers
				.get(at + 1)
				.map_or(self.lines.len(), |(line, _)| *line);
			self.lines.drain(start..end);
			self.reparse();
			found = true;
		}
		found
	}

	/// Renames every block of section `from`; whether there was one.
	fn rename_section(&mut self, from: &str, to: &str) -> bool {
		let at: Vec<usize> = self
			.headers
			.iter()
			.filter(|(_, name)| name == from)
			.map(|(line, _)| *line)
			.collect();
		for &line in &at {
			self.lines[line] = section_line(to);
		}
		self.reparse();
		!at.is_empty()
	}

	/// Reads the edited lines again.
	fn reparse(&mut self) {
		// Only whole, valid lines were put in.
		if let Ok(file) = Self::parse(&self.lines.concat()) {
			*self = file;
		}
	}
}

/// `[section "subsection"]` and its newline.
fn section_line(section: &str) -> String {
	match section.split_once('.') {
		Some((name, sub)) => {
			format!("[{name} \"{}\"]\n", sub.replace('\\', "\\\\").replace('"', "\\\""))
		},
		None => format!("[{section}]\n"),
	}
}

/// What a raw value reads as.
enum Raw {
	/// The value.
	Whole(String),
	/// It goes on on the next line; what came before, still raw.
	More(String),
}

/// Reads a raw value (everything after `=`): quotes, escapes, comments and
/// blanks around it; `None` when it is not one.
fn unquote(raw: &str) -> Option<Raw> {
	let raw = raw.trim_start();
	let mut value = String::new();
	let mut keep = 0;
	let mut quoted = false;
	let mut chars = raw.char_indices();
	while let Some((at, c)) = chars.next() {
		match c {
			'"' => {
				quoted = !quoted;
				keep = value.len();
			},
			'\\' => {
				match chars.next() {
					None => return Some(Raw::More(raw[..at].to_owned())),
					Some((_, 'n')) => value.push('\n'),
					Some((_, 't')) => value.push('\t'),
					Some((_, 'b')) => value.push('\x08'),
					Some((_, c @ ('"' | '\\'))) => value.push(c),
					Some(_) => return None,
				}
				keep = value.len();
			},
			'#' | ';' if !quoted => break,
			c if !quoted && c.is_ascii_whitespace() => value.push(c),
			c => {
				value.push(c);
				keep = value.len();
			},
		}
	}
	if quoted {
		return None;
	}
	value.truncate(keep);
	Some(Raw::Whole(value))
}

/// `value` as a file spells it.
fn quote(value: &str) -> String {
	let plain =
		!value.starts_with(' ') && !value.ends_with(' ') && !value.contains(['#', ';', '\r']);
	let mut text = String::with_capacity(value.len() + 2);
	for c in value.chars() {
		match c {
			'\n' => text.push_str("\\n"),
			'\t' => text.push_str("\\t"),
			'"' => text.push_str("\\\""),
			'\\' => text.push_str("\\\\"),
			c => text.push(c),
		}
	}
	if plain { text } else { format!("\"{text}\"") }
}

/// Where a value came from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Scope {
	Global,
	Local,
	Command,
	File,
}

impl Scope {
	const fn name(&self) -> &'static str {
		match self {
			Self::Global => "global",
			Self::Local => "local",
			Self::Command | Self::File => "command",
		}
	}
}

/// A variable as looked up.
#[derive(Clone, Debug)]
struct Var {
	scope: Scope,
	/// The file it stands in (none for `-c`).
	path:  Option<PathBuf>,
	name:  String,
	value: Option<String>,
}

/// Every variable in effect, the ones that win last.
#[derive(Clone, Debug, Default)]
pub struct Config {
	vars: Vec<Var>,
}

/// The user's file: `.gitconfig` in the home directory.
fn global_path(cx: &Cx<'_>) -> Option<PathBuf> {
	cx.var("GIT_CONFIG_GLOBAL")
		.map(PathBuf::from)
		.or_else(|| Some(cx.home()?.join(".gitconfig")))
}

impl Config {
	/// The global configuration and the command's own.
	pub fn global(cx: &Cx<'_>) -> Res<Self> {
		Self::load(cx, None)
	}

	/// The configuration of the repository whose common directory is
	/// `common`, over the global one.
	pub fn load(cx: &Cx<'_>, common: Option<&Path>) -> Res<Self> {
		let mut config = Self::default();
		if let Some(path) = global_path(cx) {
			config.add(cx, Scope::Global, &path, 0)?;
		}
		if let Some(common) = common {
			config.add(cx, Scope::Local, &common.join("config"), 0)?;
		}
		config.vars.extend(cx.set.iter().map(|(name, value)| Var {
			scope: Scope::Command,
			path:  None,
			name:  name.clone(),
			value: value.clone(),
		}));
		Ok(config)
	}

	/// Adds the variables of the file at `path` and those it includes.
	fn add(&mut self, cx: &Cx<'_>, scope: Scope, path: &Path, depth: usize) -> Res {
		for entry in File::read(path)?.entries {
			let include = entry.name() == "include.path";
			let value = entry.value.clone();
			self.vars.push(Var {
				scope: scope.clone(),
				path:  Some(path.to_path_buf()),
				name:  entry.name(),
				value: entry.value,
			});
			if let Some(value) = value.filter(|_| include) {
				if depth == MAX_INCLUDES {
					return Err(fatal(format_args!(
						"exceeded maximum include depth ({MAX_INCLUDES}) while \
						 including\n\t{value}\nfrom\n\t{}\nThis might be due to circular includes.",
						path.display()
					)));
				}
				let to = match value.strip_prefix("~/").zip(cx.home()) {
					Some((rest, home)) => home.join(rest),
					None => path.parent().unwrap_or(Path::new("")).join(&value),
				};
				self.add(cx, scope.clone(), &to, depth + 1)?;
			}
		}
		Ok(())
	}

	/// The value of `name` (as [`normal`] spells it) that wins; a bare key's
	/// is `true`.
	pub fn get(&self, name: &str) -> Option<&str> {
		self
			.vars
			.iter()
			.rev()
			.find(|var| var.name == name)
			.map(|var| var.value.as_deref().unwrap_or("true"))
	}

	/// Every value of `name`, in order.
	pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
		self
			.vars
			.iter()
			.filter(move |var| var.name == name)
			.map(|var| var.value.as_deref().unwrap_or("true"))
	}

	/// `name` as a boolean, `default` when unset.
	pub fn bool(&self, name: &str, default: bool) -> bool {
		self.get(name).map_or(default, is_true)
	}

	/// The names under `prefix` that are set, without it.
	pub fn below<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a str> {
		self
			.vars
			.iter()
			.filter_map(move |var| var.name.strip_prefix(prefix))
	}

	/// The subsections of `section` holding `key`, in file order, once each:
	/// the remotes, for `remote` and `url`.
	pub fn subsections(&self, section: &str, key: &str) -> Vec<&str> {
		let mut names: Vec<&str> = Vec::new();
		for var in &self.vars {
			if let Some(name) = var
				.name
				.strip_prefix(section)
				.and_then(|rest| rest.strip_prefix('.'))
				.and_then(|rest| rest.strip_suffix(key))
				.and_then(|rest| rest.strip_suffix('.'))
				&& !names.contains(&name)
			{
				names.push(name);
			}
		}
		names
	}

	/// The variables gitoxide does not read itself: everything but the
	/// repository's own file, where that file does not set it.
	pub fn beyond_local(&self) -> Vec<String> {
		let local = |name: &str| {
			self
				.vars
				.iter()
				.any(|var| var.scope == Scope::Local && var.name == name)
		};
		self
			.vars
			.iter()
			.filter(|var| match var.scope {
				Scope::Global => !local(&var.name),
				Scope::Command => true,
				Scope::Local | Scope::File => false,
			})
			.map(|var| format!("{}={}", var.name, var.value.as_deref().unwrap_or("true")))
			.collect()
	}
}

/// Edits the repository's own file: `None` unsets every value of `name`.
pub fn set_local(git: &Git<'_>, name: &str, value: Option<&str>) -> Res {
	let path = git.common.join("config");
	let mut file = File::read(&path)?;
	let (section, key) = name.rsplit_once('.').unwrap_or(("", name));
	let last = |file: &File| {
		file
			.entries
			.iter()
			.rposition(|entry| entry.section == section && entry.key == key)
	};
	match value {
		Some(value) => {
			let at = last(&file);
			file.set(section, key, value, at);
		},
		None => {
			while let Some(at) = last(&file) {
				file.unset(at);
			}
		},
	}
	file.write(&path)
}

/// Renames (`to`) or drops section `from` of the repository's own file.
pub fn move_section(git: &Git<'_>, from: &str, to: Option<&str>) -> Res<bool> {
	let path = git.common.join("config");
	let mut file = File::read(&path)?;
	let found = match to {
		Some(to) => file.rename_section(from, to),
		None => file.remove_section(from),
	};
	if found {
		file.write(&path)?;
	}
	Ok(found)
}

/// What `git config` was asked to do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Do {
	Get,
	GetAll,
	Regexp,
	List,
	Set,
	Add,
	ReplaceAll,
	Unset,
	UnsetAll,
	RemoveSection,
	RenameSection,
}

/// `git config`.
#[expect(clippy::too_many_lines, reason = "one command, option by option")]
pub fn command(cx: &Cx<'_>, args: &mut Args<'_>) -> Res {
	let mut what: Option<Do> = None;
	let mut scope: Option<Scope> = None;
	let mut file: Option<PathBuf> = None;
	let (mut nul, mut names, mut origin, mut show_scope) = (false, false, false, false);
	let mut kind: Option<&str> = None;
	let mut default: Option<&str> = None;
	let mut values: Vec<&str> = Vec::new();
	let mut first = true;
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("global") => scope = Some(Scope::Global),
			Arg::Long("local" | "worktree") => scope = Some(Scope::Local),
			Arg::Long("system") => {
				return Err(fatal("this git has no system configuration"));
			},
			Arg::Long("file") | Arg::Short('f') => {
				file = Some(cx.path(args.value()?));
				scope = Some(Scope::File);
			},
			Arg::Long("get") => what = Some(Do::Get),
			Arg::Long("get-all") | Arg::Long("all") if what != Some(Do::Unset) => {
				what = Some(Do::GetAll);
			},
			Arg::Long("all") => what = Some(Do::UnsetAll),
			Arg::Long("get-regexp" | "regexp") => what = Some(Do::Regexp),
			Arg::Long("list") | Arg::Short('l') => what = Some(Do::List),
			Arg::Long("add" | "append") => what = Some(Do::Add),
			Arg::Long("replace-all") => what = Some(Do::ReplaceAll),
			Arg::Long("unset") => what = Some(Do::Unset),
			Arg::Long("unset-all") => what = Some(Do::UnsetAll),
			Arg::Long("remove-section") => what = Some(Do::RemoveSection),
			Arg::Long("rename-section") => what = Some(Do::RenameSection),
			Arg::Long("null") | Arg::Short('z') => nul = true,
			Arg::Long("name-only") => names = true,
			Arg::Long("show-origin") => origin = true,
			Arg::Long("show-scope") => show_scope = true,
			Arg::Long("includes" | "no-includes") => {},
			Arg::Long("bool") => kind = Some("bool"),
			Arg::Long("int") => kind = Some("int"),
			Arg::Long("bool-or-int") => kind = Some("bool-or-int"),
			Arg::Long("path") => kind = Some("path"),
			Arg::Long("type") => kind = Some(args.value()?),
			Arg::Long("default") => default = Some(args.value()?),
			Arg::Long("edit") | Arg::Short('e') => {
				return Err(args.refused("this git starts no editor; use git config <name> <value>"));
			},
			Arg::Long(_) | Arg::Short(_) => return Err(args.unknown()),
			Arg::Value(word) if first && what.is_none() => {
				first = false;
				match word {
					"list" => what = Some(Do::List),
					"get" => what = Some(Do::Get),
					"set" => what = Some(Do::Set),
					"unset" => what = Some(Do::Unset),
					"remove-section" => what = Some(Do::RemoveSection),
					"rename-section" => what = Some(Do::RenameSection),
					"edit" => return Err(fatal("this git starts no editor")),
					word => values.push(word),
				}
			},
			Arg::Value(value) => values.push(value),
			Arg::Dashes => first = false,
		}
	}
	let what = what.unwrap_or(match values.len() {
		0 => {
			return Err(Die {
				code: 129,
				text: String::from("usage: git config [<options>] <name> [<value>]\n"),
			});
		},
		1 => Do::Get,
		_ => Do::Set,
	});
	let found = Git::find(cx);
	let path = |scope: Option<&Scope>| -> Res<PathBuf> {
		match scope {
			Some(Scope::Global) => global_path(cx).ok_or_else(|| fatal("$HOME not set")),
			Some(Scope::File) => Ok(file.clone().unwrap_or_default()),
			_ => match &found {
				Ok(found) => Ok(found.common.join("config")),
				Err(_) if scope.is_some() => {
					Err(fatal("--local can only be used inside a git repository"))
				},
				Err(_) => Err(fatal("not in a git directory")),
			},
		}
	};
	let operand = |at: usize| -> Res<&str> {
		values
			.get(at)
			.copied()
			.ok_or_else(|| Die { code: 129, text: String::from("error: wrong number of arguments\n") })
	};
	match what {
		Do::Get | Do::GetAll | Do::Regexp | Do::List => {
			let config = match &scope {
				None => Config::load(cx, found.as_ref().ok().map(|found| found.common.as_path()))?,
				Some(only) => {
					let path = path(Some(only))?;
					if *only == Scope::File && !path.exists() {
						return Err(if what == Do::List {
							fatal(format_args!(
								"unable to read config file '{}': No such file or directory",
								path.display()
							))
						} else {
							quiet(1)
						});
					}
					let mut config = Config::default();
					config.add(cx, only.clone(), &path, 0)?;
					config
				},
			};
			let vars: Vec<&Var> = match what {
				Do::List => config.vars.iter().collect(),
				Do::Regexp => {
					let pattern = regex::Regex::new(operand(0)?).map_err(|_| Die {
						code: 6,
						text: format!("error: invalid key pattern: {}\n", values[0]),
					})?;
					let value = values
						.get(1)
						.map(|value| regex::Regex::new(value))
						.transpose()
						.die()?;
					config
						.vars
						.iter()
						.filter(|var| pattern.is_match(&var.name))
						.filter(|var| {
							value.as_ref().is_none_or(|value| {
								value.is_match(var.value.as_deref().unwrap_or_default())
							})
						})
						.collect()
				},
				_ => {
					let name = normal(operand(0)?)?;
					let mut vars: Vec<&Var> =
						config.vars.iter().filter(|var| var.name == name).collect();
					if what == Do::Get && vars.len() > 1 {
						vars.drain(..vars.len() - 1);
					}
					vars
				},
			};
			if vars.is_empty() {
				if let (Do::Get, Some(default)) = (what, default) {
					out!(cx, "{}{}", typed(cx, kind, default)?, if nul { '\0' } else { '\n' });
					return Ok(());
				}
				return if what == Do::List {
					Ok(())
				} else {
					Err(quiet(1))
				};
			}
			for var in vars {
				let keyed = matches!(what, Do::List | Do::Regexp);
				if show_scope {
					out!(cx, "{}{}", var.scope.name(), if nul { '\0' } else { '\t' });
				}
				if origin {
					let from = var.path.as_ref().map_or_else(
						|| String::from("command line:"),
						|path| format!("file:{}", shown(cx, path)),
					);
					out!(cx, "{from}{}", if nul { '\0' } else { '\t' });
				}
				let value = match &var.value {
					Some(value) => Some(typed(cx, kind, value)?),
					None if kind.is_some() => Some(String::from("true")),
					None => None,
				};
				if keyed {
					out!(cx, "{}", var.name);
					if let Some(value) = value.filter(|_| !names) {
						let between = match (what, nul) {
							(_, true) => '\n',
							(Do::List, false) => '=',
							(..) => ' ',
						};
						out!(cx, "{between}{value}");
					}
				} else if names {
					out!(cx, "{}", var.name);
				} else {
					out!(cx, "{}", value.unwrap_or_default());
				}
				out!(cx, "{}", if nul { '\0' } else { '\n' });
			}
			Ok(())
		},
		Do::RemoveSection | Do::RenameSection => {
			let path = path(scope.as_ref())?;
			let mut file = File::read(&path)?;
			let from = section_name(operand(0)?);
			let found = if what == Do::RenameSection {
				file.rename_section(&from, &section_name(operand(1)?))
			} else {
				file.remove_section(&from)
			};
			if !found {
				return Err(fatal(format_args!("no such section: {}", values[0])));
			}
			file.write(&path)
		},
		_ => {
			let name = normal(operand(0)?)?;
			let (section, key) = name.rsplit_once('.').unwrap_or(("", &name));
			let path = path(scope.as_ref())?;
			let mut file = File::read(&path)?;
			let at: Vec<usize> = file
				.entries
				.iter()
				.enumerate()
				.filter(|(_, entry)| entry.section == section && entry.key == key)
				.map(|(at, _)| at)
				.collect();
			match what {
				Do::Unset | Do::UnsetAll => {
					if at.is_empty() {
						return Err(quiet(5));
					}
					if at.len() > 1 && what == Do::Unset {
						return Err(Die {
							code: 5,
							text: format!("warning: {name} has multiple values\n"),
						});
					}
					for &at in at.iter().rev() {
						file.unset(at);
					}
				},
				_ => {
					let value = typed(cx, kind, operand(1)?)?;
					match what {
						Do::Set if at.len() > 1 => {
							return Err(Die {
								code: 5,
								text: format!(
									"warning: {name} has multiple values\nerror: cannot overwrite multiple \
									 values with a single value\n       Use a regexp, --add or \
									 --replace-all to change {}.\n",
									values[0]
								),
							});
						},
						Do::ReplaceAll => {
							for &at in at.iter().skip(1).rev() {
								file.unset(at);
							}
						},
						_ => {},
					}
					let replace = if what == Do::Add {
						None
					} else {
						at.first().copied()
					};
					file.set(section, key, &value, replace);
				},
			}
			file.write(&path)
		},
	}
}

/// A section named on the command line, its first word in lower case.
fn section_name(name: &str) -> String {
	match name.split_once('.') {
		Some((section, sub)) => format!("{}.{sub}", section.to_ascii_lowercase()),
		None => name.to_ascii_lowercase(),
	}
}

/// `path` as git names a configuration file: relative to the directory it
/// runs in when it is below it.
fn shown(cx: &Cx<'_>, path: &Path) -> String {
	path
		.strip_prefix(&cx.cwd)
		.unwrap_or(path)
		.display()
		.to_string()
}

/// `value` as `--type=<kind>` prints it.
fn typed(cx: &Cx<'_>, kind: Option<&str>, value: &str) -> Res<String> {
	let int = |value: &str| -> Option<i64> {
		let (digits, unit) = match value.char_indices().last()? {
			(at, 'k' | 'K') => (&value[..at], 1 << 10),
			(at, 'm' | 'M') => (&value[..at], 1 << 20),
			(at, 'g' | 'G') => (&value[..at], 1 << 30),
			_ => (value, 1),
		};
		digits.parse::<i64>().ok()?.checked_mul(unit)
	};
	let bad = |what: &str| fatal(format_args!("bad {what} config value '{value}'"));
	let flag = |value: &str| match value.to_ascii_lowercase().as_str() {
		"true" | "yes" | "on" => Some(true),
		"false" | "no" | "off" | "" => Some(false),
		_ => None,
	};
	match kind {
		None => Ok(value.to_owned()),
		Some("bool") => flag(value)
			.or_else(|| int(value).map(|n| n != 0))
			.map(|on| on.to_string())
			.ok_or_else(|| bad("boolean")),
		Some("int") => int(value)
			.map(|n| n.to_string())
			.ok_or_else(|| bad("numeric")),
		Some("bool-or-int") => int(value)
			.map(|n| n.to_string())
			.or_else(|| flag(value).map(|on| on.to_string()))
			.ok_or_else(|| bad("boolean")),
		Some("path") => Ok(match value.strip_prefix("~/") {
			Some(rest) => cx
				.home()
				.ok_or_else(|| error("$HOME not set"))?
				.join(rest)
				.display()
				.to_string(),
			None => value.to_owned(),
		}),
		Some(other) => Err(fatal(format_args!("unrecognized --type argument, {other}"))),
	}
}
