//! `TextMate` / LSP snippets engine: parser, variables, nested placeholders,
//! choices, mirrored tabstops, active session navigation, built-in language
//! snippets, and VS Code `snippets/<lang>.json` parsing.

use std::{collections::BTreeMap, ops::Range, path::Path};

use stencil_textbuf::{Bias, ChangeSet, Rope, Selection, Selections};

/// Definition of a snippet (built-in or loaded from VS Code JSON).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnippetDef {
	/// Display name (e.g. `"Function"`).
	pub name:        String,
	/// Trigger prefix (e.g. `"fn"`).
	pub prefix:      String,
	/// `TextMate` / LSP snippet body template.
	pub body:        String,
	/// Short description shown in pickers / completions.
	pub description: String,
}

/// Environment variables resolved when expanding a snippet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnippetEnv {
	/// File name with extension (`$TM_FILENAME`).
	pub filename:      String,
	/// File name without extension (`$TM_FILENAME_BASE`).
	pub filename_base: String,
	/// Parent directory path (`$TM_DIRECTORY`).
	pub directory:     String,
	/// Full file path (`$TM_FILEPATH`).
	pub filepath:      String,
	/// 0-based line index (`$TM_LINE_INDEX`).
	pub line_index:    usize,
	/// Currently selected text (`$TM_SELECTED_TEXT`).
	pub selected_text: String,
	/// Clipboard text (`$CLIPBOARD`).
	pub clipboard:     String,
	/// Optional override for date/time variables (for deterministic tests).
	pub now:           Option<DateVars>,
}

/// Date/time variable overrides (`$CURRENT_YEAR`, `$CURRENT_MONTH`, ...).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DateVars {
	/// Four-digit year (`2026`).
	pub year:       String,
	/// Two-digit year (`26`).
	pub year_short: String,
	/// Two-digit month (`01`..`12`).
	pub month:      String,
	/// Two-digit day of month (`01`..`31`).
	pub date:       String,
	/// Two-digit 24-hour (`00`..`23`).
	pub hour:       String,
	/// Two-digit minute (`00`..`59`).
	pub minute:     String,
	/// Two-digit second (`00`..`59`).
	pub second:     String,
}

impl DateVars {
	/// Captures the current local wall-clock date/time using `jiff`.
	#[must_use]
	pub fn current() -> Self {
		let now = jiff::Zoned::now();
		let year = now.year();
		Self {
			year:       format!("{year:04}"),
			year_short: format!("{:02}", year.rem_euclid(100)),
			month:      format!("{:02}", now.month()),
			date:       format!("{:02}", now.day()),
			hour:       format!("{:02}", now.hour()),
			minute:     format!("{:02}", now.minute()),
			second:     format!("{:02}", now.second()),
		}
	}
}

impl SnippetEnv {
	/// Builds a [`SnippetEnv`] from an optional file path, 0-based line,
	/// selection text, and clipboard.
	#[must_use]
	pub fn from_path(
		path: Option<&Path>,
		line_index: usize,
		selected_text: String,
		clipboard: String,
	) -> Self {
		let (filename, filename_base, directory, filepath) = match path {
			Some(p) => (
				p.file_name()
					.map_or_else(String::new, |s| s.to_string_lossy().into_owned()),
				p.file_stem()
					.map_or_else(String::new, |s| s.to_string_lossy().into_owned()),
				p.parent()
					.map_or_else(String::new, |s| s.to_string_lossy().into_owned()),
				p.to_string_lossy().into_owned(),
			),
			None => (String::new(), String::new(), String::new(), String::new()),
		};
		Self {
			filename,
			filename_base,
			directory,
			filepath,
			line_index,
			selected_text,
			clipboard,
			now: None,
		}
	}

	fn resolve_var(&self, name: &str, clock: &DateVars) -> Option<String> {
		match name {
			"TM_FILENAME" => (!self.filename.is_empty()).then(|| self.filename.clone()),
			"TM_FILENAME_BASE" => (!self.filename_base.is_empty()).then(|| self.filename_base.clone()),
			"TM_DIRECTORY" => (!self.directory.is_empty()).then(|| self.directory.clone()),
			"TM_FILEPATH" => (!self.filepath.is_empty()).then(|| self.filepath.clone()),
			"TM_LINE_INDEX" => Some(self.line_index.to_string()),
			"TM_LINE_NUMBER" => Some((self.line_index + 1).to_string()),
			"TM_SELECTED_TEXT" => (!self.selected_text.is_empty()).then(|| self.selected_text.clone()),
			"CLIPBOARD" => (!self.clipboard.is_empty()).then(|| self.clipboard.clone()),
			"CURRENT_YEAR" => Some(clock.year.clone()),
			"CURRENT_YEAR_SHORT" => Some(clock.year_short.clone()),
			"CURRENT_MONTH" => Some(clock.month.clone()),
			"CURRENT_DATE" => Some(clock.date.clone()),
			"CURRENT_HOUR" => Some(clock.hour.clone()),
			"CURRENT_MINUTE" => Some(clock.minute.clone()),
			"CURRENT_SECOND" => Some(clock.second.clone()),
			_ => None,
		}
	}
}

/// AST node produced by parsing a `TextMate` / LSP snippet body.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
	Text(String),
	Tabstop { index: u32, children: Vec<Self> },
	Choice { index: u32, options: Vec<String> },
	Variable { name: String, default: Vec<Self> },
}

/// One tabstop group in an expanded or active snippet (may hold mirrored
/// ranges).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabstopGroup {
	/// Tabstop number (`1`, `2`, ..., `0` for final stop).
	pub index:   u32,
	/// Byte ranges in the document belonging to this tabstop (multiple when
	/// mirrored).
	pub ranges:  Vec<Range<usize>>,
	/// Choice options if this tabstop was `${n|a,b,c|}`.
	pub choices: Vec<String>,
}

