//! Shared snapshot extraction for agent panes on a terminal [`Screen`]:
//! program identity, normalized model and vendor, live subagents, current
//! step, token count, turn receipt metrics, and question summarization.
//!
//! Both the daemon (`daemon/server/push.rs`) and the window
//! (`view/push/live.rs`, `view/clawdi/watch.rs`) call this module so they
//! read one truth from the same terminal screen and TSP chat surface.

use std::ops::ControlFlow;

use serde_json::Value;
use stencil_hash::HashSet;
use stencil_term::{
	Screen,
	status::State as StatusState,
	surface::{
		Document, Node, Surface,
		part::{self, Chat},
	},
};

use crate::attention::OneLine;

/// Finished-turn receipt metrics aggregated from an agent's last turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoneStats {
	/// Lines added across edited files.
	pub added:      u32,
	/// Lines removed across edited files.
	pub removed:    u32,
	/// Unique files edited.
	pub files:      u16,
	/// Turn duration in seconds.
	pub duration_s: u32,
	/// Total tokens used in the turn.
	pub tokens:     u64,
	/// Cost in whole cents (e.g. `84` for `$0.84`).
	pub cents:      u32,
}

impl DoneStats {
	/// Whether at least one receipt metric is non-zero.
	#[must_use]
	pub const fn has_metrics(&self) -> bool {
		self.added > 0
			|| self.removed > 0
			|| self.files > 0
			|| self.duration_s > 0
			|| self.tokens > 0
			|| self.cents > 0
	}
}

/// What a pane's terminal screen and chat surface say about its agent right
/// now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
	/// Machine-readable app name (`omp`, `claude`, `codex`, `gemini`, `hermes`,
	/// …).
	pub app:      String,
	/// Canonical provider/vendor key (`anthropic`, `openai`, `google`, `xai`,
	/// `deepseek`, `mistral`, `meta`, `qwen`, or empty).
	pub vendor:   String,
	/// Short human-readable model display name (`Opus 4.5`, `GPT-5`, …).
	pub model:    String,
	/// Concise session/task headline when available.
	pub title:    String,
	/// Current step or active tool summary (e.g. `editing store.rs`).
	pub step:     String,
	/// Indeterminate (`None`) or 0–100 progress percentage.
	pub progress: Option<u8>,
	/// Latest known token count (context or turn total).
	pub tokens:   Option<u64>,
	/// Currently running subagents.
	pub subs:     u16,
	/// Turn receipt when the agent just finished a turn.
	pub done:     Option<DoneStats>,
}

/// Extracts a [`Snapshot`] from `screen`, falling back to `program` (executable
/// path/name) and pane `title`. When `finished` is true, also aggregates
/// [`DoneStats`] from the last turn on the chat surface.
#[must_use]
pub fn snapshot(
	screen: &Screen,
	program: &str,
	title: &str,
	finished: bool,
	elapsed_s: u32,
) -> Snapshot {
	let records = screen.status();
	let current = records.current();
	let reported_app = current
		.and_then(|r| records.app(r))
		.map(str::to_owned)
		.unwrap_or_default();
	let app = if !reported_app.is_empty() {
		normalize_app(&reported_app)
	} else {
		infer_app(program, title)
	};

	let surface = chat_surface(screen);
	let doc = surface.map(Surface::doc);

	// Model: OSC 7501 `model=` takes precedence over chat dock scraping.
	let raw_model = current
		.and_then(|r| r.model.as_deref())
		.or_else(|| records.get("").and_then(|r| r.model.as_deref()))
		.map(str::to_owned)
		.or_else(|| doc.and_then(dock_model))
		.unwrap_or_default();
	let (vendor, model) = normalize_model(&raw_model, &app);

	// Subagent count: running tray/HUD agents or child OSC 7501 records.
	let osc_subs = records
		.iter()
		.filter(|r| {
			!r.id.is_empty() && matches!(r.state, StatusState::Working | StatusState::Blocked)
		})
		.count();
	let chat_subs = doc.map_or(0, chat_subagent_count);
	let subs = u16::try_from(chat_subs.max(osc_subs)).unwrap_or(u16::MAX);

	// Progress: OSC 7501 or OSC 9;4 mapped onto the root record.
	let progress = current.and_then(|r| r.progress);

	// Tokens: OSC 7501 `tokens=` takes precedence, else latest chat
	// usage/context.
	let tokens = current
		.and_then(|r| r.tokens)
		.or_else(|| records.get("").and_then(|r| r.tokens))
		.or_else(|| doc.and_then(chat_tokens));

	// Current step: active child OSC record, else running tool card, else
	// working label, else status msg.
	let step = current_step(records, doc);

	// Headline title: cleaned pane title when distinct from the bare app name.
	let clean_title = clean_pane_title(title, &app);

	// Finished turn receipt.
	let done = if finished {
		let mut stats = doc.map(last_turn_receipt).unwrap_or_default();
		if stats.tokens == 0
			&& let Some(t) = tokens
		{
			stats.tokens = t;
		}
		if stats.duration_s == 0 && elapsed_s > 0 {
			stats.duration_s = elapsed_s;
		}
		stats.has_metrics().then_some(stats)
	} else {
		None
	};

	Snapshot { app, vendor, model, title: clean_title, step, progress, tokens, subs, done }
}

