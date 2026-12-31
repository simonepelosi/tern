//! Project search and replace: the lines of the files under a root that hold a
//! query (literal or regular expression), plus project-wide replacement with
//! capture-group expansion.
//!
//! [`run_with_options`] (and [`run`], its default-options entry point) walks
//! the root as the filter's index does ([`crate::index::build`]: in parallel;
//! `.git` always skipped; dotfiles and git-ignored paths skipped unless
//! requested; symlinks listed, never descended) and reads the files it finds on
//! the shared pool while the walk goes on, handing over the files with matching
//! lines as they come. Files larger than [`MAX_FILE`] and binary ones (a NUL in
//! their first 8 KiB) are skipped.
//!
//! The results ([`File`], [`Line`], [`SearchOptions`], [`ByteEdit`]) and pure
//! text replacement helpers ([`compute_replacements`],
//! [`preview_line_replacements`]) build on every target: a browser client shows
//! a remote host's results and previews replacements live.

use std::ops::Range;

use regex::Regex;
use thiserror::Error;

/// The default maximum number of matching lines one search reports.
pub const MAX_LINES: usize = 10_000;
/// The hard ceiling for configurable `max_lines`.
pub const MAX_LINES_LIMIT: usize = 100_000;
/// The default maximum number of matching lines reported for one file.
pub const MAX_FILE_LINES: usize = 500;
/// The maximum number of context lines before or after a match.
pub const MAX_CONTEXT: u32 = 10;
/// Files larger than this (bytes) are not read.
pub const MAX_FILE: u64 = 1 << 20;
/// The most paths a search walks.
pub const MAX_PATHS: usize = 200_000;

/// How letter casing is matched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CaseMode {
	/// Match case exactly when the query has an uppercase letter; otherwise
	/// match case-insensitively.
	#[default]
	Smart,
	/// Always match case exactly.
	Sensitive,
	/// Always match case-insensitively.
	Insensitive,
}

/// Options controlling project search and replace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchOptions {
	/// Treat the query as a regular expression.
	pub regex:           bool,
	/// Case sensitivity mode.
	pub case_mode:       CaseMode,
	/// Require word boundaries around matches.
	pub whole_word:      bool,
	/// Relative path / filename globs to include (empty means all files).
	pub include_globs:   Vec<String>,
	/// Relative path / filename globs to exclude.
	pub exclude_globs:   Vec<String>,
	/// Search hidden files and directories (dotfiles, except `.git`).
	pub include_hidden:  bool,
	/// Search git-ignored files and directories.
	pub include_ignored: bool,
	/// Maximum total matching lines to report (0 uses [`MAX_LINES`]).
	pub max_lines:       usize,
	/// Maximum matching lines to report per file (0 uses [`MAX_FILE_LINES`]).
	pub max_file_lines:  usize,
	/// Number of context lines to include before each matching line.
	pub context_before:  u32,
	/// Number of context lines to include after each matching line.
	pub context_after:   u32,
	/// Search the folder asked for itself, not the project (repository)
	/// holding it: Find in Folder.
	pub folder_only:     bool,
}

impl Default for SearchOptions {
	fn default() -> Self {
		Self {
			regex:           false,
			case_mode:       CaseMode::Smart,
			whole_word:      false,
			include_globs:   Vec::new(),
			exclude_globs:   Vec::new(),
			include_hidden:  false,
			include_ignored: false,
			max_lines:       MAX_LINES,
			max_file_lines:  MAX_FILE_LINES,
			context_before:  0,
			context_after:   0,
			folder_only:     false,
		}
	}
}

impl SearchOptions {
	/// Effective case sensitivity for `query`.
	pub fn case_sensitive(&self, query: &str) -> bool {
		match self.case_mode {
			CaseMode::Smart => query.chars().any(char::is_uppercase),
			CaseMode::Sensitive => true,
			CaseMode::Insensitive => false,
		}
	}

	/// Effective total line cap.
	pub fn effective_max_lines(&self) -> usize {
		if self.max_lines == 0 {
			MAX_LINES
		} else {
			self.max_lines.min(MAX_LINES_LIMIT)
		}
	}

	/// Effective per-file line cap.
	pub fn effective_max_file_lines(&self) -> usize {
		if self.max_file_lines == 0 {
			MAX_FILE_LINES
		} else {
			self.max_file_lines.min(self.effective_max_lines())
		}
	}
}

/// Errors from compiling or running a project search or replace.
#[derive(Debug, Error)]
pub enum SearchError {
	/// The regular expression query (or glob) could not be compiled.
	#[error("invalid regular expression: {0}")]
	InvalidRegex(#[from] regex::Error),
	/// Listing or reading failed.
	#[error("{0}")]
	Io(#[from] std::io::Error),
}

/// A non-matching context line adjacent to a matching [`Line`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextLine {
	/// Its 1-based line number.
	pub number: u32,
	/// Its text (trimmed of trailing newline, truncated if very long).
	pub text:   String,
}

/// A file with lines that matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
	/// Its path below the searched root, `/`-separated.
	pub path:  String,
	/// The lines that matched, in order.
	pub lines: Vec<Line>,
}

/// A line that matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
	/// Its number (1-based).
	pub number: u32,
	/// The first match's column (1-based, in characters).
	pub column: u32,
	/// Its text without leading whitespace, cut around the first match when
	/// long (invalid UTF-8 replaced).
	pub text:   String,
	/// The matches in `text`, as byte ranges.
	pub ranges: Vec<Range<u32>>,
	/// Optional context lines immediately before this match.
	pub before: Vec<ContextLine>,
	/// Optional context lines immediately after this match.
	pub after:  Vec<ContextLine>,
}

/// How a search ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
	/// Every file was searched.
	Done,
	/// A bound was reached (`max_lines`, [`MAX_PATHS`]): the results are
	/// the first ones found.
	Capped,
	/// The cancel flag was raised.
	Canceled,
}

/// A single byte-range edit in UTF-8 content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ByteEdit {
	/// Start byte offset in the original content.
	pub start: usize,
	/// End byte offset in the original content.
	pub end:   usize,
	/// Replacement UTF-8 text.
	pub text:  String,
}

/// Which matches inside a file to replace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ReplaceFilter {
	/// Replace every match in the file.
	#[default]
	All,
	/// Replace matches only on these 1-based line numbers.
	Lines(Vec<u32>),
	/// Replace only a single match (1-based line number, 0-based match index
	/// within that line).
	Match {
		/// 1-based line number.
		line:  u32,
		/// 0-based match index within the line.
		index: usize,
	},
}