impl TabstopGroup {
	/// Merge spans brought together by an edit just as selections merge.
	/// Two mirrors already sharing a caret (an empty choice) stay distinct
	/// if the edit only moves that caret.
	fn map_ranges(&mut self, mut map: impl FnMut(&Range<usize>) -> Range<usize>) {
		let mut kept = 0;
		let mut previous_caret = None;
		for i in 0..self.ranges.len() {
			let old = &self.ranges[i];
			let same_caret = old.is_empty() && previous_caret == Some(old.start);
			previous_caret = old.is_empty().then_some(old.start);
			let new = map(old);
			if let Some(prev) = self.ranges[..kept].last_mut()
				&& (new.start < prev.end
					|| (new.start == prev.end
						&& (prev.start == prev.end || new.is_empty())
						&& !same_caret))
			{
				prev.end = prev.end.max(new.end);
			} else {
				self.ranges[kept] = new;
				kept += 1;
			}
		}
		self.ranges.truncate(kept);
	}
}

/// Result of expanding a snippet template at byte offset `base`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedSnippet {
	/// Final expanded text to insert into the buffer.
	pub text:   String,
	/// Tabstop groups ordered for navigation (`1, 2, ..., 0`), in document byte
	/// offsets.
	pub groups: Vec<TabstopGroup>,
}

/// Active snippet tabstop editing session on a [`crate::CodeView`].
#[derive(Clone, Debug)]
pub struct SnippetSession {
	/// Ordered tabstop groups (`1, 2, ..., 0`).
	groups: Vec<TabstopGroup>,
	/// Index in `groups` currently active.
	active: usize,
}

impl SnippetSession {
	/// Creates an active session from expanded tabstop groups, returning `None`
	/// when there is only `$0` (or no tabstops) so snippet mode exits
	/// immediately.
	#[must_use]
	pub fn start(mut groups: Vec<TabstopGroup>) -> (Option<Self>, Selections) {
		if groups.is_empty() {
			return (None, Selections::caret(0));
		}
		// Callers can supply groups directly rather than through `expand`.
		for group in &mut groups {
			if !group.ranges.is_sorted_by(|a, b| a.end <= b.start) {
				group.ranges.sort_unstable_by_key(|r| (r.start, r.end));
				group.map_ranges(Clone::clone);
			}
		}
		let first_sels = group_selections(&groups[0]);
		if groups.len() == 1 && groups[0].index == 0 {
			return (None, first_sels);
		}
		(Some(Self { groups, active: 0 }), first_sels)
	}

	/// Currently active tabstop group.
	#[must_use]
	pub fn active_group(&self) -> &TabstopGroup {
		&self.groups[self.active]
	}

	/// Advances to the next tabstop (`Tab`). Returns `(selections, finished)`
	/// where `finished == true` means we reached `$0` and snippet mode should
	/// end.
	pub fn advance(&mut self) -> (Selections, bool) {
		if self.active + 1 < self.groups.len() {
			self.active += 1;
			let finished = self.groups[self.active].index == 0;
			(group_selections(&self.groups[self.active]), finished)
		} else {
			(group_selections(&self.groups[self.active]), true)
		}
	}

	/// Moves to the previous tabstop (`Shift+Tab`).
	pub fn prev(&mut self) -> Option<Selections> {
		if self.active > 0 {
			self.active -= 1;
			Some(group_selections(&self.groups[self.active]))
		} else {
			None
		}
	}

	/// Advances the active choice (`${n|a,b|}`) and all session ranges.
	/// Apply the returned edit to the document without calling
	/// [`Self::map_changes`] again; the selections are in the edited text.
	#[must_use]
	pub fn cycle_choice(&mut self, rope: &Rope) -> Option<(ChangeSet, Selections)> {
		let group = &mut self.groups[self.active];
		if group.choices.len() < 2 || group.ranges.is_empty() {
			return None;
		}
		let cur_text = rope.text(group.ranges[0].clone());
		let pos = group
			.choices
			.iter()
			.position(|c| c == cur_text.as_ref())
			.unwrap_or(0);
		let next_choice = &group.choices[(pos + 1) % group.choices.len()];
		let mut b = ChangeSet::builder(rope.len());
		let mut delta: isize = 0;
		// Keep one logical span per mirror. Touching replacements merge in
		// the change set and coincident carets merge in the UI selections.
		for range in &mut group.ranges {
			let start = range.start.wrapping_add_signed(delta);
			delta += next_choice.len() as isize - range.len() as isize;
			let old = std::mem::replace(range, start..start + next_choice.len());
			b.replace(old, next_choice.as_str());
		}
		let changes = b.finish();
		let after = group_selections(group);
		self.map_inactive(&changes);
		Some((changes, after))
	}

	/// Maps the tabstops through an ordinary document edit. Edits from
	/// [`Self::cycle_choice`] have already advanced the session.
	///
	/// Ranges belonging to the active tabstop expand when text is inserted at
	/// their edges so typing inside a tabstop keeps its pill tight around the
	/// new text.
	pub fn map_changes(&mut self, changes: &ChangeSet) {
		if changes.is_empty() {
			return;
		}
		let (mut starts, mut ends) = (changes.mapper(), changes.mapper());
		self.groups[self.active].map_ranges(|r| {
			let start = starts.map(r.start, Bias::Before);
			start..ends.map(r.end, Bias::After).max(start)
		});
		self.map_inactive(changes);
	}