/// The `role` prop of `node`, empty when absent.
#[must_use]
pub fn role(node: &Node) -> &str {
	node
		.props()
		.get("role")
		.and_then(Value::as_str)
		.unwrap_or("")
}

/// The newest chat surface on `screen`, if any.
#[must_use]
pub fn chat_surface(screen: &Screen) -> Option<&Surface> {
	screen
		.surfaces()
		.iter()
		.rev()
		.find(|surface| surface.chat())
}

/// Plain text inside `node`'s subtree (reads `text`, `spans`, `md`/`content`,
/// and `label` props), joined with newlines and trimmed.
#[must_use]
pub fn node_text(doc: &Document, node: &Node) -> String {
	let mut out = String::new();
	let _ = each_text(doc, node, &mut |text: &str| {
		out.push_str(text);
		ControlFlow::Continue(())
	});
	out.trim().to_owned()
}

/// Hands `visit` the pieces of [`node_text`] in order until it breaks.
fn each_text(
	doc: &Document,
	node: &Node,
	visit: &mut impl FnMut(&str) -> ControlFlow<()>,
) -> ControlFlow<()> {
	let props = node.props();
	if let Some(value) = props
		.get("text")
		.or_else(|| props.get("md"))
		.and_then(Value::as_str)
	{
		if !value.is_empty() {
			visit(value)?;
			visit("\n")?;
		}
	} else if let Some(spans) = props.get("spans").and_then(Value::as_array) {
		for span in spans {
			if let Some(t) = span.get("t").and_then(Value::as_str) {
				visit(t)?;
			}
		}
		visit("\n")?;
	} else if let Some(label) = props.get("label").and_then(Value::as_str)
		&& !label.is_empty()
	{
		visit(label)?;
		visit("\n")?;
	}
	for child in doc.children(node) {
		each_text(doc, child, visit)?;
	}
	ControlFlow::Continue(())
}

/// First node depth-first at or below `node` matching `test`.
pub fn find_node<'a>(
	doc: &'a Document,
	node: &'a Node,
	test: &impl Fn(&Node) -> bool,
) -> Option<&'a Node> {
	if test(node) {
		return Some(node);
	}
	doc.children(node).find_map(|c| find_node(doc, c, test))
}

/// A `+2 −1` line stat (accepting typographic minus `−` or ASCII `-`).
#[must_use]
pub fn edit_stat(meta: &str) -> Option<(u32, u32)> {
	let mut parts = meta.split_whitespace();
	let added = parts.next()?.strip_prefix('+')?.parse().ok()?;
	let removed = parts.next()?.strip_prefix(['−', '-'])?.parse().ok()?;
	parts.next().is_none().then_some((added, removed))
}

/// The file path and `(+added, -removed)` line counts from a done tool card.
#[must_use]
pub fn tool_edit(node: &Node) -> Option<(String, u32, u32)> {
	let props = node.props();
	let path = props
		.get("href")
		.and_then(|href| href.as_str()?.strip_prefix("file://"))
		.map(str::to_owned)
		.or_else(|| {
			let target = props.get("target")?.as_str()?;
			let path = target
				.rsplit_once(':')
				.filter(|(_, line)| line.bytes().all(|b| b.is_ascii_digit()))
				.map_or(target, |(path, _)| path);
			Some(path.to_owned())
		})?;
	let (added, removed) = props
		.get("meta")?
		.as_array()?
		.iter()
		.find_map(|meta| edit_stat(meta.as_str()?))?;
	Some((path, added, removed))
}

/// Strips inline and block markdown syntax and collapses whitespace runs.
#[must_use]
pub fn strip_markdown(raw: &str) -> String {
	let mut out = String::with_capacity(raw.len());
	for line in raw.lines() {
		let mut s = line.trim();
		if s.is_empty() {
			if !out.is_empty() && !out.ends_with('\n') {
				out.push('\n');
			}
			continue;
		}
		// Strip heading markers (`### `), blockquotes (`> `), list bullets (`- `,
		// `* `, `1. `).
		s = s.trim_start_matches(['#', '>']).trim_start();
		if let Some(rest) = s
			.strip_prefix("- ")
			.or_else(|| s.strip_prefix("* "))
			.or_else(|| s.strip_prefix("• "))
		{
			s = rest.trim_start();
		}
		if s.is_empty() {
			continue;
		}
		if !out.is_empty() && !out.ends_with('\n') {
			out.push(' ');
		}
		strip_inline_markdown(s, &mut out);
	}
	collapse_spaces(&out)
}