/// The computed replacement for one file's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputedReplace {
	/// Sorted, non-overlapping byte edits against the original text.
	pub edits:    Vec<ByteEdit>,
	/// Full text after applying `edits`.
	pub new_text: String,
	/// Number of matches replaced.
	pub count:    usize,
}

/// Splits a comma- or newline-separated glob field into normalized patterns.
pub fn parse_globs(input: &str) -> Vec<String> {
	let mut out = Vec::new();
	let mut current = String::new();
	let mut brace_depth = 0usize;
	for ch in input.chars() {
		match ch {
			'{' => {
				brace_depth += 1;
				current.push(ch);
			},
			'}' => {
				brace_depth = brace_depth.saturating_sub(1);
				current.push(ch);
			},
			',' | '\n' | '\r' if brace_depth == 0 => {
				let trimmed = current.trim();
				if !trimmed.is_empty() {
					out.push(trimmed.to_owned());
				}
				current.clear();
			},
			_ => current.push(ch),
		}
	}
	let trimmed = current.trim();
	if !trimmed.is_empty() {
		out.push(trimmed.to_owned());
	}
	out
}

/// Whether `c` is a word character for whole-word matching.
#[inline]
pub fn is_word_char(c: char) -> bool {
	c.is_alphanumeric() || c == '_'
}

/// Whether the slice `start..end` in `text` sits on word boundaries.
fn on_word_boundaries(text: &str, start: usize, end: usize) -> bool {
	let before_ok = text[..start]
		.chars()
		.next_back()
		.is_none_or(|c| !is_word_char(c));
	let after_ok = text[end..].chars().next().is_none_or(|c| !is_word_char(c));
	before_ok && after_ok
}

/// Compiles a query into a UTF-8 `Regex` matching according to `options`.
pub fn compile_str_regex(query: &str, options: &SearchOptions) -> Result<Regex, SearchError> {
	let mut pattern = if options.regex {
		query.to_owned()
	} else {
		regex::escape(query)
	};
	if options.whole_word {
		pattern = format!(r"\b(?:{pattern})\b");
	}
	let mut builder = regex::RegexBuilder::new(&pattern);
	builder.case_insensitive(!options.case_sensitive(query));
	builder.multi_line(true);
	Ok(builder.build()?)
}

/// Computes exact byte edits and resulting text for replacing matches of
/// `query` with `replacement` in `content`.
///
/// In regex mode, `replacement` expands `$1`, `$2`, `${name}`, `$0`, and `$$`.
/// In literal mode, `replacement` is inserted verbatim.
pub fn compute_replacements(
	content: &str,
	query: &str,
	replacement: &str,
	options: &SearchOptions,
	filter: &ReplaceFilter,
) -> Result<Option<ComputedReplace>, SearchError> {
	if query.is_empty() {
		return Ok(None);
	}
	let re = compile_str_regex(query, options)?;
	let mut edits = Vec::new();
	let mut line_num: u32 = 1;
	let mut counted: usize = 0;
	let mut line_match_idx: usize = 0;
	let mut last_match_line: u32 = 0;

	for caps in re.captures_iter(content) {
		let Some(m) = caps.get(0) else {
			continue;
		};
		let start = m.start();
		let end = m.end();
		if !options.regex && options.whole_word && !on_word_boundaries(content, start, end) {
			continue;
		}
		if start > counted {
			line_num += memchr::memchr_iter(b'\n', &content.as_bytes()[counted..start]).count() as u32;
			counted = start;
		}
		if line_num == last_match_line {
			line_match_idx += 1;
		} else {
			last_match_line = line_num;
			line_match_idx = 0;
		}

		let selected = match filter {
			ReplaceFilter::All => true,
			ReplaceFilter::Lines(lines) => lines.contains(&line_num),
			ReplaceFilter::Match { line, index } => *line == line_num && *index == line_match_idx,
		};
		if !selected {
			continue;
		}

		let expanded = if options.regex {
			let mut buf = String::new();
			caps.expand(replacement, &mut buf);
			buf
		} else {
			replacement.to_owned()
		};
		edits.push(ByteEdit { start, end, text: expanded });
	}

	if edits.is_empty() {
		return Ok(None);
	}
	let count = edits.len();
	let mut new_text = String::with_capacity(content.len());
	let mut cursor = 0usize;
	for edit in &edits {
		new_text.push_str(&content[cursor..edit.start]);
		new_text.push_str(&edit.text);
		cursor = edit.end;
	}
	new_text.push_str(&content[cursor..]);
	Ok(Some(ComputedReplace { edits, new_text, count }))
}

/// Computes inline replacement previews for matches in a single displayed line.
///
/// Returns `(byte_range_in_line, expanded_replacement)` pairs. Useful for
/// rendering strikethrough → replacement previews in the UI on every target.
pub fn preview_line_replacements(
	line_text: &str,
	query: &str,
	replacement: &str,
	options: &SearchOptions,
) -> Vec<(Range<u32>, String)> {
	if query.is_empty() {
		return Vec::new();
	}
	let Ok(re) = compile_str_regex(query, options) else {
		return Vec::new();
	};
	let mut out = Vec::new();
	for caps in re.captures_iter(line_text) {
		let Some(m) = caps.get(0) else {
			continue;
		};
		let expanded = if options.regex {
			let mut buf = String::new();
			caps.expand(replacement, &mut buf);
			buf
		} else {
			replacement.to_owned()
		};
		out.push((m.start() as u32..m.end() as u32, expanded));
	}
	out
}

/// A compiled set of include/exclude glob patterns for relative `/`-separated
/// paths.
#[derive(Clone, Debug, Default)]
pub struct GlobFilter {
	include: Vec<GlobPattern>,
	exclude: Vec<GlobPattern>,
}

#[derive(Clone, Debug)]
struct GlobPattern {
	regex:     Regex,
	path_wide: bool,
}

impl GlobFilter {
	/// Compiles include and exclude glob lists.
	pub fn compile(include: &[String], exclude: &[String]) -> Result<Self, SearchError> {
		let mut inc = Vec::with_capacity(include.len());
		for raw in include {
			if let Some(p) = compile_glob(raw)? {
				inc.push(p);
			}
		}
		let mut exc = Vec::with_capacity(exclude.len());
		for raw in exclude {
			if let Some(p) = compile_glob(raw)? {
				exc.push(p);
			}
		}
		Ok(Self { include: inc, exclude: exc })
	}