	fn map_inactive(&mut self, changes: &ChangeSet) {
		for (i, group) in self.groups.iter_mut().enumerate() {
			if i == self.active {
				continue;
			}
			// Move past inserts at the start and stay before inserts at the end.
			let (mut starts, mut ends) = (changes.mapper(), changes.mapper());
			group.map_ranges(|r| {
				let start = starts.map(r.start, Bias::After);
				let end = if r.is_empty() {
					start
				} else {
					ends.map(r.end, Bias::Before).max(start)
				};
				start..end
			});
		}
	}

	/// Whether all current selections sit inside the active tabstop's ranges.
	#[must_use]
	pub fn contains_selections(&self, sels: &Selections) -> bool {
		let ranges = &self.groups[self.active].ranges;
		sels.iter().all(|s| {
			ranges
				.iter()
				.any(|r| s.start() >= r.start && s.end() <= r.end)
		})
	}

	/// All visible tabstop ranges paired with whether they belong to the active
	/// stop, for painting subtle pill outlines in the code view.
	#[must_use]
	pub fn visual_stops(&self) -> Vec<(Range<usize>, bool)> {
		let mut out = Vec::new();
		for (gi, g) in self.groups.iter().enumerate() {
			// Skip zero-width inactive $0 stop so there's no stray sliver.
			let active = gi == self.active;
			if !active && g.index == 0 && g.ranges.iter().all(Range::is_empty) {
				continue;
			}
			for r in &g.ranges {
				out.push((r.clone(), active));
			}
		}
		out
	}

	/// All tabstop groups (for testing and inspection).
	#[must_use]
	pub fn groups(&self) -> &[TabstopGroup] {
		&self.groups
	}
}

fn group_selections(group: &TabstopGroup) -> Selections {
	if group.ranges.is_empty() {
		return Selections::caret(0);
	}
	Selections::new(group.ranges.iter().map(|r| Selection::new(r.start, r.end)), 0)
}

/// Parses and expands a TextMate/LSP snippet `template` for insertion at
/// `base_offset`, preserving `line_indent` on subsequent lines and expanding
/// `\t` to `indent_unit`.
/// Returns `None` for malformed, unsupported or excessively nested directives
/// rather than inserting snippet syntax into the buffer.
#[must_use]
pub fn expand(
	template: &str,
	base_offset: usize,
	line_indent: &str,
	indent_unit: &str,
	eol: &str,
	env: &SnippetEnv,
) -> Option<ExpandedSnippet> {
	let nodes = Parser::new(template).parse_until(0)?;

	// First pass: find the default placeholder text for each tabstop index so
	// mirrored tabstops (`$1` paired with `${1:name}`) expand identically.
	let clock = env.now.clone().unwrap_or_else(DateVars::current);
	let mut defaults: BTreeMap<u32, String> = BTreeMap::new();
	let mut choices_map: BTreeMap<u32, Vec<String>> = BTreeMap::new();
	collect_defaults(&nodes, env, &clock, &mut defaults, &mut choices_map);

	// Second pass: emit text with indent & EOL normalization, tracking exact
	// byte spans.
	let mut text = String::new();
	let mut raw_stops: BTreeMap<u32, Vec<Range<usize>>> = BTreeMap::new();
	emit_nodes(
		&nodes,
		base_offset,
		line_indent,
		indent_unit,
		eol,
		env,
		&clock,
		&defaults,
		&mut text,
		&mut raw_stops,
	);

	// Ensure a final `$0` stop always exists at the end of the expanded snippet.
	let end_pos = base_offset + text.len();
	raw_stops
		.entry(0)
		.or_insert_with(|| vec![Range { start: end_pos, end: end_pos }]);

	// Build ordered tabstop groups: 1, 2, 3, ..., then 0 last.
	let mut groups: Vec<TabstopGroup> = Vec::new();
	for (&index, ranges) in &raw_stops {
		if index == 0 {
			continue;
		}
		groups.push(TabstopGroup {
			index,
			ranges: ranges.clone(),
			choices: choices_map.remove(&index).unwrap_or_default(),
		});
	}
	if let Some(zero) = raw_stops.remove(&0) {
		groups.push(TabstopGroup { index: 0, ranges: zero, choices: Vec::new() });
	}

	Some(ExpandedSnippet { text, groups })
}

fn collect_defaults(
	nodes: &[Node],
	env: &SnippetEnv,
	clock: &DateVars,
	defaults: &mut BTreeMap<u32, String>,
	choices_map: &mut BTreeMap<u32, Vec<String>>,
) {
	for node in nodes {
		match node {
			Node::Text(_) => {},
			Node::Tabstop { index, children } => {
				if !children.is_empty() && !defaults.contains_key(index) {
					let rendered = render_plain(children, env, clock);
					defaults.insert(*index, rendered);
				}
				collect_defaults(children, env, clock, defaults, choices_map);
			},
			Node::Choice { index, options } => {
				if !options.is_empty() {
					defaults.entry(*index).or_insert_with(|| options[0].clone());
					choices_map.entry(*index).or_insert_with(|| options.clone());
				}
			},
			Node::Variable { default, .. } => {
				collect_defaults(default, env, clock, defaults, choices_map);
			},
		}
	}
}

fn render_plain(nodes: &[Node], env: &SnippetEnv, clock: &DateVars) -> String {
	let mut out = String::new();
	for node in nodes {
		match node {
			Node::Text(s) => out.push_str(s),
			Node::Tabstop { children, .. } => out.push_str(&render_plain(children, env, clock)),
			Node::Choice { options, .. } => {
				if let Some(first) = options.first() {
					out.push_str(first);
				}
			},
			Node::Variable { name, default } => match env.resolve_var(name, clock) {
				Some(val) => out.push_str(&val),
				None => out.push_str(&render_plain(default, env, clock)),
			},
		}
	}
	out
}