fn strip_inline_markdown(s: &str, out: &mut String) {
	let bytes = s.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		// Unwrap markdown links `[label](url)` -> `label`.
		if bytes[i] == b'['
			&& let Some(close_bracket) = s[i + 1..].find(']')
		{
			let after = i + 1 + close_bracket + 1;
			if bytes.get(after) == Some(&b'(')
				&& let Some(close_paren) = s[after + 1..].find(')')
			{
				let label = &s[i + 1..i + 1 + close_bracket];
				out.push_str(label);
				i = after + 1 + close_paren + 1;
				continue;
			}
		}
		// Skip backticks and bold/italic asterisks.
		if matches!(bytes[i], b'`' | b'*') {
			i += 1;
			continue;
		}
		// Skip `__` bold delimiters (keep single `_` inside identifiers like
		// `foo_bar`).
		if bytes[i] == b'_' && bytes.get(i + 1) == Some(&b'_') {
			i += 2;
			continue;
		}
		let ch = s[i..].chars().next().unwrap_or(' ');
		out.push(ch);
		i += ch.len_utf8();
	}
}

fn collapse_spaces(s: &str) -> String {
	let mut out = String::with_capacity(s.len());
	let mut prev_space = true;
	for ch in s.chars() {
		if ch.is_whitespace() {
			if !prev_space {
				out.push(' ');
				prev_space = true;
			}
		} else {
			out.push(ch);
			prev_space = false;
		}
	}
	if out.ends_with(' ') {
		out.pop();
	}
	out
}

/// Summarizes an agent's question or approval prompt into a crisp single-line
/// headline of at most `max_chars` characters, preferring the core sentence
/// ending in `?`.
#[must_use]
pub fn summarize_question(raw: &str, max_chars: usize) -> String {
	let cleaned = strip_markdown(raw);
	if cleaned.is_empty() || max_chars == 0 {
		return String::new();
	}
	let sentences = split_sentences(&cleaned);
	// Prefer a concise leading question; otherwise take the final question
	// (agents commonly state context first, then ask at the end).
	let chosen = if let Some(first) = sentences.first()
		&& first.ends_with('?')
		&& first.chars().count() <= max_chars
	{
		*first
	} else if let Some(last_q) = sentences.iter().rev().find(|s| s.ends_with('?')) {
		*last_q
	} else {
		sentences.first().copied().unwrap_or(cleaned.as_str())
	};
	let stripped = strip_question_leadin(chosen);
	truncate_words(stripped, max_chars)
}

fn split_sentences(s: &str) -> Vec<&str> {
	let mut out = Vec::new();
	let mut start = 0;
	let bytes = s.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		let b = bytes[i];
		let is_end = matches!(b, b'?' | b'!' | b'\n')
			|| (b == b'.' && bytes.get(i + 1).is_none_or(|&n| n.is_ascii_whitespace()));
		if is_end {
			let end = if b == b'\n' { i } else { i + 1 };
			let piece = s[start..end].trim();
			if !piece.is_empty() {
				out.push(piece);
			}
			start = i + 1;
		}
		i += 1;
	}
	let tail = s[start..].trim();
	if !tail.is_empty() {
		out.push(tail);
	}
	out
}

fn strip_question_leadin(s: &str) -> &str {
	let mut cur = s.trim();
	for prefix in ["question:", "please confirm:", "confirm:", "note:", "so, ", "so ", "now, "] {
		if let Some(rest) = strip_prefix_ignore_ascii_case(cur, prefix)
			&& !rest.is_empty()
		{
			cur = rest.trim_start();
		}
	}
	cur
}

/// `s` after its leading `prefix` (ASCII) matched ignoring ASCII case;
/// `None` when `s` does not start with it, including when `prefix.len()`
/// falls inside one of `s`'s characters.
fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
	let (head, rest) = s.split_at_checked(prefix.len())?;
	head.eq_ignore_ascii_case(prefix).then_some(rest)
}

/// Truncates `text` to at most `max_chars` characters at a word boundary,
/// appending `…` when cut.
#[must_use]
pub fn truncate_words(text: &str, max_chars: usize) -> String {
	if text.chars().count() <= max_chars {
		return text.to_owned();
	}
	if max_chars <= 1 {
		return "…".to_owned();
	}
	let budget = max_chars - 1;
	let mut last_space = None;
	let mut end_byte = 0;
	for (count, (idx, ch)) in text.char_indices().enumerate() {
		if count >= budget {
			break;
		}
		end_byte = idx + ch.len_utf8();
		if ch.is_whitespace() {
			last_space = Some(idx);
		}
	}
	let cut_at = last_space.filter(|&sp| sp > 0).unwrap_or(end_byte);
	let mut out = text[..cut_at]
		.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '·' | '-'))
		.to_owned();
	out.push('…');
	out
}

