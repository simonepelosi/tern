//! Pattern rules files, losslessly.
//!
//! Ignore files (`.gitignore`, `.git/info/exclude`, `.dockerignore`, …) and
//! attributes files (`.gitattributes`): their rules and sections, edits as
//! splices, static lint, bundled `.gitignore` templates, and the worktree
//! facts a host measures for a view ([`Facts`], [`Verdict`]).

mod edit;
mod glob;
mod lint;
mod parse;
#[cfg(test)]
mod tests;

use std::{ops::Range, path::Path};

use crate::{EditError, Splice, schema::Severity};

/// Ignore files read by name (lowercased).
const IGNORE_NAMES: &[&str] = &[
	".gitignore",
	".ignore",
	".rgignore",
	".dockerignore",
	".npmignore",
	".prettierignore",
	".eslintignore",
	".vscodeignore",
];

/// Which kind of rules file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Flavor {
	/// Ignore patterns (gitignore syntax).
	Ignore,
	/// Patterns with attributes (gitattributes syntax).
	Attributes,
}

impl Flavor {
	/// The flavor a file's path says (`None`: not a rules file).
	pub fn from_path(path: &Path) -> Option<Self> {
		let lower =
			|p: Option<&std::ffi::OsStr>| p.and_then(|n| n.to_str()).map(str::to_ascii_lowercase);
		let name = lower(path.file_name())?;
		if IGNORE_NAMES.contains(&name.as_str()) {
			return Some(Self::Ignore);
		}
		if name == ".gitattributes" {
			return Some(Self::Attributes);
		}
		let info = path.parent()?;
		let in_git_info = lower(info.file_name()).as_deref() == Some("info")
			&& lower(info.parent()?.file_name()).as_deref() == Some(".git");
		match name.as_str() {
			"exclude" if in_git_info => Some(Self::Ignore),
			"attributes" if in_git_info => Some(Self::Attributes),
			_ => None,
		}
	}
}

/// An attribute's state on a rule (`text`, `-text`, `!text`, `eol=lf`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum State {
	/// `name`: set.
	Set,
	/// `-name`: unset.
	Unset,
	/// `!name`: unspecified.
	Unspecified,
	/// `name=value`.
	Value(String),
}

/// An attribute assignment on a rule or macro line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attr {
	/// Its name.
	pub name:  String,
	/// Its state.
	pub state: State,
	/// Its bytes.
	pub span:  Range<usize>,
}

/// A rule: one pattern line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
	/// Its 1-based line number.
	pub line:         usize,
	/// The whole line's bytes, line break excluded.
	pub span:         Range<usize>,
	/// The pattern without `!` and the trailing `/`: ignore files drop the
	/// backslash of a leading `\#` or `\!` and of every `\ ` (glob escapes
	/// such as `\*` stay); a quoted attributes pattern is unquoted.
	pub pattern:      String,
	/// The pattern's bytes as written (with `!` and `/`).
	pub pattern_span: Range<usize>,
	/// `!pattern`: re-includes (ignore) / a literal `!` never applies to
	/// attributes files.
	pub negated:      bool,
	/// A trailing `/`: matches folders only.
	pub dir_only:     bool,
	/// A `/` before the end: anchored to the file's folder.
	pub anchored:     bool,
	/// Attributes (attributes flavor only).
	pub attrs:        Vec<Attr>,
	/// The section it belongs to (an index into [`Rules::sections`]; `None`
	/// before the first title and after a blank line no title follows).
	pub section:      Option<usize>,
}

/// A run of rules titled by the comment lines directly above it (after a
/// blank line or at the start of the file): the first of them is the title;
/// the run ends at the next blank line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
	/// The title, comment marker excluded.
	pub title: String,
	/// The title line's bytes.
	pub span:  Range<usize>,
}

/// A macro line of an attributes file (`[attr]binary -diff -merge -text`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Macro {
	/// Its name.
	pub name:  String,
	/// What it expands to.
	pub attrs: Vec<Attr>,
	/// The line's bytes.
	pub span:  Range<usize>,
}

/// A parsed rules file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rules {
	/// Which kind.
	pub flavor:   Flavor,
	/// Its rules, in file order.
	pub rules:    Vec<Rule>,
	/// Its sections, in file order.
	pub sections: Vec<Section>,
	/// Its macro lines (attributes flavor).
	pub macros:   Vec<Macro>,
}

/// Reads `text` as a `flavor` rules file (every line kept; nothing fails).
pub fn parse(text: &str, flavor: Flavor) -> Rules {
	parse::parse(text, flavor)
}