	/// Compiles exclusions edited live in a file tree. A leading slash
	/// anchors a name to the root, a trailing one names the folder itself,
	/// and an invalid pattern leaves other rules in effect while it is being
	/// edited.
	pub fn tree_exclusions(patterns: &[String]) -> Self {
		let exclude = patterns
			.iter()
			.filter_map(|p| {
				let p = p.trim();
				let mut glob = compile_glob(p.trim_end_matches(['/', '\\'])).ok()??;
				glob.path_wide |= p.starts_with(['/', '\\']);
				Some(glob)
			})
			.collect();
		Self { include: Vec::new(), exclude }
	}

	/// Whether matching exclusions requires full relative paths.
	pub(crate) fn has_path_exclusions(&self) -> bool {
		self.exclude.iter().any(|p| p.path_wide)
	}

	/// Whether an entry itself matches an exclusion. When there are no
	/// path-wide exclusions, its basename suffices.
	pub(crate) fn excludes_entry(&self, rel: &str) -> bool {
		let base = rel.rsplit('/').next().unwrap_or(rel);
		self
			.exclude
			.iter()
			.any(|p| p.regex.is_match(if p.path_wide { rel } else { base }))
	}

	/// Whether a path or one of its ancestors is excluded from the tree.
	pub(crate) fn excludes_path(&self, mut rel: &str) -> bool {
		while !rel.is_empty() {
			if self.excludes_entry(rel) {
				return true;
			}
			let Some((parent, _)) = rel.rsplit_once('/') else {
				break;
			};
			rel = parent;
		}
		false
	}

	/// Whether this filter has no patterns at all.
	pub const fn is_empty(&self) -> bool {
		self.include.is_empty() && self.exclude.is_empty()
	}

	/// Whether a `/`-separated relative file path passes the include/exclude
	/// globs.
	pub fn matches(&self, rel: &str) -> bool {
		let rel = rel.trim_start_matches('/');
		let base = rel.rsplit('/').next().unwrap_or(rel);
		if !self.include.is_empty() && !self.include.iter().any(|p| p.matches(rel, base)) {
			return false;
		}
		if self.exclude.iter().any(|p| p.matches(rel, base)) {
			return false;
		}
		true
	}
}

impl GlobPattern {
	fn matches(&self, rel: &str, base: &str) -> bool {
		if self.path_wide {
			self.regex.is_match(rel)
		} else {
			self.regex.is_match(base) || self.regex.is_match(rel)
		}
	}
}

/// Compiles a single glob expression (supporting `*`, `**`, `?`, `{a,b}`,
/// `[abc]`) into a linear-time `Regex`.
fn compile_glob(raw: &str) -> Result<Option<GlobPattern>, SearchError> {
	let mut pat = raw.trim().replace('\\', "/");
	while let Some(rest) = pat.strip_prefix("./") {
		pat = rest.to_owned();
	}
	pat = pat.trim_start_matches('/').to_owned();
	if pat.is_empty() {
		return Ok(None);
	}
	// A trailing slash (`target/`) means everything under that directory.
	if pat.ends_with('/') {
		pat.push_str("**");
	}
	let path_wide = pat.contains('/');
	let mut re = String::with_capacity(pat.len() * 2 + 4);
	re.push('^');
	glob_to_regex(&pat, &mut re);
	re.push('$');
	let regex = Regex::new(&re)?;
	Ok(Some(GlobPattern { regex, path_wide }))
}

/// Translates glob syntax into regex syntax.
fn glob_to_regex(pat: &str, out: &mut String) {
	let bytes = pat.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		let ch = pat[i..].chars().next().unwrap_or('\0');
		match ch {
			'*' => {
				if pat[i..].starts_with("**/") {
					out.push_str("(?:.*/)?");
					i += 3;
				} else if pat[i..].starts_with("**") {
					out.push_str(".*");
					i += 2;
				} else {
					out.push_str("[^/]*");
					i += 1;
				}
			},
			'?' => {
				out.push_str("[^/]");
				i += 1;
			},
			'{' => {
				if let Some(close) = find_matching_brace(&pat[i..]) {
					let inner = &pat[i + 1..i + close];
					out.push_str("(?:");
					for (idx, part) in split_brace_alternatives(inner).into_iter().enumerate() {
						if idx > 0 {
							out.push('|');
						}
						glob_to_regex(part, out);
					}
					out.push(')');
					i += close + 1;
				} else {
					out.push_str(r"\{");
					i += 1;
				}
			},
			'[' => {
				if let Some(close) = pat[i + 1..].find(']') {
					let class = &pat[i + 1..i + 1 + close];
					out.push('[');
					if let Some(neg) = class.strip_prefix('!').or_else(|| class.strip_prefix('^')) {
						out.push('^');
						out.push_str(neg);
					} else {
						out.push_str(class);
					}
					out.push(']');
					i += close + 2;
				} else {
					out.push_str(r"\[");
					i += 1;
				}
			},
			'.' | '+' | '(' | ')' | '|' | '^' | '$' | '\\' | '}' | ']' => {
				out.push('\\');
				out.push(ch);
				i += ch.len_utf8();
			},
			_ => {
				out.push(ch);
				i += ch.len_utf8();
			},
		}
	}
}

fn find_matching_brace(s: &str) -> Option<usize> {
	let mut depth = 0usize;
	for (i, ch) in s.char_indices() {
		match ch {
			'{' => depth += 1,
			'}' => {
				depth = depth.saturating_sub(1);
				if depth == 0 {
					return Some(i);
				}
			},
			_ => {},
		}
	}
	None
}

fn split_brace_alternatives(s: &str) -> Vec<&str> {
	let mut parts = Vec::new();
	let mut depth = 0usize;
	let mut start = 0usize;
	for (i, ch) in s.char_indices() {
		match ch {
			'{' => depth += 1,
			'}' => depth = depth.saturating_sub(1),
			',' if depth == 0 => {
				parts.push(&s[start..i]);
				start = i + 1;
			},
			_ => {},
		}
	}
	parts.push(&s[start..]);
	parts
}

#[cfg(native)]
pub use native::{project_root, run, run_with_options};

#[cfg(native)]
mod native {
	use std::{
		io::{self, Read},
		ops::Range,
		path::{Path, PathBuf},
		sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
	};

	use memchr::memmem::Finder;
	use parking_lot::Mutex;
	use regex::bytes::Regex as BytesRegex;
	use stencil_thread::Qos;
	use stencil_vcs::Repo;

	use super::{
		ContextLine, End, File, GlobFilter, Line, MAX_CONTEXT, MAX_FILE, MAX_PATHS, SearchError,
		SearchOptions,
	};
	use crate::{
		index::{self, BuildEnd, Ignore, IgnoreFactory, PathIndex, WalkOpts},
		proto::{join, rel_of},
	};