/// Ultra-compact (≤13 char) label for the Dynamic Island compact trailing slot
/// and Android 16's status-bar chip.
#[must_use]
pub fn short_question(kind: &str, text: &str) -> String {
	const MAX: usize = 13;
	let lower = text.to_ascii_lowercase();
	match kind {
		"plan" => return String::from("Plan?"),
		"permission" => {
			if lower.contains("edit")
				|| lower.contains("write")
				|| lower.contains("patch")
				|| lower.contains("modify")
			{
				return String::from("Edit file?");
			}
			if lower.contains("bash")
				|| lower.contains("run ")
				|| lower.contains("command")
				|| lower.contains("exec")
				|| lower.contains("shell")
			{
				return String::from("Run cmd?");
			}
			if lower.contains("delete") || lower.contains("remove") {
				return String::from("Delete?");
			}
			return String::from("Allow?");
		},
		_ => {},
	}
	let clean = strip_markdown(text);
	if !clean.is_empty() && clean.chars().count() <= MAX {
		return clean;
	}
	// Try common question compression: e.g. "Which database should sessions
	// use?" -> "Which DB?"
	let words: Vec<&str> = clean
		.trim_end_matches(['?', '.', '!'])
		.split_whitespace()
		.collect();
	if words.len() >= 2
		&& matches!(words[0].to_ascii_lowercase().as_str(), "which" | "what" | "where" | "how")
	{
		let w0 = words[0];
		let w1 = abbreviate_word(words[1]);
		let candidate = format!("{w0} {w1}?");
		if candidate.chars().count() <= MAX {
			return candidate;
		}
	}
	// Strip leading auxiliary phrases ("Should we ", "Do you want to ", "Would
	// you like to ") and take the leading content word(s) + `?`.
	let mut rest = clean.trim_end_matches(['?', '.', '!']);
	for lead in [
		"would you like to ",
		"do you want to ",
		"do you want ",
		"should we ",
		"should i ",
		"can i ",
		"may i ",
		"proceed with ",
		"continue with ",
		"choose ",
		"select ",
		"pick ",
	] {
		if let Some(after) = strip_prefix_ignore_ascii_case(rest, lead)
			&& !after.is_empty()
		{
			rest = after.trim_start();
			break;
		}
	}
	if let Some(first) = rest.split_whitespace().next() {
		let first = abbreviate_word(first);
		let mut cap = String::with_capacity(first.len() + 1);
		let mut chars = first.chars();
		if let Some(c) = chars.next() {
			for u in c.to_uppercase() {
				cap.push(u);
			}
			cap.push_str(chars.as_str());
			cap.push('?');
			if cap.chars().count() <= MAX && cap.chars().count() >= 3 {
				return cap;
			}
		}
	}
	String::from("Question?")
}

fn abbreviate_word(word: &str) -> &str {
	let trimmed = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
	match trimmed.to_ascii_lowercase().as_str() {
		"database" | "databases" => "DB",
		"authentication" => "auth",
		"configuration" => "config",
		"environment" => "env",
		"repository" => "repo",
		"directory" => "dir",
		"application" => "app",
		"command" => "cmd",
		"package" => "pkg",
		"provider" => "prov",
		_ => trimmed,
	}
}

/// Normalizes a raw model identifier (e.g.
/// `anthropic/claude-opus-4-5-20251101`, `gpt-5.4`, `gemini-2.5-pro-preview`)
/// and app name into `(vendor, display)`.
#[must_use]
pub fn normalize_model(raw: &str, app: &str) -> (String, String) {
	let trimmed = raw.trim();
	// Strip provider prefix (`openrouter/anthropic/claude-opus-4-5` -> provider
	// + bare id).
	let (prefix, bare) = match trimmed.rsplit_once('/') {
		Some((p, b)) => (p.to_ascii_lowercase(), b.trim()),
		None => (String::new(), trimmed),
	};
	let lower = bare.to_ascii_lowercase();
	let vendor = detect_vendor(&prefix, &lower, app);
	let display = if bare.is_empty() {
		String::new()
	} else {
		format_model_name(bare, &lower)
	};
	(vendor, display)
}

fn detect_vendor(prefix: &str, model: &str, app: &str) -> String {
	let any = |needle: &str| model.contains(needle) || prefix.contains(needle);
	if any("anthropic") || any("claude") || any("opus") || any("sonnet") || any("haiku") {
		return String::from("anthropic");
	}
	if any("openai")
		|| any("codex")
		|| model.starts_with("gpt")
		|| model.starts_with("o1")
		|| model.starts_with("o3")
		|| model.starts_with("o4")
	{
		return String::from("openai");
	}
	if any("google") || any("gemini") {
		return String::from("google");
	}
	if any("xai") || any("x-ai") || any("grok") {
		return String::from("xai");
	}
	if any("deepseek") {
		return String::from("deepseek");
	}
	if any("mistral") || any("codestral") || any("devstral") || any("pixtral") {
		return String::from("mistral");
	}
	if any("meta") || any("llama") {
		return String::from("meta");
	}
	if any("qwen") {
		return String::from("qwen");
	}
	match app {
		"claude" => String::from("anthropic"),
		"codex" => String::from("openai"),
		"gemini" => String::from("google"),
		_ => String::new(),
	}
}