#[allow(clippy::too_many_arguments, reason = "snippet expansion emitter context")]
fn emit_nodes(
	nodes: &[Node],
	base: usize,
	line_indent: &str,
	indent_unit: &str,
	eol: &str,
	env: &SnippetEnv,
	clock: &DateVars,
	defaults: &BTreeMap<u32, String>,
	out: &mut String,
	stops: &mut BTreeMap<u32, Vec<Range<usize>>>,
) {
	for node in nodes {
		match node {
			Node::Text(s) => push_formatted(s, line_indent, indent_unit, eol, out),
			Node::Tabstop { index, children } => {
				let start = base + out.len();
				if children.is_empty() {
					if let Some(def) = defaults.get(index) {
						push_formatted(def, line_indent, indent_unit, eol, out);
					}
				} else {
					// Only discard same-index references emitted by this
					// placeholder, not an earlier empty mirror at the same offset.
					let earlier = stops.get(index).map_or(0, Vec::len);
					emit_nodes(
						children,
						base,
						line_indent,
						indent_unit,
						eol,
						env,
						clock,
						defaults,
						out,
						stops,
					);
					if let Some(ranges) = stops.get_mut(index) {
						ranges.truncate(earlier);
					}
				}
				let end = base + out.len();
				stops.entry(*index).or_default().push(start..end);
			},
			Node::Choice { index, options } => {
				let start = base + out.len();
				if let Some(first) = options.first() {
					push_formatted(first, line_indent, indent_unit, eol, out);
				}
				let end = base + out.len();
				stops.entry(*index).or_default().push(start..end);
			},
			Node::Variable { name, default } => match env.resolve_var(name, clock) {
				Some(val) => push_formatted(&val, line_indent, indent_unit, eol, out),
				None => emit_nodes(
					default,
					base,
					line_indent,
					indent_unit,
					eol,
					env,
					clock,
					defaults,
					out,
					stops,
				),
			},
		}
	}
}

fn push_formatted(s: &str, line_indent: &str, indent_unit: &str, eol: &str, out: &mut String) {
	let mut chars = s.chars().peekable();
	while let Some(c) = chars.next() {
		match c {
			'\r' => {
				if chars.peek() == Some(&'\n') {
					chars.next();
				}
				out.push_str(eol);
				out.push_str(line_indent);
			},
			'\n' => {
				out.push_str(eol);
				out.push_str(line_indent);
			},
			'\t' => out.push_str(indent_unit),
			_ => out.push(c),
		}
	}
}

/// Bound the parser and every subsequent recursive pass, including `Node` drop.
const MAX_SNIPPET_DEPTH: usize = 64;

/// Recursive-descent parser for `TextMate` / LSP snippet grammar.
struct Parser<'a> {
	src: &'a str,
	pos: usize,
}

impl<'a> Parser<'a> {
	const fn new(src: &'a str) -> Self {
		Self { src, pos: 0 }
	}

	fn rest(&self) -> &'a str {
		&self.src[self.pos..]
	}

	fn peek(&self) -> Option<char> {
		self.rest().chars().next()
	}

	fn bump(&mut self) -> Option<char> {
		let c = self.peek()?;
		self.pos += c.len_utf8();
		Some(c)
	}

	fn eat(&mut self, expected: char) -> bool {
		if self.peek() == Some(expected) {
			self.pos += expected.len_utf8();
			true
		} else {
			false
		}
	}

	fn parse_until(&mut self, depth: usize) -> Option<Vec<Node>> {
		if depth > MAX_SNIPPET_DEPTH {
			return None;
		}
		let mut nodes = Vec::new();
		let mut text = String::new();
		let flush = |text: &mut String, nodes: &mut Vec<Node>| {
			if !text.is_empty() {
				nodes.push(Node::Text(std::mem::take(text)));
			}
		};

		while let Some(c) = self.peek() {
			if depth > 0 && c == '}' {
				break;
			}
			if c == '\\' {
				self.bump();
				if let Some(esc) = self.bump() {
					if !matches!(esc, '$' | '}' | '\\' | '|' | ',') {
						text.push('\\');
					}
					text.push(esc);
				} else {
					text.push('\\');
				}
				continue;
			}
			if c == '$' {
				let saved = self.pos;
				if let Some(node) = self.parse_dollar(depth) {
					flush(&mut text, &mut nodes);
					nodes.push(node);
					continue;
				}
				self.pos = saved;
				if self.rest().starts_with("${") {
					return None;
				}
			}
			self.bump();
			text.push(c);
		}
		flush(&mut text, &mut nodes);
		Some(nodes)
	}

	fn parse_dollar(&mut self, depth: usize) -> Option<Node> {
		if !self.eat('$') {
			return None;
		}
		if self.eat('{') {
			if let Some(index) = self.parse_u32() {
				if self.eat('}') {
					return Some(Node::Tabstop { index, children: Vec::new() });
				}
				if self.eat(':') {
					let children = self.parse_until(depth + 1)?;
					return self.eat('}').then_some(Node::Tabstop { index, children });
				}
				if self.eat('|') {
					let options = self.parse_choices();
					return self.eat('}').then_some(Node::Choice { index, options });
				}
				return None;
			}
			let name = self.parse_ident()?;
			if self.eat('}') {
				return Some(Node::Variable { name, default: Vec::new() });
			}
			if self.eat(':') {
				let default = self.parse_until(depth + 1)?;
				return self.eat('}').then_some(Node::Variable { name, default });
			}
			return None;
		}
		if let Some(index) = self.parse_u32() {
			return Some(Node::Tabstop { index, children: Vec::new() });
		}
		if let Some(name) = self.parse_ident() {
			return Some(Node::Variable { name, default: Vec::new() });
		}
		None
	}

	fn parse_u32(&mut self) -> Option<u32> {
		let start = self.pos;
		while self.peek().is_some_and(|c| c.is_ascii_digit()) {
			self.bump();
		}
		(self.pos > start)
			.then(|| self.src[start..self.pos].parse::<u32>().ok())
			.flatten()
	}

	fn parse_ident(&mut self) -> Option<String> {
		let start = self.pos;
		let first = self.peek()?;
		if !(first.is_ascii_alphabetic() || first == '_') {
			return None;
		}
		self.bump();
		while self
			.peek()
			.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
		{
			self.bump();
		}
		Some(self.src[start..self.pos].to_owned())
	}

	fn parse_choices(&mut self) -> Vec<String> {
		let mut options = Vec::new();
		let mut cur = String::new();
		while let Some(c) = self.bump() {
			match c {
				'\\' => {
					if let Some(esc) = self.bump() {
						cur.push(esc);
					}
				},
				',' => options.push(std::mem::take(&mut cur)),
				'|' => {
					options.push(cur);
					return options;
				},
				_ => cur.push(c),
			}
		}
		if !cur.is_empty() {
			options.push(cur);
		}
		options
	}
}