	/// A file with a NUL in its first this many bytes is binary.
	const SNIFF: usize = 8192;
	/// A preview keeps at most this many bytes of a long line.
	const PREVIEW: usize = 200;
	/// How far before its first match a cut preview starts, in bytes.
	const LEAD: usize = 40;
	/// Files one pool job reads.
	const JOB_FILES: usize = 32;

	/// The folder a search from `dir` covers: the root of the repository
	/// holding it (git or Jujutsu), else `dir` itself.
	pub fn project_root(dir: &Path) -> PathBuf {
		match stencil_vcs::detect(dir) {
			Ok(Some(Repo::Git(git))) => git.root().to_path_buf(),
			Ok(Some(Repo::Jj(jj))) => jj.root().to_path_buf(),
			_ => dir.to_path_buf(),
		}
	}

	/// Searches the files under `root` for `query` using default
	/// [`SearchOptions`].
	///
	/// See the [module docs](super). Hands each batch of files with matching
	/// lines to `found` as the walk goes, in Files' order within a batch.
	/// Raising `cancel` stops it soon after. An empty query finds nothing.
	///
	/// # Errors
	/// When `root` can't be listed.
	pub fn run(
		root: &Path,
		query: &str,
		cancel: &AtomicBool,
		found: &mut dyn FnMut(Vec<File>),
	) -> io::Result<End> {
		let opts = SearchOptions::default();
		match run_with_options(root, query, &opts, cancel, found) {
			Ok(end) => Ok(end),
			Err(SearchError::Io(e)) => Err(e),
			Err(SearchError::InvalidRegex(e)) => Err(io::Error::new(io::ErrorKind::InvalidInput, e)),
		}
	}

	/// Searches the files under `root` for `query` with `options`.
	pub fn run_with_options(
		root: &Path,
		query: &str,
		options: &SearchOptions,
		cancel: &AtomicBool,
		found: &mut dyn FnMut(Vec<File>),
	) -> Result<End, SearchError> {
		let _span = tracing::debug_span!("project_search", root = %root.display()).entered();
		if query.is_empty() {
			drop(std::fs::read_dir(root)?);
			return Ok(End::Done);
		}

		let globs = GlobFilter::compile(&options.include_globs, &options.exclude_globs)?;
		let max_lines = options.effective_max_lines();
		let max_file_lines = options.effective_max_file_lines();
		let context_before = options.context_before.min(MAX_CONTEXT) as usize;
		let context_after = options.context_after.min(MAX_CONTEXT) as usize;

		let exact = options.case_sensitive(query);
		let matcher = if options.regex {
			let mut pat = query.to_owned();
			if options.whole_word {
				pat = format!(r"\b(?:{pat})\b");
			}
			let mut b = regex::bytes::RegexBuilder::new(&pat);
			b.case_insensitive(!exact);
			b.multi_line(true);
			Matcher::Regex(b.build()?)
		} else {
			let needle = if exact {
				query.as_bytes().to_vec()
			} else {
				query.as_bytes().to_ascii_lowercase()
			};
			// Non-ASCII case-insensitive literal queries use the Unicode regex
			// engine so UTF-8 case folding works accurately.
			if !exact && !query.is_ascii() {
				let mut pat = regex::escape(query);
				if options.whole_word {
					pat = format!(r"\b(?:{pat})\b");
				}
				let mut b = regex::bytes::RegexBuilder::new(&pat);
				b.case_insensitive(true);
				b.multi_line(true);
				Matcher::Regex(b.build()?)
			} else {
				Matcher::Literal {
					finder:     Finder::new(&needle).into_owned(),
					fold:       !exact,
					whole_word: options.whole_word,
				}
			}
		};

		let repo = if options.include_ignored {
			None
		} else {
			repo_of(root)
		};
		let excluding = move || -> Ignore {
			let Some((mut excludes, prefix)) = repo
				.as_ref()
				.and_then(|(git, prefix)| Some((git.excludes().ok()?, prefix.clone())))
			else {
				return Box::new(|_: &[u8], _: bool| false);
			};
			let mut path = Vec::new();
			Box::new(move |rel: &[u8], is_dir: bool| {
				path.clear();
				path.extend_from_slice(&prefix);
				path.extend_from_slice(rel);
				excludes.is_ignored(&path, is_dir)
			})
		};
		let ignore: &IgnoreFactory = &excluding;
		let stop = AtomicBool::new(false);
		let read = Reads {
			root,
			matcher: &matcher,
			globs: &globs,
			max_lines,
			max_file_lines,
			context_before,
			context_after,
			cancel,
			stop: &stop,
		};
		let mut searched = 0;
		let mut reported = 0;
		let mut capped = false;
		let opts = WalkOpts {
			hidden:         options.include_hidden,
			search_ignored: options.include_ignored,
			cap:            MAX_PATHS,
		};
		let built = index::build(root, opts, Some(ignore), &stop, &mut |index: &PathIndex| {
			if cancel.load(Relaxed) {
				stop.store(true, Relaxed);
				return;
			}
			if stop.load(Relaxed) {
				return;
			}
			let paths: Vec<&[u8]> = (searched..index.len())
				.filter(|&i| !index.is_dir(i))
				.map(|i| index.path(i))
				.collect();
			searched = index.len();
			let mut files = Vec::new();
			for mut file in read.batch(&paths, reported) {
				let room = max_lines - reported;
				file.lines.truncate(room);
				reported += file.lines.len();
				files.push(file);
				if reported == max_lines {
					break;
				}
			}
			if reported == max_lines {
				capped = true;
				stop.store(true, Relaxed);
			}
			if !files.is_empty() {
				found(files);
			}
		})?;
		Ok(if cancel.load(Relaxed) {
			End::Canceled
		} else if capped || built.end == BuildEnd::Capped {
			End::Capped
		} else {
			End::Done
		})
	}

	enum Matcher {
		Literal { finder: Finder<'static>, fold: bool, whole_word: bool },
		Regex(BytesRegex),
	}

	/// The git repository holding `root` and `root`'s path in it
	/// (`/`-terminated, empty at its top), for git's excludes.
	fn repo_of(root: &Path) -> Option<(std::sync::Arc<stencil_vcs::git::GitRepo>, Vec<u8>)> {
		let Ok(Some(Repo::Git(git))) = stencil_vcs::detect(root) else {
			return None;
		};
		let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
		let mut prefix =
			rel_of(git.root(), root).or_else(|| rel_of(&canonical(git.root()), &canonical(root)))?;
		if !prefix.is_empty() {
			prefix.push(b'/');
		}
		Some((git, prefix))
	}