fn format_model_name(bare: &str, lower: &str) -> String {
	// Strip trailing YYYYMMDD date stamps (`-20251101`, `-20260501`) and
	// `-latest`/`-preview`.
	let mut clean = bare;
	if let Some((head, tail)) = clean.rsplit_once('-')
		&& tail.len() == 8
		&& tail.bytes().all(|b| b.is_ascii_digit())
	{
		clean = head;
	}
	for suffix in ["-latest", "-preview", "-exp"] {
		if let Some(head) = clean.strip_suffix(suffix) {
			clean = head;
		}
	}
	let clean_lower = clean.to_ascii_lowercase();

	// Claude family: `claude-opus-4-5` / `claude-4-5-opus` / `Opus 4.5` -> `Opus
	// 4.5`.
	for (needle, label) in [("opus", "Opus"), ("sonnet", "Sonnet"), ("haiku", "Haiku")] {
		if clean_lower.contains(needle) {
			let ver = extract_version(&clean_lower);
			return if ver.is_empty() {
				label.to_owned()
			} else {
				format!("{label} {ver}")
			};
		}
	}

	// OpenAI GPT / o-series.
	if let Some(rest) = clean_lower.strip_prefix("gpt-") {
		let rest = rest.strip_suffix("-codex").unwrap_or(rest);
		return format!("GPT-{}", title_tokens(rest));
	}
	if lower.starts_with("o1") || lower.starts_with("o3") || lower.starts_with("o4") {
		return clean.to_owned();
	}

	// Gemini.
	if let Some(rest) = clean_lower.strip_prefix("gemini-") {
		return format!("Gemini {}", title_tokens(rest));
	}

	// Grok.
	if let Some(rest) = clean_lower.strip_prefix("grok-") {
		return format!("Grok {}", title_tokens(rest));
	}

	// DeepSeek.
	if let Some(rest) = clean_lower.strip_prefix("deepseek-") {
		return format!("DeepSeek {}", rest.to_ascii_uppercase().replace('-', " "));
	}

	// Mistral.
	if let Some(rest) = clean_lower.strip_prefix("mistral-") {
		return format!("Mistral {}", title_tokens(rest));
	}

	// Llama.
	if let Some(rest) = clean_lower.strip_prefix("llama-") {
		return format!("Llama {}", title_tokens(rest));
	}

	// Qwen.
	if let Some(rest) = clean_lower.strip_prefix("qwen") {
		let rest = rest.trim_start_matches('-');
		return if rest.is_empty() {
			String::from("Qwen")
		} else {
			format!("Qwen {}", title_tokens(rest))
		};
	}

	// Already human-formatted (contains spaces or uppercase), keep trimmed
	// cleanly.
	truncate_words(clean, 24)
}

fn extract_version(s: &str) -> String {
	// Extract major/minor numeric segments like `4-5` or `4.5` -> `4.5`.
	let mut nums: Vec<&str> = Vec::new();
	for part in s.split(['-', '_', ' ']) {
		if !part.is_empty()
			&& part.bytes().all(|b| b.is_ascii_digit() || b == b'.')
			&& part.bytes().any(|b| b.is_ascii_digit())
			&& part.len() <= 5
		{
			nums.push(part);
			if nums.len() == 2 {
				break;
			}
		}
	}
	nums.join(".")
}

fn title_tokens(s: &str) -> String {
	s.split('-')
		.filter(|p| !p.is_empty())
		.take(3)
		.map(|p| {
			let mut chars = p.chars();
			match chars.next() {
				Some(c) if c.is_ascii_alphabetic() => {
					format!("{}{}", c.to_ascii_uppercase(), chars.as_str())
				},
				_ => p.to_owned(),
			}
		})
		.collect::<Vec<_>>()
		.join(" ")
}

fn normalize_app(raw: &str) -> String {
	let lower = raw.trim().to_ascii_lowercase();
	if lower.contains("omp") {
		String::from("omp")
	} else if lower.contains("claude") {
		String::from("claude")
	} else if lower.contains("codex") {
		String::from("codex")
	} else if lower.contains("gemini") {
		String::from("gemini")
	} else if lower.contains("hermes") {
		String::from("hermes")
	} else if lower.contains("opencode") {
		String::from("opencode")
	} else if lower.contains("cursor") {
		String::from("cursor")
	} else if lower.contains("copilot") {
		String::from("copilot")
	} else {
		lower
	}
}

fn infer_app(program: &str, title: &str) -> String {
	let base = program
		.rsplit(['/', '\\'])
		.next()
		.unwrap_or(program)
		.trim_end_matches(".exe");
	let app = normalize_app(base);
	if matches!(
		app.as_str(),
		"omp" | "claude" | "codex" | "gemini" | "hermes" | "opencode" | "cursor" | "copilot"
	) {
		return app;
	}
	let lower = title.to_ascii_lowercase();
	for known in ["omp", "claude", "codex", "gemini", "hermes", "opencode", "cursor", "copilot"] {
		if lower.contains(known) {
			return known.to_owned();
		}
	}
	String::new()
}

fn dock_model(doc: &Document) -> Option<String> {
	let dock = doc.get("dock")?;
	let node = find_node(doc, dock, &part::model)?;
	let text = node_text(doc, node);
	(!text.is_empty()).then_some(text)
}