/// Parses a VS Code `snippets/<lang>.json` file (lenient JSONC: strips `//` and
/// `/* */` comments and trailing commas).
#[must_use]
pub fn parse_vscode_snippets(raw: &str) -> Vec<SnippetDef> {
	let cleaned = strip_jsonc(raw);
	let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&cleaned)
	else {
		return Vec::new();
	};
	let mut out = Vec::new();
	for (name, val) in map {
		let Some(obj) = val.as_object() else {
			continue;
		};
		let body = match obj.get("body") {
			Some(serde_json::Value::String(s)) => s.clone(),
			Some(serde_json::Value::Array(lines)) => lines
				.iter()
				.filter_map(|v| v.as_str())
				.collect::<Vec<_>>()
				.join("\n"),
			_ => continue,
		};
		let prefixes: Vec<String> = match obj.get("prefix") {
			Some(serde_json::Value::String(s)) => vec![s.clone()],
			Some(serde_json::Value::Array(arr)) => arr
				.iter()
				.filter_map(|v| v.as_str().map(str::to_owned))
				.collect(),
			_ => vec![name.clone()],
		};
		let description = obj
			.get("description")
			.and_then(|v| v.as_str())
			.unwrap_or("")
			.to_owned();
		for prefix in prefixes {
			out.push(SnippetDef {
				name: name.clone(),
				prefix,
				body: body.clone(),
				description: description.clone(),
			});
		}
	}
	out
}

/// Strips `//` line comments, `/* */` block comments, and trailing commas
/// outside JSON strings.
fn strip_jsonc(src: &str) -> String {
	let mut no_comments = String::with_capacity(src.len());
	let bytes = src.as_bytes();
	let mut i = 0;
	let mut in_str = false;
	while i < bytes.len() {
		if in_str {
			let ch = src[i..].chars().next().unwrap_or('\0');
			no_comments.push(ch);
			i += ch.len_utf8();
			if ch == '\\' && i < bytes.len() {
				let esc = src[i..].chars().next().unwrap_or('\0');
				no_comments.push(esc);
				i += esc.len_utf8();
			} else if ch == '"' {
				in_str = false;
			}
			continue;
		}
		if bytes[i] == b'"' {
			in_str = true;
			no_comments.push('"');
			i += 1;
		} else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
			i += 2;
			while i < bytes.len() && bytes[i] != b'\n' {
				i += 1;
			}
		} else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
			i += 2;
			while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
				i += 1;
			}
			i = (i + 2).min(bytes.len());
		} else {
			let ch = src[i..].chars().next().unwrap_or('\0');
			no_comments.push(ch);
			i += ch.len_utf8();
		}
	}

	// Remove trailing commas before `}` or `]`.
	let mut out = String::with_capacity(no_comments.len());
	let chars: Vec<char> = no_comments.chars().collect();
	let mut j = 0;
	in_str = false;
	while j < chars.len() {
		let c = chars[j];
		if in_str {
			out.push(c);
			if c == '\\' && j + 1 < chars.len() {
				j += 1;
				out.push(chars[j]);
			} else if c == '"' {
				in_str = false;
			}
			j += 1;
			continue;
		}
		if c == '"' {
			in_str = true;
			out.push(c);
			j += 1;
			continue;
		}
		if c == ',' {
			let mut k = j + 1;
			while k < chars.len() && chars[k].is_whitespace() {
				k += 1;
			}
			if k < chars.len() && matches!(chars[k], '}' | ']') {
				j += 1;
				continue;
			}
		}
		out.push(c);
		j += 1;
	}
	out
}

/// Normalizes a grammar/language display name (e.g. `"Rust"`, `"TypeScript
/// React"`) into a canonical lowercase language key (`"rust"`, `"typescript"`,
/// `"python"`, ...).
#[must_use]
pub fn language_key(language: Option<&str>) -> String {
	let Some(lang) = language else {
		return String::from("plaintext");
	};
	let lower = lang.trim().to_ascii_lowercase();
	match lower.as_str() {
		"rust" | "rs" => String::from("rust"),
		"typescript" | "typescript react" | "tsx" | "ts" => String::from("typescript"),
		"javascript" | "javascript react" | "jsx" | "js" => String::from("javascript"),
		"python" | "py" => String::from("python"),
		"go" | "golang" => String::from("go"),
		"c" => String::from("c"),
		"c++" | "cpp" | "cxx" => String::from("cpp"),
		"html" | "xml" => String::from("html"),
		"css" | "scss" => String::from("css"),
		"markdown" | "md" => String::from("markdown"),
		"shell" | "bash" | "zsh" | "sh" | "bourne shell" => String::from("shellscript"),
		"sql" => String::from("sql"),
		"json" | "jsonc" => String::from("json"),
		_ => lower,
	}
}