	/// What reading files for one search shares.
	struct Reads<'a> {
		root:           &'a Path,
		matcher:        &'a Matcher,
		globs:          &'a GlobFilter,
		max_lines:      usize,
		max_file_lines: usize,
		context_before: usize,
		context_after:  usize,
		cancel:         &'a AtomicBool,
		stop:           &'a AtomicBool,
	}

	impl Reads<'_> {
		/// Reads `paths` (below the root) on the pool, `before` lines
		/// reported already: the ones with matching lines, in Files' order.
		fn batch(&self, paths: &[&[u8]], before: usize) -> Vec<File> {
			let found = Mutex::new(Vec::new());
			let lines = AtomicUsize::new(0);
			stencil_thread::pool(Qos::User).scope(|s| {
				for chunk in paths.chunks(JOB_FILES) {
					let (found, lines) = (&found, &lines);
					s.spawn(move |_| {
						let (mut bytes, mut folded) = (Vec::new(), Vec::new());
						for rel in chunk {
							if self.cancel.load(Relaxed)
								|| self.stop.load(Relaxed)
								|| before + lines.load(Relaxed) >= self.max_lines
							{
								return;
							}
							if let Some(file) = self.file(rel, &mut bytes, &mut folded) {
								lines.fetch_add(file.lines.len(), Relaxed);
								found.lock().push(file);
							}
						}
					});
				}
			});
			let mut files = found.into_inner();
			files
				.sort_by(|a, b| crate::sort::order(false, a.path.as_bytes(), false, b.path.as_bytes()));
			files
		}