fn chat_subagent_count(doc: &Document) -> usize {
	let Some(dock) = doc.get("dock") else {
		return 0;
	};
	// Prefer explicit omp.tray running agent cards.
	if let Some(tray) = doc.children(dock).find(|n| role(n) == "omp.tray") {
		let mut seen = HashSet::default();
		for card in doc.children(tray) {
			let props = card.props();
			if role(card) != "omp.tray.card"
				|| props.get("item").and_then(Value::as_str).unwrap_or("agent") != "agent"
			{
				continue;
			}
			if props
				.get("status")
				.and_then(Value::as_str)
				.unwrap_or("running")
				== "running"
				&& let Some(id) = props
					.get("ref")
					.and_then(Value::as_str)
					.filter(|s| !s.is_empty())
			{
				seen.insert(id);
			}
		}
		return seen.len();
	}
	// Fallback: acpchat's `omp.hud.seg` (`key == "agents"`).
	if let Some(seg) = find_node(doc, dock, &|n| {
		role(n) == "omp.hud.seg" && n.props().get("key").and_then(Value::as_str) == Some("agents")
	}) {
		let t = node_text(doc, seg);
		if let Ok(n) = t.trim().parse::<usize>() {
			return n;
		}
	}
	0
}

/// The step a chat's working row, over its composer, shows
/// (`omp.working.label`), as [`OneLine`]; `None` without one, or while the row
/// only says that the agent works (`Working…`).
#[must_use]
pub fn working_step(doc: &Document) -> Option<String> {
	let label = find_node(doc, doc.get("dock")?, &|n| role(n) == "omp.working.label")?;
	let mut line = OneLine::default();
	let _ = each_text(doc, label, &mut |text: &str| line.push(text));
	let step = line.finish();
	let bare = step.trim_end_matches(['…', '.']);
	(!bare.is_empty() && !bare.eq_ignore_ascii_case("working")).then_some(step)
}

fn current_step(records: &stencil_term::status::Records, doc: Option<&Document>) -> String {
	// 1. Active child OSC 7501 record (most recently updated working child).
	if let Some(child) = records
		.iter()
		.filter(|r| !r.id.is_empty() && r.state == StatusState::Working)
		.last()
	{
		let label = child
			.msg
			.as_deref()
			.or(child.title.as_deref())
			.unwrap_or(&child.id);
		if !label.is_empty() {
			return truncate_words(&strip_markdown(label), 48);
		}
	}
	// 2. Running tool card in the chat's `main` region (newest first).
	if let Some(doc) = doc {
		if let Some(main) = doc.get("main")
			&& let Some(step) = latest_running_tool(doc, main)
		{
			return truncate_words(&step, 48);
		}
		// 3. Working row label.
		if let Some(step) = working_step(doc) {
			return truncate_words(&step, 48);
		}
	}
	// 4. Current OSC 7501 status message.
	if let Some(msg) = records.current().and_then(|r| r.msg.as_deref()) {
		let cleaned = strip_markdown(msg);
		if !cleaned.is_empty() {
			return truncate_words(&cleaned, 48);
		}
	}
	String::new()
}

fn latest_running_tool(doc: &Document, root: &Node) -> Option<String> {
	let mut latest: Option<String> = None;
	fn walk(doc: &Document, node: &Node, latest: &mut Option<String>) {
		if part::omp_tool(node).is_some()
			&& node.props().get("status").and_then(Value::as_str) == Some("running")
		{
			let props = node.props();
			let title = props.get("title").and_then(Value::as_str).unwrap_or("");
			let target = props.get("target").and_then(Value::as_str).unwrap_or("");
			let short_target = target.rsplit('/').next().unwrap_or(target);
			let step = match (title.is_empty(), short_target.is_empty()) {
				(false, false) => format!("{title} {short_target}"),
				(false, true) => title.to_owned(),
				(true, false) => short_target.to_owned(),
				(true, true) => String::new(),
			};
			if !step.is_empty() {
				*latest = Some(step);
			}
		}
		for child in doc.children(node) {
			walk(doc, child, latest);
		}
	}
	walk(doc, root, &mut latest);
	latest
}

fn clean_pane_title(title: &str, app: &str) -> String {
	// Strip leading spinner glyphs (`⠋ `, `⠙ `, etc.) and whitespace.
	let trimmed = title
		.trim()
		.trim_start_matches(|c: char| ('\u{2800}'..='\u{28ff}').contains(&c) || c.is_whitespace());
	if trimmed.is_empty() {
		return String::new();
	}
	// Avoid duplicating bare app names (`omp`, `claude`, `zsh`) or `app · dir`
	// labels.
	if !app.is_empty() && trimmed.eq_ignore_ascii_case(app) {
		return String::new();
	}
	truncate_words(trimmed, 72)
}