/// Built-in useful snippets for `language` (plus universal date/TODO snippets).
#[expect(
	clippy::literal_string_with_formatting_args,
	reason = "TextMate snippet placeholders use ${1:name} syntax"
)]
#[must_use]
pub fn builtin_snippets(language: Option<&str>) -> Vec<SnippetDef> {
	let s = |name: &str, prefix: &str, body: &str, desc: &str| SnippetDef {
		name:        name.to_owned(),
		prefix:      prefix.to_owned(),
		body:        body.to_owned(),
		description: desc.to_owned(),
	};
	let mut out = match language_key(language).as_str() {
		"rust" => vec![
			s("Function", "fn", "fn ${1:name}(${2:args}) -> ${3:()} {\n\t$0\n}", "Rust function"),
			s(
				"Public Function",
				"pfn",
				"pub fn ${1:name}(${2:args}) -> ${3:()} {\n\t$0\n}",
				"Public Rust function",
			),
			s(
				"Struct + Impl",
				"struct",
				"#[derive(Debug, Clone)]\npub struct ${1:Name} {\n\t${2:field}: \
				 ${3:String},\n}\n\nimpl $1 {\n\t$0\n}",
				"Struct with mirrored impl block",
			),
			s(
				"Enum",
				"enum",
				"#[derive(Debug, Clone, PartialEq, Eq)]\npub enum ${1:Name} \
				 {\n\t${2:Variant},\n\t$0\n}",
				"Rust enum",
			),
			s(
				"Match",
				"match",
				"match ${1:expr} {\n\t${2:pat} => ${3:body},\n\t_ => $0,\n}",
				"Match expression",
			),
			s(
				"Test Function",
				"test",
				"#[test]\nfn ${1:test_name}() {\n\t$0\n}",
				"Unit test function",
			),
			s(
				"Test Module",
				"tmod",
				"#[cfg(test)]\nmod tests {\n\tuse super::*;\n\n\t#[test]\n\tfn ${1:works}() \
				 {\n\t\t$0\n\t}\n}",
				"Unit test module",
			),
			s(
				"If Let",
				"ifl",
				"if let ${1|Some,Ok,Err|}(${2:val}) = ${3:expr} {\n\t$0\n}",
				"if let with choice",
			),
		],
		"typescript" | "javascript" => vec![
			s("Function", "fn", "function ${1:name}(${2:params}) {\n\t$0\n}", "Function declaration"),
			s(
				"Arrow Function",
				"afn",
				"const ${1:name} = (${2:params}) => {\n\t$0\n};",
				"Arrow function",
			),
			s(
				"Async Function",
				"afunc",
				"async function ${1:name}(${2:params}) {\n\t$0\n}",
				"Async function",
			),
			s(
				"For Index Loop",
				"fori",
				"for (let ${1:i} = 0; $1 < ${2:items}.length; $1++) {\n\t$0\n}",
				"Indexed for loop with mirrored counter",
			),
			s(
				"Try / Catch",
				"try",
				"try {\n\t${1:// body}\n} catch (${2:err}) {\n\t$0\n}",
				"Try/catch block",
			),
			s(
				"Console Log",
				"log",
				"console.${1|log,warn,error,debug|}(${2:value});$0",
				"Console output with level choice",
			),
			s(
				"Interface",
				"iface",
				"export interface ${1:Name} {\n\t${2:key}: ${3:string};\n\t$0\n}",
				"TypeScript interface",
			),
		],
		"python" => vec![
			s("Function", "def", "def ${1:name}(${2:args}) -> ${3:None}:\n\t$0", "Python function"),
			s(
				"Class",
				"class",
				"class ${1:Name}:\n\tdef __init__(self, ${2:arg}):\n\t\tself.$2 = $2\n\t\t$0",
				"Class with mirrored __init__ attribute",
			),
			s("Main Guard", "main", "if __name__ == \"__main__\":\n\t$0", "Entry point guard"),
			s(
				"With Open",
				"with",
				"with open(${1:path}, \"${2|r,w,a,rb,wb|}\") as ${3:f}:\n\t$0",
				"File context manager with mode choice",
			),
		],
		"go" => vec![
			s("Function", "func", "func ${1:name}(${2:args}) ${3:error} {\n\t$0\n}", "Go function"),
			s(
				"If Err != Nil",
				"iferr",
				"if ${1:err} != nil {\n\treturn ${2:$1}\n}\n$0",
				"Error check",
			),
			s(
				"Struct",
				"struct",
				"type ${1:Name} struct {\n\t${2:Field} ${3:string}\n}\n$0",
				"Go struct",
			),
		],
		"html" => vec![
			s("Tag Pair", "tag", "<${1:div}>$0</$1>", "Mirrored opening & closing tag"),
			s(
				"HTML5 Document",
				"html5",
				"<!DOCTYPE html>\n<html lang=\"${1:en}\">\n<head>\n\t<meta \
				 charset=\"UTF-8\">\n\t<title>${2:$TM_FILENAME_BASE}</title>\n</head>\n<body>\n\t$0\\
				 n</body>\n</html>",
				"HTML5 boilerplate",
			),
		],
		"markdown" => vec![
			s("Code Fence", "code", "```${1|rust,ts,python,sh,json|}\n$0\n```", "Fenced code block"),
			s("Link", "link", "[${1:text}](${2:https://})$0", "Markdown link"),
			s(
				"Table",
				"table",
				"| ${1:Col 1} | ${2:Col 2} |\n| --- | --- |\n| ${3:val} | $0 |",
				"Markdown table",
			),
		],
		"shellscript" => vec![
			s(
				"Shebang",
				"shebang",
				"#!/usr/bin/env ${1|bash,zsh,sh|}\nset -euo pipefail\n\n$0",
				"Strict shell header",
			),
			s("If Block", "if", "if [[ ${1:cond} ]]; then\n\t$0\nfi", "Shell conditional"),
		],
		"sql" => vec![
			s("Select", "sel", "SELECT ${1:*}\nFROM ${2:table}\nWHERE ${3:1 = 1};$0", "SELECT query"),
			s(
				"Create Table",
				"ctable",
				"CREATE TABLE ${1:name} (\n\tid INTEGER PRIMARY KEY,\n\t${2:col} \
				 ${3|TEXT,INTEGER,REAL,BLOB|}\n);$0",
				"CREATE TABLE statement",
			),
		],
		_ => Vec::new(),
	};
	// Universal utility snippets available in every file.
	out.push(s(
		"TODO Comment",
		"todo",
		"TODO(${1:owner}): ${2:description} ($CURRENT_YEAR-$CURRENT_MONTH-$CURRENT_DATE)$0",
		"Dated TODO note",
	));
	out.push(s(
		"ISO Date",
		"date",
		"$CURRENT_YEAR-$CURRENT_MONTH-$CURRENT_DATE$0",
		"Current YYYY-MM-DD date",
	));
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	fn fixed_env() -> SnippetEnv {
		SnippetEnv {
			filename:      String::from("widget.rs"),
			filename_base: String::from("widget"),
			directory:     String::from("/src"),
			filepath:      String::from("/src/widget.rs"),
			line_index:    9,
			selected_text: String::from("old"),
			clipboard:     String::from("clip"),
			now:           Some(DateVars {
				year:       String::from("2026"),
				year_short: String::from("26"),
				month:      String::from("12"),
				date:       String::from("13"),
				hour:       String::from("09"),
				minute:     String::from("30"),
				second:     String::from("05"),
			}),
		}
	}

	#[test]
	fn expands_tabstops_nested_placeholders_choices_and_variables() {
		let env = fixed_env();
		let body = "fn ${1:run(${2:arg})}(x: ${3|i32,u64,String|}) { // \
		            $TM_FILENAME:$TM_LINE_NUMBER $CURRENT_YEAR\n\t$0\n}";
		let exp = expand(body, 4, "  ", "  ", "\n", &env).expect("snippet");
		assert_eq!(exp.text, "fn run(arg)(x: i32) { // widget.rs:10 2026\n    \n  }");
		assert_eq!(exp.groups.len(), 4);
		assert_eq!(exp.groups[0].index, 1);
		assert_eq!(exp.groups[0].ranges, vec![7..15]); // "run(arg)" shifted by base 4
		assert_eq!(exp.groups[1].index, 2);
		assert_eq!(exp.groups[1].ranges, vec![11..14]); // "arg"
		assert_eq!(exp.groups[2].index, 3);
		assert_eq!(exp.groups[2].choices, vec!["i32", "u64", "String"]);
		assert_eq!(exp.groups[3].index, 0);
	}

	#[test]
	fn mirrored_tabstops_update_together_and_session_navigates() {
		let env = fixed_env();
		let exp = expand("<${1:div}>$2</$1>$0", 0, "", "  ", "\n", &env).expect("snippet");
		assert_eq!(exp.text, "<div></div>");
		let mut rope = Rope::from(exp.text.as_str());
		let (session, sels) = SnippetSession::start(exp.groups);
		let mut session = session.expect("active session");
		// Both occurrences of `$1` are selected simultaneously!
		assert_eq!(sels.len(), 2);
		assert_eq!(sels.as_slice()[0].range(), 1..4);
		assert_eq!(sels.as_slice()[1].range(), 7..10);

		// Typing "section" across both selections mirrors cleanly and remaps
		// remaining stops!
		let mut b = ChangeSet::builder(rope.len());
		b.replace(1..4, "section");
		b.replace(7..10, "section");
		let cs = b.finish();
		rope.apply(&cs);
		session.map_changes(&cs);
		assert_eq!(rope.text(0..rope.len()), "<section></section>");

		// Tab advances to $2 between the tags (`<section>|</section>`).
		let (sels2, done) = session.advance();
		assert!(!done);
		assert_eq!(sels2.primary().range(), 9..9);

		// Shift+Tab returns to $1 (now covering both "section" spans).
		let sels_back = session.prev().expect("prev stop");
		assert_eq!(sels_back.len(), 2);
		assert_eq!(sels_back.as_slice()[0].range(), 1..8);
		assert_eq!(sels_back.as_slice()[1].range(), 11..18);

		// Tab -> $2, Tab -> $0 finishes session.
		let (_, done2) = session.advance();
		assert!(!done2);
		let (sels0, done0) = session.advance();
		assert!(done0);
		assert_eq!(sels0.primary().head, rope.len());
	}

	#[test]
	fn nested_choices_edit_each_mirror_once_and_keep_the_final_stop() {
		for (body, initial, ranges) in [
			("${1:${1|a,bee|}} $1", "a a", [0..1, 2..3]),
			("${1:x${1|a,bee|}} $1", "xa xa", [0..2, 3..5]),
		] {
			let exp = expand(body, 0, "", "  ", "\n", &fixed_env()).expect("snippet");
			assert_eq!(exp.text, initial);
			assert_eq!(exp.groups[0].ranges, ranges);
			let mut rope = Rope::from(exp.text.as_str());
			let (session, _) = SnippetSession::start(exp.groups);
			let mut session = session.expect("session");
			for expected in ["bee bee", "a a"] {
				let (changes, after) = session.cycle_choice(&rope).expect("choice");
				rope.apply(&changes);
				assert_eq!(rope.text(0..rope.len()), expected);
				assert_eq!(after.len(), 2);
				assert!(session.contains_selections(&after));
			}
			let (end, done) = session.advance();
			assert!(done);
			assert_eq!(end.primary().head, rope.len());
		}
	}

	#[test]
	fn session_cycles_adjacent_mirrors_through_empty_choices() {
		for (body, outputs) in [
			("${1|a,bee|}$1", ["beebee", "aa"]),
			("${1|a,|}$1", ["", "aa"]),
			("${1|,a|}$1", ["aa", ""]),
		] {
			let exp = expand(body, 0, "", "  ", "\n", &fixed_env()).expect("snippet");
			let mut rope = Rope::from(exp.text.as_str());
			let (session, _) = SnippetSession::start(exp.groups);
			let mut session = session.expect("session");
			for expected in outputs {
				let (changes, after) = session.cycle_choice(&rope).expect("choice");
				rope.apply(&changes);
				assert_eq!(rope.text(0..rope.len()), expected);
				assert_eq!(after.len(), if expected.is_empty() { 1 } else { 2 });
				let middle = expected.len() / 2;
				assert_eq!(session.active_group().ranges, [0..middle, middle..expected.len()]);
			}
			let (end, done) = session.advance();
			assert!(done);
			assert_eq!(end.primary().head, rope.len());
		}
	}

	#[test]
	fn editing_another_stop_moves_both_empty_choice_mirrors() {
		let exp = expand("${2:prefix} ${1|a,|}$1", 0, "", "  ", "\n", &fixed_env()).expect("snippet");
		let mut rope = Rope::from(exp.text.as_str());
		let (session, _) = SnippetSession::start(exp.groups);
		let mut session = session.expect("session");
		let (changes, _) = session.cycle_choice(&rope).expect("empty choice");
		rope.apply(&changes);
		let (prefix, _) = session.advance();
		let edit = ChangeSet::replace(rope.len(), prefix.primary().range(), "p");
		rope.apply(&edit);
		session.map_changes(&edit);
		assert_eq!(session.prev().expect("choice"), Selections::caret(2));
		let (changes, _) = session.cycle_choice(&rope).expect("restore choice");
		rope.apply(&changes);
		assert_eq!(rope.text(0..rope.len()), "p aa");
	}

	#[test]
	fn choice_mirrors_mapped_to_one_selection_are_replaced_once() {
		for (body, replacement, expected) in
			[("${1|a,bee|} $1", "a", "bee"), ("${1|a,|} $1", "", "a")]
		{
			let exp = expand(body, 0, "", "  ", "\n", &fixed_env()).expect("snippet");
			let mut rope = Rope::from(exp.text.as_str());
			let (session, _) = SnippetSession::start(exp.groups);
			let mut session = session.expect("session");
			let edit = ChangeSet::replace(rope.len(), 0..rope.len(), replacement);
			rope.apply(&edit);
			session.map_changes(&edit);
			let (changes, after) = session.cycle_choice(&rope).expect("choice");
			rope.apply(&changes);
			assert_eq!(rope.text(0..rope.len()), expected);
			assert_eq!(after, Selections::single(Selection::new(0, expected.len())));
		}
	}

	#[test]
	fn snippet_nesting_limit_applies_to_placeholders_and_variable_defaults() {
		for open in ["${1:", "${UNKNOWN:"] {
			let body =
				format!("{}value{}", open.repeat(MAX_SNIPPET_DEPTH), "}".repeat(MAX_SNIPPET_DEPTH));
			let exp = expand(&body, 0, "", "  ", "\n", &fixed_env()).expect("within limit");
			assert_eq!(exp.text, "value");
			let deeper = format!("{open}{body}}}");
			assert!(expand(&deeper, 0, "", "  ", "\n", &fixed_env()).is_none());
		}
	}

	#[test]
	fn choice_cycling_and_vscode_jsonc_loading() {
		let env = fixed_env();
		let exp =
			expand("let x = ${1|alpha,beta,gamma|};$0", 0, "", "  ", "\n", &env).expect("snippet");
		let mut rope = Rope::from(exp.text.as_str());
		let (session, _) = SnippetSession::start(exp.groups);
		let mut session = session.expect("session");
		let (cs, sels) = session.cycle_choice(&rope).expect("cycle 1");
		rope.apply(&cs);
		assert_eq!(rope.text(0..rope.len()), "let x = beta;");
		assert_eq!(sels.primary().range(), 8..12);

		let jsonc = r#"{
			// User Rust snippets
			"Println debug": {
				"prefix": ["pd", "dbg"],
				"body": [
					"println!(\"${1:val} = {:?}\", $1);",
					"$0"
				],
				"description": "Debug print a variable",
			},
		}"#;
		let defs = parse_vscode_snippets(jsonc);
		assert_eq!(defs.len(), 2);
		assert_eq!(defs[0].prefix, "pd");
		assert_eq!(defs[1].prefix, "dbg");
		assert!(defs[0].body.contains("println!"));
	}
}