/// An edit on a rules file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleOp<'a> {
	/// Insert `line` (a pattern, with attributes in attributes files) before
	/// rule `index` (the rule count appends), in that rule's section.
	Insert {
		/// Where among the rules.
		index: usize,
		/// The new line's text.
		line:  &'a str,
	},
	/// Append `lines` as a new section titled `title` (`Add template…`,
	/// suggestion chips); lines the file already has are skipped.
	AddSection {
		/// Its title (`None`: append to the last section).
		title: Option<&'a str>,
		/// Its rules.
		lines: &'a [&'a str],
	},
	/// Remove rule `rule`.
	Remove {
		/// The rule's index.
		rule: usize,
	},
	/// Move rule `rule` before rule `index` (counted before the move).
	Move {
		/// The rule's index.
		rule:  usize,
		/// Where to.
		index: usize,
	},
	/// Replace rule `rule`'s pattern (escaped as needed; `!` and `/` given in
	/// `pattern` as written).
	SetPattern {
		/// The rule's index.
		rule:    usize,
		/// The new pattern as written.
		pattern: &'a str,
	},
	/// Set attribute `name` of rule `rule` (`None` removes it).
	SetAttr {
		/// The rule's index.
		rule:  usize,
		/// The attribute.
		name:  &'a str,
		/// Its new state.
		state: Option<State>,
	},
	/// Set (`Some`) or remove (`None`) the comment lines directly above rule
	/// `rule` (a section's title when it starts one).
	Comment {
		/// The rule's index.
		rule: usize,
		/// The comment, markers excluded.
		text: Option<&'a str>,
	},
}

/// The splices that carry out `op` on `text`, which `rules` was parsed
/// from: sorted, minimal, CRLF and the final line break kept.
///
/// New lines go into the section of the rule they are inserted before
/// (after its title), or after the last rule. A rule's own comments move
/// and go with it; a section's title stays, and goes when its only rule is
/// removed. [`RuleOp::AddSection`] skips blank and comment lines among its
/// `lines` (a template's text can be passed line by line) and adds nothing
/// when every rule is already there.
///
/// # Errors
///
/// [`EditError::Missing`] for a rule index out of range,
/// [`EditError::Invalid`] for a line that would not read back as one rule,
/// [`EditError::Unsupported`] for attributes on an ignore file.
pub fn edit(rules: &Rules, text: &str, op: &RuleOp<'_>) -> Result<Vec<Splice>, EditError> {
	edit::edit(rules, text, op)
}

/// A static problem of a rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lint {
	/// The rule's index.
	pub rule:     usize,
	/// The bytes at fault: for a re-include under an excluded folder, the
	/// excluding rule's pattern (what the fix rewrites), while [`Lint::rule`]
	/// is the re-include.
	pub span:     Range<usize>,
	/// What is wrong, in a sentence (`assets/ is excluded, so nothing
	/// inside comes back`).
	pub message:  String,
	/// How bad.
	pub severity: Severity,
	/// A fix: the replacement for `span`, with its label (`use assets/*`);
	/// it may hold line breaks (the file's) when lines must be added.
	pub fix:      Option<(String, String)>,
}

/// Every static problem of `rules`.
///
/// Re-includes under an excluded folder, duplicates, rules shadowed by
/// later ones, trailing unescaped spaces, `**` misuse; unknown attributes
/// (with the closest known name) and attributes without effect (`eol` where
/// `text` is unset).
pub fn lint(rules: &Rules) -> Vec<Lint> {
	lint::lint(rules)
}

/// Whether `rule` is the Git LFS line (`filter=lfs diff=lfs merge=lfs
/// -text`, in any order).
pub fn is_lfs(rule: &Rule) -> bool {
	let last = |name: &str| {
		rule
			.attrs
			.iter()
			.rev()
			.find(|a| a.name == name)
			.map(|a| &a.state)
	};
	let lfs = |name: &str| matches!(last(name), Some(State::Value(v)) if v == "lfs");
	lfs("filter") && lfs("diff") && lfs("merge") && last("text") == Some(&State::Unset)
}

/// A bundled `.gitignore` template (github/gitignore, CC0-1.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Template {
	/// Its name (`Rust`, `Node`, `macOS`).
	pub name: &'static str,
	/// Its patterns, one per line, comments included.
	pub text: &'static str,
}

/// The bundled templates, by name.
pub fn templates() -> &'static [Template] {
	&TEMPLATES
}