fn chat_tokens(doc: &Document) -> Option<u64> {
	// Check latest `omp.turn.usage` node in `main`.
	if let Some(main) = doc.get("main") {
		let mut last_usage: Option<&Node> = None;
		find_last_role(doc, main, "omp.turn.usage", &mut last_usage);
		if let Some(node) = last_usage {
			let text = node_text(doc, node);
			if let Some(t) = parse_usage_tokens(&text) {
				return Some(t);
			}
		}
	}
	// Check dock context tooltip/label (`182K of 200K tokens`).
	if let Some(dock) = doc.get("dock")
		&& let Some(node) = find_node(doc, dock, &|n| {
			n.props()
				.get("title")
				.and_then(Value::as_str)
				.is_some_and(|t| t.contains("tokens"))
		})
		&& let Some(title) = node.props().get("title").and_then(Value::as_str)
		&& let Some(t) = parse_context_used_tokens(title)
	{
		return Some(t);
	}
	None
}

fn find_last_role<'a>(doc: &'a Document, node: &'a Node, target: &str, out: &mut Option<&'a Node>) {
	if role(node) == target {
		*out = Some(node);
	}
	for child in doc.children(node) {
		find_last_role(doc, child, target, out);
	}
}

fn last_turn_receipt(doc: &Document) -> DoneStats {
	let Some(main) = doc.get("main") else {
		return DoneStats::default();
	};
	let children: Vec<&Node> = doc.children(main).collect();
	// Walk only nodes belonging to the latest turn (after the last user prompt).
	let start = children
		.iter()
		.rposition(|n| part::chat(n) == Some(Chat::Prompt))
		.map_or(0, |i| i + 1);
	let mut files = HashSet::default();
	let mut stats = DoneStats::default();
	let mut last_usage: Option<&Node> = None;

	fn collect<'a>(
		doc: &'a Document,
		node: &'a Node,
		files: &mut HashSet<String>,
		stats: &mut DoneStats,
		last_usage: &mut Option<&'a Node>,
	) {
		if role(node) == "omp.turn.usage" {
			*last_usage = Some(node);
		}
		if part::omp_tool(node).is_some()
			&& node.props().get("status").and_then(Value::as_str) == Some("done")
			&& let Some((path, added, removed)) = tool_edit(node)
		{
			files.insert(path);
			stats.added = stats.added.saturating_add(added);
			stats.removed = stats.removed.saturating_add(removed);
		}
		for child in doc.children(node) {
			collect(doc, child, files, stats, last_usage);
		}
	}

	for child in &children[start..] {
		collect(doc, child, &mut files, &mut stats, &mut last_usage);
	}
	stats.files = u16::try_from(files.len()).unwrap_or(u16::MAX);
	if let Some(usage) = last_usage {
		let text = node_text(doc, usage);
		if let Some(t) = parse_usage_tokens(&text) {
			stats.tokens = t;
		}
		if let Some(d) = parse_usage_duration(&text) {
			stats.duration_s = d;
		}
		if let Some(c) = parse_usage_cents(&text) {
			stats.cents = c;
		}
	}
	stats
}

/// Parses a compact count like `182k`, `1.2M`, `9,540` followed by
/// `tok`/`token`/`tokens`.
fn parse_usage_tokens(text: &str) -> Option<u64> {
	let words: Vec<&str> = text
		.split([' ', '·', '\n', '(', ')'])
		.filter(|w| !w.is_empty())
		.collect();
	for pair in words.array_windows::<2>() {
		let [num, unit] = pair;
		let u = unit.to_ascii_lowercase();
		if u == "tokens" || u == "token" || u == "tok" {
			return parse_compact_u64(num);
		}
	}
	None
}

fn parse_context_used_tokens(title: &str) -> Option<u64> {
	// Matches `"Context 45% used\n90K of 200K tokens"`.
	let words: Vec<&str> = title.split_whitespace().collect();
	for win in words.array_windows::<3>() {
		if win[1] == "of" {
			return parse_compact_u64(win[0]);
		}
	}
	None
}

fn parse_compact_u64(raw: &str) -> Option<u64> {
	let s = raw.trim().replace(',', "");
	if s.is_empty() {
		return None;
	}
	let (num, mult) = match s.as_bytes().last().copied() {
		Some(b'k' | b'K') => (&s[..s.len() - 1], 1_000.0_f64),
		Some(b'm' | b'M') => (&s[..s.len() - 1], 1_000_000.0_f64),
		Some(b'b' | b'B') => (&s[..s.len() - 1], 1_000_000_000.0_f64),
		_ => (s.as_str(), 1.0_f64),
	};
	let val: f64 = num.parse().ok()?;
	(val.is_finite() && val >= 0.0).then_some((val * mult).round() as u64)
}