		/// File `rel`'s matching lines, `None` when it has none or is
		/// skipped (glob-filtered, unreadable, too large, binary).
		fn file(&self, rel: &[u8], bytes: &mut Vec<u8>, folded: &mut Vec<u8>) -> Option<File> {
			let rel_str = String::from_utf8_lossy(rel);
			if !self.globs.is_empty() && !self.globs.matches(&rel_str) {
				return None;
			}
			let file = std::fs::File::open(join(self.root, rel)).ok()?;
			let meta = file.metadata().ok()?;
			if !meta.is_file() || meta.len() > MAX_FILE {
				return None;
			}
			bytes.clear();
			file.take(MAX_FILE + 1).read_to_end(bytes).ok()?;
			let head = &bytes[..bytes.len().min(SNIFF)];
			if bytes.len() as u64 > MAX_FILE || memchr::memchr(0, head).is_some() {
				return None;
			}
			let matched = match self.matcher {
				Matcher::Literal { finder, fold, whole_word } => {
					let hay = if *fold {
						folded.clear();
						folded.extend(bytes.iter().map(u8::to_ascii_lowercase));
						&folded[..]
					} else {
						&bytes[..]
					};
					lines_literal(
						&bytes[..],
						hay,
						finder,
						*whole_word,
						self.max_file_lines,
						self.context_before,
						self.context_after,
					)
				},
				Matcher::Regex(re) => lines_regex(
					&bytes[..],
					re,
					self.max_file_lines,
					self.context_before,
					self.context_after,
				),
			};
			(!matched.is_empty()).then(|| File { path: rel_str.into_owned(), lines: matched })
		}
	}

	#[inline]
	const fn is_ascii_word_byte(b: u8) -> bool {
		b.is_ascii_alphanumeric() || b == b'_'
	}

	/// Checks word boundaries at `start..end` in UTF-8-ish `bytes`.
	fn bytes_on_word_boundaries(bytes: &[u8], start: usize, end: usize) -> bool {
		let before_ok = if start == 0 {
			true
		} else if bytes[start - 1].is_ascii() {
			!is_ascii_word_byte(bytes[start - 1])
		} else {
			let mut i = start - 1;
			while i > start.saturating_sub(4) && !starts_char(bytes[i]) {
				i -= 1;
			}
			std::str::from_utf8(&bytes[i..start])
				.ok()
				.and_then(|s| s.chars().next_back())
				.is_none_or(|c| !super::is_word_char(c))
		};
		let after_ok = if end == bytes.len() {
			true
		} else if bytes[end].is_ascii() {
			!is_ascii_word_byte(bytes[end])
		} else {
			bytes[end..(end + 4).min(bytes.len())]
				.utf8_chunks()
				.next()
				.and_then(|chunk| chunk.valid().chars().next())
				.is_none_or(|c| !super::is_word_char(c))
		};
		before_ok && after_ok
	}

	/// The lines of `text` where literal `finder` matches `hay`.
	fn lines_literal(
		text: &[u8],
		hay: &[u8],
		finder: &Finder<'_>,
		whole_word: bool,
		max_file_lines: usize,
		context_before: usize,
		context_after: usize,
	) -> Vec<Line> {
		let len = finder.needle().len();
		collect_matches(
			text,
			finder.find_iter(hay).filter_map(|at| {
				let end = at + len;
				if whole_word && !bytes_on_word_boundaries(text, at, end) {
					return None;
				}
				Some(at..end)
			}),
			max_file_lines,
			context_before,
			context_after,
		)
	}

	/// The lines of `text` where regex `re` matches.
	fn lines_regex(
		text: &[u8],
		re: &BytesRegex,
		max_file_lines: usize,
		context_before: usize,
		context_after: usize,
	) -> Vec<Line> {
		collect_matches(
			text,
			re.find_iter(text).map(|m| m.start()..m.end()),
			max_file_lines,
			context_before,
			context_after,
		)
	}

	/// Groups byte match spans in `text` into [`Line`] records with optional
	/// context lines.
	fn collect_matches(
		text: &[u8],
		matches: impl Iterator<Item = Range<usize>>,
		max_file_lines: usize,
		context_before: usize,
		context_after: usize,
	) -> Vec<Line> {
		let mut out = Vec::new();
		type OpenLine = (usize, usize, usize, u32, Vec<Range<usize>>);
		let mut open: Option<OpenLine> = None;
		let (mut number, mut counted) = (1_u32, 0_usize);
		for m in matches {
			let at = m.start;
			if let Some((start, end, newline, _, ranges)) = &mut open
				&& at <= *newline
			{
				let r_start = at.min(*end) - *start;
				let r_end = m.end.min(*end) - *start;
				ranges.push(r_start..r_end);
				continue;
			}
			if let Some((start, end, newline, n, ranges)) = open.take() {
				out.push(build_line(
					text,
					start,
					end,
					newline,
					n,
					ranges,
					context_before,
					context_after,
				));
				if out.len() == max_file_lines {
					return out;
				}
			}
			number += memchr::memchr_iter(b'\n', &text[counted..at]).count() as u32;
			counted = at;
			let start = memchr::memrchr(b'\n', &text[..at]).map_or(0, |i| i + 1);
			let newline = memchr::memchr(b'\n', &text[at..]).map_or(text.len(), |i| at + i);
			let end = if newline > start && text[newline - 1] == b'\r' {
				newline - 1
			} else {
				newline
			};
			let range = at.min(end) - start..m.end.min(end) - start;
			open = Some((start, end, newline, number, vec![range]));
		}
		if let Some((start, end, newline, n, ranges)) = open {
			out.push(build_line(text, start, end, newline, n, ranges, context_before, context_after));
		}
		out
	}

	#[allow(
		clippy::too_many_arguments,
		reason = "internal line builder passing matched slice bounds and context counts"
	)]
	fn build_line(
		full: &[u8],
		start: usize,
		end: usize,
		newline: usize,
		number: u32,
		ranges: Vec<Range<usize>>,
		context_before: usize,
		context_after: usize,
	) -> Line {
		let mut hit = line(&full[start..end], number, ranges);
		if context_before > 0 {
			hit.before = gather_before(full, start, number, context_before);
		}
		if context_after > 0 {
			hit.after = gather_after(full, newline, number, context_after);
		}
		hit
	}

	fn gather_before(
		full: &[u8],
		line_start: usize,
		line_number: u32,
		count: usize,
	) -> Vec<ContextLine> {
		let mut out = Vec::new();
		let mut cursor = line_start;
		let mut num = line_number;
		while out.len() < count && cursor > 0 && num > 1 {
			let nl = cursor - 1; // points at '\n' ending the previous line
			let prev_start = memchr::memrchr(b'\n', &full[..nl]).map_or(0, |i| i + 1);
			let prev_end = if nl > prev_start && full[nl - 1] == b'\r' {
				nl - 1
			} else {
				nl
			};
			num -= 1;
			out.push(ContextLine {
				number: num,
				text:   context_preview(&full[prev_start..prev_end]),
			});
			cursor = prev_start;
		}
		out.reverse();
		out
	}

	fn gather_after(
		full: &[u8],
		newline: usize,
		line_number: u32,
		count: usize,
	) -> Vec<ContextLine> {
		let mut out = Vec::new();
		let mut cursor = newline;
		let mut num = line_number;
		while out.len() < count && cursor < full.len() {
			let next_start = cursor + 1;
			if next_start > full.len() {
				break;
			}
			let next_nl =
				memchr::memchr(b'\n', &full[next_start..]).map_or(full.len(), |i| next_start + i);
			let next_end = if next_nl > next_start && full[next_nl - 1] == b'\r' {
				next_nl - 1
			} else {
				next_nl
			};
			// Skip trailing empty line after final '\n'.
			if next_start == full.len() {
				break;
			}
			num += 1;
			out.push(ContextLine {
				number: num,
				text:   context_preview(&full[next_start..next_end]),
			});
			cursor = next_nl;
		}
		out
	}

	fn context_preview(bytes: &[u8]) -> String {
		const WHITESPACE: xutf::UnitSet = xutf::UnitSet::new(b"\t\n\x0c\r ");
		let from = WHITESPACE
			.find_not::<xutf::Utf8>(bytes)
			.unwrap_or(bytes.len());
		let mut to = bytes.len().min(from + PREVIEW);
		while to > from && to < bytes.len() && !starts_char(bytes[to]) {
			to -= 1;
		}
		String::from_utf8_lossy(&bytes[from..to]).into_owned()
	}

	/// Whether `b` starts a UTF-8 character (is no continuation byte).
	const fn starts_char(b: u8) -> bool {
		b & 0xc0 != 0x80
	}

	/// Line `number`, `bytes`, with its matches `ranges` (byte ranges into
	/// it, ascending), as a search reports it.
	fn line(bytes: &[u8], number: u32, mut ranges: Vec<Range<usize>>) -> Line {
		let first = ranges[0].start;
		let column = 1 + bytes[..first].iter().filter(|&&b| starts_char(b)).count() as u32;
		// Rust's ASCII whitespace excludes vertical tab.
		const WHITESPACE: xutf::UnitSet = xutf::UnitSet::new(b"\t\n\x0c\r ");
		let mut from = WHITESPACE
			.find_not::<xutf::Utf8>(bytes)
			.unwrap_or(bytes.len())
			.min(first);
		if bytes.len() - from > PREVIEW {
			from = from.max(first.saturating_sub(LEAD));
			while from < first && !starts_char(bytes[from]) {
				from += 1;
			}
		}
		let mut to = bytes.len().min(from + PREVIEW);
		while to > from && to < bytes.len() && !starts_char(bytes[to]) {
			to -= 1;
		}
		ranges.retain(|r| r.start < to);
		for r in &mut ranges {
			*r = r.start - from..r.end.min(to) - from;
		}
		let text = lossy(&bytes[from..to], &mut ranges);
		let ranges = ranges
			.into_iter()
			.map(|r| r.start as u32..r.end as u32)
			.collect();
		Line { number, column, text, ranges, before: Vec::new(), after: Vec::new() }
	}

	/// `bytes` as text, invalid UTF-8 replaced, `ranges` (byte ranges into
	/// `bytes`) moved to the same places in it.
	fn lossy(bytes: &[u8], ranges: &mut [Range<usize>]) -> String {
		if let Ok(text) = std::str::from_utf8(bytes) {
			return text.to_owned();
		}
		let mut text = String::with_capacity(bytes.len() + 2);
		let mut at = Vec::with_capacity(bytes.len() + 1);
		for chunk in bytes.utf8_chunks() {
			let valid = chunk.valid();
			at.extend((0..valid.len()).map(|i| text.len() + i));
			text.push_str(valid);
			if !chunk.invalid().is_empty() {
				at.extend(std::iter::repeat_n(text.len(), chunk.invalid().len()));
				text.push(char::REPLACEMENT_CHARACTER);
			}
		}
		at.push(text.len());
		for r in ranges {
			*r = at[r.start]..at[r.end];
		}
		text
	}

	#[cfg(test)]
	mod tests {
		use std::fs;

		use super::*;
		use crate::search::{
			CaseMode, ReplaceFilter, compute_replacements, parse_globs, preview_line_replacements,
		};

		/// Every file `query` finds under `root`, and how the search ended.
		fn search(root: &Path, query: &str) -> (Vec<File>, End) {
			search_opts(root, query, &SearchOptions::default())
		}

		fn search_opts(root: &Path, query: &str, opts: &SearchOptions) -> (Vec<File>, End) {
			let mut files = Vec::new();
			let end =
				run_with_options(root, query, opts, &AtomicBool::new(false), &mut |found: Vec<
					File,
				>| {
					files.extend(found);
				})
				.expect("search");
			files.sort_by(|a, b| a.path.cmp(&b.path));
			(files, end)
		}

		/// The paths of `files`.
		fn paths(files: &[File]) -> Vec<&str> {
			files.iter().map(|f| f.path.as_str()).collect()
		}

		#[test]
		fn finds_lines_with_their_numbers_columns_and_matches() {
			let dir = tempfile::tempdir().expect("tempdir");
			fs::create_dir_all(dir.path().join("src")).expect("mkdir");
			let text = "fn main() {\n\tlet needle = 1;\n}\r\n// Needle, needle\r\nnone\n";
			fs::write(dir.path().join("src/a.rs"), text).expect("write");
			fs::write(dir.path().join("b.txt"), "no match here\n").expect("write");
			let (files, end) = search(dir.path(), "needle");
			assert_eq!(end, End::Done);
			assert_eq!(files, [File {
				path:  String::from("src/a.rs"),
				lines: vec![
					Line {
						number: 2,
						column: 6,
						text:   String::from("let needle = 1;"),
						ranges: vec![Range { start: 4, end: 10 }],
						before: Vec::new(),
						after:  Vec::new(),
					},
					Line {
						number: 4,
						column: 4,
						text:   String::from("// Needle, needle"),
						ranges: vec![3..9, 11..17],
						before: Vec::new(),
						after:  Vec::new(),
					},
				],
			}]);
			// An uppercase letter makes the case count.
			let (files, _) = search(dir.path(), "Needle");
			assert_eq!(files[0].lines.len(), 1);
			assert_eq!(files[0].lines[0].number, 4);
			assert_eq!(files[0].lines[0].ranges, [Range { start: 3, end: 9 }]);
		}

		#[test]
		fn preview_keeps_vertical_tab_but_trims_other_ascii_whitespace() {
			let hit = line(b" \t\x0c\r\x0bneedle", 1, vec![Range { start: 5, end: 11 }]);
			assert_eq!(hit.text, "\x0bneedle");
			assert_eq!(hit.ranges, [Range { start: 1, end: 7 }]);
		}

		#[test]
		fn long_lines_are_cut_around_the_match_on_character_boundaries() {
			let dir = tempfile::tempdir().expect("tempdir");
			let line = format!("{}needle{}\n", "é".repeat(150), "x".repeat(300));
			fs::write(dir.path().join("long.txt"), line).expect("write");
			let (files, _) = search(dir.path(), "needle");
			let hit = &files[0].lines[0];
			assert_eq!(hit.column, 151);
			assert!(hit.text.len() <= PREVIEW, "{}", hit.text.len());
			let r = hit.ranges[0].start as usize..hit.ranges[0].end as usize;
			assert_eq!(&hit.text[r], "needle");
			assert!(hit.text.starts_with('é'));
		}

		#[test]
		fn binary_large_hidden_and_git_ignored_files_are_skipped() {
			let dir = tempfile::tempdir().expect("tempdir");
			let root = dir.path();
			for folder in ["src", "target", ".hidden"] {
				fs::create_dir_all(root.join(folder)).expect("mkdir");
			}
			fs::write(root.join("src/kept.rs"), "needle\n").expect("write");
			fs::write(root.join("target/out.rs"), "needle\n").expect("write");
			fs::write(root.join("x.log"), "needle\n").expect("write");
			fs::write(root.join(".hidden/h.rs"), "needle\n").expect("write");
			fs::write(root.join("bin.dat"), b"needle\0\x01\x02").expect("write");
			let mut large = b"needle\n".repeat(1 + MAX_FILE as usize / 7);
			large.truncate(MAX_FILE as usize + 1);
			fs::write(root.join("large.txt"), large).expect("write");
			fs::write(root.join(".gitignore"), "target/\n*.log\n").expect("write");
			let (files, _) = search(root, "needle");
			assert_eq!(paths(&files), ["src/kept.rs", "target/out.rs", "x.log"]);
			let git = std::process::Command::new("git")
				.args(["init", "-q"])
				.current_dir(root)
				.status();
			assert!(git.expect("git").success());
			assert_eq!(project_root(&root.join("src")), project_root(root));
			let (files, end) = search(root, "needle");
			assert_eq!((paths(&files), end), (vec!["src/kept.rs"], End::Done));
			// Including hidden and ignored finds them too.
			let all_opts = SearchOptions {
				include_hidden: true,
				include_ignored: true,
				..SearchOptions::default()
			};
			let (files, _) = search_opts(root, "needle", &all_opts);
			assert_eq!(paths(&files), [".hidden/h.rs", "src/kept.rs", "target/out.rs", "x.log"]);
			let (files, _) = search(&root.join("src"), "needle");
			assert_eq!(paths(&files), ["kept.rs"]);
		}

		#[test]
		fn whole_word_checks_adjacent_unicode_characters() {
			use super::bytes_on_word_boundaries as boundaries;

			for word in ["中文", "🙂é", "𐐀"] {
				let start = word.len();
				assert!(!boundaries(format!("{word}foo").as_bytes(), start, start + 3));
			}
			assert!(!boundaries("foo中文".as_bytes(), 0, 3));
			assert!(!boundaries("fooé🙂".as_bytes(), 0, 3));
			assert!(!boundaries("foo𐐀".as_bytes(), 0, 3));
			assert!(boundaries("中。foo，文".as_bytes(), 6, 9));
			assert!(boundaries(b"foo", 0, 3));
			assert!(boundaries(b" foo!", 1, 4));
			assert!(!boundaries(b"_foo", 1, 4));
			assert!(!boundaries(b"foo9", 0, 3));
		}

		#[test]
		fn whole_word_handles_malformed_bytes() {
			use super::bytes_on_word_boundaries as boundaries;

			assert!(boundaries(b"\xfffoo\xff", 1, 4));
			assert!(boundaries(b"\x80foo\x80", 1, 4));
			assert!(boundaries(b"\xe4\xb8foo\xe4\xb8", 2, 5));
			assert!(boundaries(b"\xc0\xaffoo\xc0\xaf", 2, 5));
			assert!(!boundaries(b"\xff\xc3\xa9foo", 3, 6));
			assert!(!boundaries(b"foo\xc3\xa9\xff", 0, 3));
		}

		#[test]
		fn regex_end_and_newline_matches_share_their_line() {
			for (pattern, text) in
				[(r"(?m)foo|$", &b"xfoo!\nxfoo!\r\nxfoo!"[..]), (r"foo|\n", b"xfoo!\nxfoo!\r\nxfoo!\n")]
			{
				let re = BytesRegex::new(pattern).expect("regex");
				let lines = lines_regex(text, &re, 10, 0, 0);
				assert_eq!(lines.len(), 3);
				for (i, line) in lines.iter().enumerate() {
					assert_eq!(line.number, i as u32 + 1);
					assert_eq!(line.column, 2);
					assert_eq!(line.text, "xfoo!");
					assert_eq!(line.ranges, [Range { start: 1, end: 4 }]);
				}
				assert_eq!(lines_regex(text, &re, 2, 0, 0), lines[..2]);
			}
		}

		#[test]
		fn regex_end_matches_trailing_empty_line() {
			let re = BytesRegex::new(r"(?m)foo|$").expect("regex");
			let lines = lines_regex(b"foo!\n", &re, 10, 0, 0);
			assert_eq!(lines.len(), 2);
			assert_eq!(lines[0].ranges, [Range { start: 0, end: 3 }]);
			assert_eq!(lines[1].number, 2);
			assert_eq!(lines[1].column, 1);
			assert_eq!(lines[1].text, "");
			assert!(lines[1].ranges.is_empty());
		}

		#[test]
		fn regex_whole_word_case_and_glob_options_filter_accurately() {
			let dir = tempfile::tempdir().expect("tempdir");
			let root = dir.path();
			fs::create_dir_all(root.join("crates/a")).expect("mkdir");
			fs::create_dir_all(root.join("target")).expect("mkdir");
			fs::write(
				root.join("crates/a/lib.rs"),
				"let foo = 1;\nlet foobar = 2;\nlet Foo = 3;\nfn get_user_42() {}\n",
			)
			.expect("write");
			fs::write(root.join("crates/a/Cargo.lock"), "foo = 1\n").expect("write");
			fs::write(root.join("target/gen.rs"), "let foo = 99;\n").expect("write");

			// Whole-word literal matches only `foo` and `Foo` (smart case =
			// insensitive).
			let ww = SearchOptions { whole_word: true, ..SearchOptions::default() };
			let (files, _) = search_opts(root, "foo", &ww);
			let rs = files
				.iter()
				.find(|f| f.path == "crates/a/lib.rs")
				.expect("lib.rs");
			assert_eq!(rs.lines.iter().map(|l| l.number).collect::<Vec<_>>(), vec![1, 3]);

			// Case-sensitive whole-word excludes `Foo`.
			let cs = SearchOptions {
				whole_word: true,
				case_mode: CaseMode::Sensitive,
				..SearchOptions::default()
			};
			let (files, _) = search_opts(root, "foo", &cs);
			let rs = files
				.iter()
				.find(|f| f.path == "crates/a/lib.rs")
				.expect("lib.rs");
			assert_eq!(rs.lines.iter().map(|l| l.number).collect::<Vec<_>>(), vec![1]);

			// Include & exclude globs.
			let globbed = SearchOptions {
				include_globs: parse_globs("*.rs, crates/**"),
				exclude_globs: parse_globs("target/**, *.lock"),
				..SearchOptions::default()
			};
			let (files, _) = search_opts(root, "foo", &globbed);
			assert_eq!(paths(&files), ["crates/a/lib.rs"]);

			// Regex search with digits.
			let rx = SearchOptions { regex: true, ..SearchOptions::default() };
			let (files, _) = search_opts(root, r"get_(\w+)_(\d+)", &rx);
			assert_eq!(paths(&files), ["crates/a/lib.rs"]);
			assert_eq!(files[0].lines[0].number, 4);
		}

		#[test]
		fn context_lines_and_custom_caps_work() {
			let dir = tempfile::tempdir().expect("tempdir");
			fs::write(dir.path().join("ctx.rs"), "line1\nline2\nMATCH\nline4\nline5\n")
				.expect("write");
			let opts =
				SearchOptions { context_before: 2, context_after: 1, ..SearchOptions::default() };
			let (files, end) = search_opts(dir.path(), "MATCH", &opts);
			assert_eq!(end, End::Done);
			let hit = &files[0].lines[0];
			assert_eq!(hit.number, 3);
			assert_eq!(hit.before, vec![
				ContextLine { number: 1, text: String::from("line1") },
				ContextLine { number: 2, text: String::from("line2") },
			]);
			assert_eq!(hit.after, vec![ContextLine { number: 4, text: String::from("line4") }]);
		}

		#[test]
		fn a_search_stops_at_its_bounds_and_on_cancel() {
			let dir = tempfile::tempdir().expect("tempdir");
			let opts = SearchOptions { max_lines: 25, max_file_lines: 10, ..SearchOptions::default() };
			fs::write(dir.path().join("many.txt"), "needle\n".repeat(15)).expect("write");
			let (files, end) = search_opts(dir.path(), "needle", &opts);
			assert_eq!((files[0].lines.len(), end), (10, End::Done));
			for n in 0..3 {
				fs::write(dir.path().join(format!("more{n}.txt")), "needle\n".repeat(10))
					.expect("write");
			}
			let (files, end) = search_opts(dir.path(), "needle", &opts);
			let lines: usize = files.iter().map(|f| f.lines.len()).sum();
			assert_eq!((lines, end), (25, End::Capped));
			let canceled = run(dir.path(), "needle", &AtomicBool::new(true), &mut |_: Vec<File>| {});
			assert_eq!(canceled.expect("search"), End::Canceled);
		}

		#[test]
		fn replace_expands_regex_capture_groups_and_respects_filters() {
			let src = "fn get_user(id: u64)\nfn get_post(id: u64)\nfn set_user(id: u64)\n";
			let opts = SearchOptions { regex: true, ..SearchOptions::default() };
			let computed = compute_replacements(
				src,
				r"fn get_(\w+)\(([^)]+)\)",
				"fn fetch_$1($2)",
				&opts,
				&ReplaceFilter::All,
			)
			.expect("replace")
			.expect("has edits");
			assert_eq!(computed.count, 2);
			assert_eq!(
				computed.new_text,
				"fn fetch_user(id: u64)\nfn fetch_post(id: u64)\nfn set_user(id: u64)\n"
			);

			// Single match filter replaces only line 2, match 0.
			let single = compute_replacements(
				src,
				r"fn get_(\w+)",
				"fn load_$1",
				&opts,
				&ReplaceFilter::Match { line: 2, index: 0 },
			)
			.expect("single")
			.expect("has edit");
			assert_eq!(single.count, 1);
			assert_eq!(
				single.new_text,
				"fn get_user(id: u64)\nfn load_post(id: u64)\nfn set_user(id: u64)\n"
			);

			// Inline preview matches expansion.
			let preview =
				preview_line_replacements("fn get_user(id)", r"get_(\w+)", "fetch_$1", &opts);
			assert_eq!(preview, vec![(3..11, String::from("fetch_user"))]);
		}
	}
}