/// A template from `rules-templates/`.
macro_rules! template {
	($name:literal) => {
		Template {
			name: $name,
			text: include_str!(concat!("../rules-templates/", $name, ".gitignore")),
		}
	};
}

/// The bundled templates (`rules-templates/NOTICE.md`), by name.
static TEMPLATES: [Template; 11] = [
	template!("Go"),
	template!("Java"),
	template!("JetBrains"),
	template!("Linux"),
	template!("macOS"),
	template!("Node"),
	template!("Python"),
	template!("Rust"),
	template!("Swift"),
	template!("VisualStudioCode"),
	template!("Windows"),
];

/// One measured rule ([`Facts::rules`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuleFacts {
	/// Files it matches (ignore: ignored by it; attributes: given its
	/// attributes).
	pub files:   u64,
	/// Folders it matches.
	pub folders: u64,
	/// Their size in bytes.
	pub bytes:   u64,
	/// The walk ran out of time: the figures are lower bounds.
	pub partial: bool,
	/// Tracked files it matches (ignore rules: ignoring them does nothing
	/// until untracked), relative to the repository.
	pub tracked: Vec<String>,
	/// Its largest matches (path relative to the file's folder, bytes, is a
	/// folder), biggest first, at most 8.
	pub top:     Vec<(String, u64, bool)>,
}

/// Another rules file in effect for the paths under this one ([`Facts`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
	/// Its path as shown (`app/tern/.gitignore`, `.git/info/exclude`,
	/// `~/.config/git/ignore`).
	pub label:  String,
	/// Its absolute path (to open it beside).
	pub path:   String,
	/// How many rules it has.
	pub rules:  usize,
	/// It is this file.
	pub this:   bool,
	/// It is the global excludes file.
	pub global: bool,
}

/// Untracked paths no rule ignores, as a pattern that would ignore them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
	/// The pattern (`.DS_Store`, `coverage/`, `*.profraw`).
	pub pattern: String,
	/// How many paths it would ignore.
	pub count:   u64,
}

/// Large files not stored in Git LFS (attributes flavor), by pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Large {
	/// The pattern that would cover them (`*.psd`).
	pub pattern: String,
	/// How many files.
	pub files:   u64,
	/// Their size in bytes.
	pub bytes:   u64,
}

/// What the host measured in the worktree for a rules file: pushed to the
/// view, never computed by it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
	/// Which measurement (a newer one replaces an older one).
	pub generation: u64,
	/// Per rule, by index into [`Rules::rules`] of the text measured.
	pub rules:      Vec<RuleFacts>,
	/// The rules files in effect, strongest first (ignore flavor).
	pub sources:    Vec<Source>,
	/// Untracked, not ignored: top suggestions (ignore flavor).
	pub untracked:  Vec<Suggestion>,
	/// Large files outside Git LFS (attributes flavor).
	pub large:      Vec<Large>,
	/// Git LFS is installed (attributes flavor).
	pub lfs:        bool,
	/// The file is not in a git repository: gitignore-style matching on its
	/// own patterns, relative to its folder.
	pub standalone: bool,
}

/// Why a path is (not) ignored: the rule that decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decider {
	/// The file it is in (as shown), `None` for this file.
	pub source:  Option<String>,
	/// Its absolute path.
	pub path:    Option<String>,
	/// Its 1-based line.
	pub line:    usize,
	/// The pattern as written.
	pub pattern: String,
	/// A `!` rule: the path is not ignored.
	pub negated: bool,
}

/// An attribute a path gets ([`Verdict::attrs`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assigned {
	/// The attribute.
	pub name:      String,
	/// Its state.
	pub state:     State,
	/// The file that assigns it (as shown), `None` for this file.
	pub source:    Option<String>,
	/// Its 1-based line.
	pub line:      usize,
	/// The line it overrides in the same file; `None` when there is none or the
	/// search for it ran out of time.
	pub overrides: Option<usize>,
	/// It has no effect here (`eol` with `-text`).
	pub no_effect: bool,
}

/// The answer to "check a path" (the host's `git check-ignore -v` /
/// `git check-attr -a`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
	/// The path checked, as typed.
	pub path:    String,
	/// It exists in the worktree.
	pub exists:  bool,
	/// The rule that decided whether it is ignored (ignore flavor; `None`:
	/// no rule matches).
	pub ignore:  Option<Decider>,
	/// The attributes it gets (attributes flavor).
	pub attrs:   Vec<Assigned>,
	/// Its index entry is a Git LFS pointer.
	pub pointer: bool,
}