/// Parses a duration like `2.0s`, `42s`, `14m 03s`, `1h 02m` into seconds.
fn parse_usage_duration(text: &str) -> Option<u32> {
	let mut total: f64 = 0.0;
	let mut found = false;
	for part in text.split([' ', '·', '\n', '(', ')']) {
		let p = part.trim();
		if let Some(h) = p.strip_suffix('h')
			&& let Ok(v) = h.parse::<f64>()
		{
			total += v * 3600.0;
			found = true;
		} else if let Some(m) = p.strip_suffix('m')
			&& !p.ends_with("ms")
			&& let Ok(v) = m.parse::<f64>()
		{
			total += v * 60.0;
			found = true;
		} else if let Some(s) = p.strip_suffix('s')
			&& !p.ends_with("ms")
			&& let Ok(v) = s.parse::<f64>()
		{
			total += v;
			found = true;
		}
	}
	(found && total.is_finite() && total >= 0.0).then_some(total.round() as u32)
}

/// Parses a dollar cost like `$0.84` or `$12.50` into whole cents.
fn parse_usage_cents(text: &str) -> Option<u32> {
	for part in text.split([' ', '·', '\n', '(', ')']) {
		if let Some(dollars) = part.trim().strip_prefix('$')
			&& let Ok(v) = dollars.parse::<f64>()
			&& v.is_finite()
			&& v >= 0.0
		{
			return Some((v * 100.0).round() as u32);
		}
	}
	None
}

#[cfg(test)]
mod tests {
	use serde_json::json;
	use stencil_term::Config;

	use super::*;

	#[test]
	fn normalizes_models_and_vendors_across_providers() {
		assert_eq!(
			normalize_model("anthropic/claude-opus-4-5-20251101", "omp"),
			(String::from("anthropic"), String::from("Opus 4.5"))
		);
		assert_eq!(
			normalize_model("claude-sonnet-4-5", "claude"),
			(String::from("anthropic"), String::from("Sonnet 4.5"))
		);
		assert_eq!(
			normalize_model("openai/gpt-5.4-codex", "codex"),
			(String::from("openai"), String::from("GPT-5.4"))
		);
		assert_eq!(
			normalize_model("gemini-2.5-pro-preview", "gemini"),
			(String::from("google"), String::from("Gemini 2.5 Pro"))
		);
		assert_eq!(
			normalize_model("xai/grok-3-mini", ""),
			(String::from("xai"), String::from("Grok 3 Mini"))
		);
		assert_eq!(
			normalize_model("deepseek-r1", ""),
			(String::from("deepseek"), String::from("DeepSeek R1"))
		);
		assert_eq!(
			normalize_model("mistral-large-latest", ""),
			(String::from("mistral"), String::from("Mistral Large"))
		);
		assert_eq!(normalize_model("", "claude"), (String::from("anthropic"), String::new()));
	}

	#[test]
	fn summarizes_markdown_questions_and_short_labels() {
		let raw = "## Session Store\n\nSessions currently live in memory and are lost on restart.\n\n**Which database** should `sessions` use? See [docs](https://example.com).";
		assert_eq!(summarize_question(raw, 80), "Which database should sessions use?");
		assert_eq!(short_question("question", "Which database should sessions use?"), "Which DB?");
		assert_eq!(short_question("permission", "Allow edit to src/main.rs?"), "Edit file?");
		assert_eq!(short_question("permission", "Run bash command cargo test"), "Run cmd?");
		assert_eq!(short_question("plan", "Approve plan"), "Plan?");
		// A lead-in cut that would fall inside a multibyte character.
		assert_eq!(summarize_question("💾 Push now?", 80), "💾 Push now?");
		assert_eq!(short_question("question", "Can💾p release builds today?"), "Can💾p?");
	}

	#[test]
	fn parses_turn_usage_and_receipt_from_chat_surface() {
		let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
		let send = |screen: &mut Screen, verb: &str, body: Value| {
			screen.feed(format!("\x1b_tsp;{verb};{body}\x1b\\").as_bytes());
		};
		send(&mut screen, "o", json!({"id": "s1", "mode": "inline", "role": "omp.session"}));
		send(
			&mut screen,
			"f",
			json!({
				"sf": "s1",
				"s": 1,
				"ops": [
					["add", "main", "s1", null, {"id": "main", "k": "col", "c": [
						{"id": "p1", "k": "col", "p": {"role": "omp.prompt"}},
						{"id": "t1", "k": "tool", "p": {"role": "omp.tool.edit", "status": "done", "target": "src/store.rs:12", "meta": ["+142 −38"]}},
						{"id": "u1", "k": "row", "p": {"role": "omp.turn.usage"}, "c": [
							{"id": "u1t", "k": "text", "p": {"text": "14m 03s · 1.2M tokens · $0.84"}}
						]}
					]}],
					["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
						{"id": "m", "k": "text", "p": {"role": "omp.composer.model", "text": "claude-opus-4-5"}}
					]}]
				]
			}),
		);
		let snap = snapshot(&screen, "omp", "Refactor session store", true, 5);
		assert_eq!(snap.vendor, "anthropic");
		assert_eq!(snap.model, "Opus 4.5");
		assert_eq!(snap.title, "Refactor session store");
		assert_eq!(
			snap.done,
			Some(DoneStats {
				added:      142,
				removed:    38,
				files:      1,
				duration_s: 843,
				tokens:     1_200_000,
				cents:      84,
			})
		);
	}
}
