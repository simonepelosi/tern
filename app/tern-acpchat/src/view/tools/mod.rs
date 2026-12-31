//! Tool calls as Tern `tool` nodes in omp's vocabulary: `role
//! "omp.tool.<name>"` (Clawdi's edit detection and the tool icons key on
//! it), `name` picks the layout, and the props and body shapes follow omp's
//! recorded frames.
//!
//! [`node`] dispatches on the call's canonical name (`model::tool_name`) to
//! one renderer per omp shape, each returning a [`Card`] (omp's head props
//! and body); `node` then applies omp's shared rules (`#describeTool` in
//! `tool-execution.ts`): collapse, preview, status, `age` / `took`, the
//! cancelled note, the error body, the non-zero exit. The renderers:
//!
//! | file | shapes |
//! |---|---|
//! | `shell.rs` | `bash`, `proc` |
//! | `search.rs` | `grep`, `glob`, `find` |
//! | `files.rs` | `read` (and read groups), `edit`, `write`, `notebook` |
//! | `agents.rs` | `task`, `ask`, `plan_mode`, `skill`, `agent_control`, `review`, `compaction` |
//! | `web.rs` | `web_search` |
//! | `todo.rs` | `todo`, the turn's [`plan`] |
//! | `generic.rs` | MCP calls and everything else |
//!
//! The helpers below (inputs, structured responses, paths, diffs, file rows,
//! numbered code, notes, JSON trees) are shared by all of them.

mod agents;
mod files;
mod generic;
mod search;
mod shell;
#[cfg(test)]
pub(crate) mod testkit;
mod todo;
mod web;

use std::{
	fmt::Write as _,
	ops::Deref,
	path::{Path, PathBuf},
};

use serde_json::Value;
use stencil_acp::acp;
use stencil_filetype::FileType;
use tern_sdk::ui::{self, BadgeSpec, CodeMark, Hunk, Node, Span, Text, ToolPreview};
pub use todo::{plan, plan_doc};

use super::{Action, Context};
use crate::{
	model::{Attachment, Tool, ToolStatus},
	msg::Msg,
	transcript::{Folds, MAX_NESTING, Transcript},
};

/// What renderers read besides their call: the view context (it derefs to
/// [`Context`]: `cwd`, `now`, `terminal`, …) and the transcript (child calls,
/// folds).
pub struct Cx<'a> {
	/// The view context.
	pub view:       &'a Context<'a>,
	/// The transcript the call is in.
	pub transcript: &'a Transcript,
	/// The active view's folds, separate for native subagent transcripts.
	pub folds:      &'a Folds,
	/// How many cards enclose the call.
	depth:          usize,
}

impl<'a> Deref for Cx<'a> {
	type Target = Context<'a>;

	fn deref(&self) -> &Context<'a> {
		self.view
	}
}

impl<'a> Cx<'a> {
	/// The context of a view's outermost calls.
	pub const fn new(view: &'a Context<'a>, transcript: &'a Transcript, folds: &'a Folds) -> Self {
		Self { view, transcript, folds, depth: 0 }
	}

	/// The nodes of the calls `tool`'s subagents made (Claude children by
	/// `parentToolUseId`, a Codex collab agent's thread), in arrival order.
	/// The innermost card that nests lists all its descendants, each call
	/// before the ones it made; those draw none of their own.
	/// [`Transcript::card_path`] names the same cards.
	pub fn nested(&self, tool: &Tool) -> Vec<Node<Msg>> {
		if self.depth == MAX_NESTING {
			return Vec::new();
		}
		let inner = Cx { depth: self.depth + 1, ..*self };
		let mut nodes = Vec::with_capacity(tool.children.len());
		let mut left: Vec<&String> = tool.children.iter().rev().collect();
		while let Some(id) = left.pop() {
			let Some(call) = self.transcript.tool(id) else {
				continue;
			};
			nodes.push(node(call, &inner));
			if inner.depth == MAX_NESTING {
				left.extend(call.children.iter().rev());
			}
		}
		nodes
	}

	/// The user's fold of node `key`, if they toggled it.
	pub fn fold(&self, key: &str) -> Option<bool> {
		self.folds.get(key)
	}
}

/// How a collapsed body is clamped (`preview`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clamp {
	/// The first lines.
	Lines(u32),
	/// The body stays whole; its own `ansi` / `code` previews clamp
	/// (`preview: "children"`).
	Children,
	/// Nothing shows.
	None,
}

/// How one call presents: omp's head props (`NativeToolHead`) and its view
/// (`NativeToolView`).
struct Card {
	/// The verb (`title`).
	title:       String,
	/// The primary argument (`target`).
	target:      Option<String>,
	/// How the target draws (`targetKind`: `command`, `path`, `pattern`,
	/// `query`, `text`).
	target_kind: &'static str,
	/// `file://` (or `https://`) link of the target (`href`).
	href:        Option<String>,
	/// Short facts after the target (`meta`; plain strings for stats like
	/// `+a −r`, spans for the muted error gist).
	meta:        Vec<Text>,
	/// Head chips (`badges`, with tones).
	badges:      Vec<BadgeSpec>,
	/// The raw command line the head's Copy command copies (`command`).
	command:     Option<String>,
	/// The grammar of the target (`lang`).
	lang:        Option<&'static str>,
	/// A short state note (`note`: `timed out`; `node` sets `cancelled`).
	note:        Option<String>,
	/// The head's tooltip (`intent`).
	intent:      Option<String>,
	/// A non-zero exit code (`exit`; zero is dropped).
	exit:        Option<i32>,
	/// The node's tone (`tone`: `error`, `warning`, `info`).
	tone:        Option<&'static str>,
	/// Never collapsed by default (omp's `open`: todo; `node` also keeps
	/// streaming edits and writes open).
	open:        bool,
	/// No ring (`frame: "inline"`: read, grep, glob, find).
	inline:      bool,
	/// The collapsed clamp; `None`: omp's default (`none` inline, else 10
	/// lines).
	preview:     Option<Clamp>,
	/// The body.
	body:        Vec<Node<Msg>>,
}

impl Card {
	/// A card titled `title` whose target draws as `target_kind`, with
	/// nothing else.
	fn new(title: impl Into<String>, target_kind: &'static str) -> Self {
		Self {
			title: title.into(),
			target: None,
			target_kind,
			href: None,
			meta: Vec::new(),
			badges: Vec::new(),
			command: None,
			lang: None,
			note: None,
			intent: None,
			exit: None,
			tone: None,
			open: false,
			inline: false,
			preview: None,
			body: Vec::new(),
		}
	}
}

/// The head facts of a node that aren't the card's: identity, state, clock.
struct Head<'t> {
	/// The node key (`toolCallId`).
	key:     &'t str,
	/// The canonical name.
	name:    &'t str,
	/// Where it stands.
	status:  ToolStatus,
	/// When it started (wall-clock ms).
	started: u64,
	/// How long it ran, once settled.
	took:    Option<u64>,
}

/// The node key of call `id`'s card. Its own namespace (`tool:<id>`): an
/// agent picks its call ids freely, and one like `b1` or `error` would
/// otherwise collide with the key of a turn's text block or a card's error
/// line and stop the whole chat from rendering.
/// [`super::transcript::tool_node`] builds node ids from it.
pub fn key(id: &str) -> String {
	format!("tool:{id}")
}

/// The `tool` node of one call.
pub fn node(tool: &Tool, cx: &Cx<'_>) -> Node<Msg> {
	let mut card = match tool.name.as_str() {
		"bash" => shell::bash(tool, cx),
		"proc" => shell::proc(tool, cx),
		"grep" => search::grep(tool, cx),
		"glob" => search::glob(tool, cx),
		"find" => search::find(tool, cx),
		"read" => files::read(tool, cx),
		"edit" => files::edit(tool, cx),
		"write" => files::write(tool, cx),
		"notebook" => files::notebook(tool, cx),
		"web_search" => web::web_search(tool, cx),
		"task" => agents::task(tool, cx),
		"ask" => agents::ask(tool, cx),
		"plan_mode" => agents::plan_mode(tool, cx),
		"skill" => agents::skill(tool, cx),
		"agent_control" => agents::agent_control(tool, cx),
		"review" => agents::review(tool, cx),
		"compaction" => agents::compaction(tool, cx),
		"todo" => todo::todo(tool, cx),
		_ => generic::generic(tool, cx),
	};
	if tool.status == ToolStatus::Error && card.body.is_empty() {
		let message = error_message(tool).unwrap_or_else(|| {
			stencil_i18n::tr!("view_tools_mod.tool_failed", tool = card.title.as_str())
		});
		fail(&mut card, &message);
	}
	// Calls nested under a call that isn't an agent card (fast-agent's
	// agents-as-tools) follow its body; `task` draws its own.
	if tool.name != "task" {
		card.body.extend(cx.nested(tool));
	}
	let streams = matches!(tool.name.as_str(), "edit" | "write") && !tool.status.settled();
	card.open |= streams;
	let head = Head {
		key:     &tool.id,
		name:    &tool.name,
		status:  tool.status,
		started: tool.started,
		took:    tool.took,
	};
	finish(card, &head, cx)
}

/// One node for a run of consecutive file reads (omp's read group): keyed by
/// the first read, `files::read_group` draws it. `reads` is non-empty.
pub fn reads(reads: &[&Tool], cx: &Cx<'_>) -> Node<Msg> {
	let first = reads[0];
	let status = if reads.iter().any(|t| t.status == ToolStatus::Error) {
		ToolStatus::Error
	} else if reads.iter().any(|t| t.status == ToolStatus::Cancelled) {
		ToolStatus::Cancelled
	} else if reads.iter().any(|t| !t.status.settled()) {
		ToolStatus::Running
	} else {
		ToolStatus::Done
	};
	let took = status.settled().then(|| {
		reads
			.iter()
			.map(|t| (t.started + t.took.unwrap_or(0)).saturating_sub(first.started))
			.max()
			.unwrap_or(0)
	});
	let card = files::read_group(reads, cx);
	let head = Head { key: &first.id, name: "read", status, started: first.started, took };
	finish(card, &head, cx)
}

/// Makes `card` a failure showing `message` (omp's `errorView` /
/// `inlineErrorView`): error tone; inline cards carry the first line after
/// `—` in their meta and the body only when that cut it short, others carry
/// it as an `omp.tool.error` body.
fn fail(card: &mut Card, message: &str) {
	card.tone = Some("error");
	let full = message.trim();
	let full = if full.is_empty() { "failed" } else { full };
	if !card.inline {
		card.body.push(error_text(full));
		return;
	}
	let first = full.lines().next().unwrap_or("").trim();
	let gist = if first.chars().count() > 120 {
		let cut: String = first.chars().take(119).collect();
		format!("{cut}…")
	} else {
		first.to_owned()
	};
	card
		.meta
		.push(Text::from(Span::new(format!("— {gist}")).style("muted")));
	if gist != full {
		card.body.push(error_text(full));
	}
}

/// The node: `card`'s head and body under omp's shared rules.
fn finish(card: Card, head: &Head<'_>, cx: &Cx<'_>) -> Node<Msg> {
	let status = head.status;
	let has_body = !card.body.is_empty();
	let toggle_key = head.key.to_owned();
	let mut n = ui::tool(head.name)
		.key(key(head.key))
		.role(format!("omp.tool.{}", head.name))
		.title(card.title)
		.status(status.name())
		.frame(if card.inline { "inline" } else { "card" })
		.collapsible(has_body)
		.on_toggle(move |collapsed| {
			Msg::Transcript(Action::Toggle { key: toggle_key.clone(), collapsed })
		});
	if let Some(target) = card.target.filter(|t| !t.is_empty()) {
		n = n.target(target).target_kind(card.target_kind);
	}
	if let Some(href) = card.href {
		n = n.href(href);
	}
	if !card.meta.is_empty() {
		n = n.meta(card.meta);
	}
	if !card.badges.is_empty() {
		n = n.badges(card.badges);
	}
	if let Some(command) = card.command {
		n = n.prop("command", command);
	}
	if let Some(lang) = card.lang {
		n = n.prop("lang", lang);
	}
	let note = card.note.or_else(|| {
		(status == ToolStatus::Cancelled)
			.then(|| stencil_i18n::tr!("view_tools_mod.cancelled").into_owned())
	});
	if let Some(note) = note {
		n = n.note(note);
	}
	if let Some(intent) = card.intent {
		n = n.intent(intent);
	}
	if let Some(tone) = card.tone {
		n = n.tone(tone);
	}
	if has_body {
		n = n.collapsed(cx.fold(head.key).unwrap_or(!card.open));
		let preview = card.preview.unwrap_or(if card.inline {
			Clamp::None
		} else {
			Clamp::Lines(10)
		});
		n = match preview {
			Clamp::Lines(lines) => n.preview(ToolPreview::Lines(lines)),
			Clamp::Children => n.prop("preview", "children"),
			Clamp::None => n.prop("preview", "none"),
		};
	}
	if let Some(exit) = card.exit.filter(|&c| c != 0) {
		n = n.exit(i64::from(exit));
	}
	if status.settled() {
		n = n.took(head.took.unwrap_or(0));
	} else {
		n = n.age(i64::try_from(cx.now.saturating_sub(head.started)).unwrap_or(i64::MAX));
	}
	// When it began, on the clock replies' `at` read: a run of work is timed
	// from its first step's start to its last one's end.
	n.prop("at", head.started).children(card.body).into()
}

// ---------------------------------------------------------------------------
// The call's data
// ---------------------------------------------------------------------------

/// The call's raw input; Codex's `{arguments}` wrapper (dynamic and MCP
/// calls) and the `{Arguments}` of Antigravity's `call_mcp_tool` unwrapped.
fn args(tool: &Tool) -> Option<&Value> {
	let input = tool.raw_input.as_ref()?;
	let wrapper = if tool.given.as_deref() == Some("call_mcp_tool") {
		"Arguments"
	} else {
		"arguments"
	};
	match input.get(wrapper) {
		Some(inner @ Value::Object(_)) => Some(inner),
		_ => Some(input),
	}
}

/// Field `key` of the call's raw input.
fn input_value<'a>(tool: &'a Tool, key: &str) -> Option<&'a Value> {
	tool.raw_input.as_ref()?.get(key)
}

/// A non-empty string field of the call's raw input.
pub(super) fn input<'a>(tool: &'a Tool, key: &str) -> Option<&'a str> {
	input_value(tool, key)?.as_str().filter(|s| !s.is_empty())
}

/// A number field of the call's raw input.
fn input_u64(tool: &Tool, key: &str) -> Option<u64> {
	input_value(tool, key)?.as_u64()
}

/// A boolean field of the call's raw input.
fn input_bool(tool: &Tool, key: &str) -> Option<bool> {
	input_value(tool, key)?.as_bool()
}

/// Claude's structured result (`_meta.claudeCode.toolResponse`, from its
/// `PostToolUse` hook or a progress beat): `FileReadOutput`, `BashOutput`,
/// the edit's `structuredPatch`, …
fn tool_response(tool: &Tool) -> Option<&Value> {
	tool.meta.get("claudeCode")?.get("toolResponse")
}

/// Claude's non-execution mark (`_meta.claudeCode.nonExecutionKind`:
/// `user-rejected`, …).
fn non_execution(tool: &Tool) -> Option<&str> {
	tool
		.meta
		.get("claudeCode")?
		.get("nonExecutionKind")?
		.as_str()
}

/// The result as text: a string `rawOutput`, else the content's texts
/// (unfenced, joined by newlines); `None` when neither has any.
fn output_text(tool: &Tool) -> Option<String> {
	if let Some(Value::String(s)) = &tool.raw_output
		&& !s.trim().is_empty()
	{
		return Some(s.clone());
	}
	let text = texts(tool).map(unfence).collect::<Vec<_>>().join("\n");
	(!text.trim().is_empty()).then_some(text)
}

/// What a failed call says about its failure: a string `rawOutput`, its
/// `error` (string or `{message}`), the content's text, Claude's
/// `toolResponse.message`; with Claude's wrapping (a code fence,
/// `<tool_use_error>` tags, a leading `Error: `) taken off.
fn error_message(tool: &Tool) -> Option<String> {
	error_found(tool).map(|m| bare_error(&m).to_owned())
}

/// An error message without Claude's wrapping: a fence around all of it,
/// `<tool_use_error>…</tool_use_error>`, a leading `Error: `.
fn bare_error(message: &str) -> &str {
	let mut m = unfence(message).trim();
	if let Some(inner) = m
		.strip_prefix("<tool_use_error>")
		.map(|r| r.strip_suffix("</tool_use_error>").unwrap_or(r))
	{
		m = inner.trim();
	}
	m.strip_prefix("Error: ").unwrap_or(m).trim()
}

/// The raw failure text of [`error_message`].
fn error_found(tool: &Tool) -> Option<String> {
	fn of(v: &Value) -> Option<String> {
		match v {
			Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
			Value::Object(o) => o
				.get("error")
				.and_then(of)
				.or_else(|| o.get("message").and_then(of)),
			_ => None,
		}
	}
	tool
		.raw_output
		.as_ref()
		.and_then(of)
		.or_else(|| {
			let text = texts(tool).map(unfence).collect::<Vec<_>>().join("\n");
			(!text.trim().is_empty()).then_some(text)
		})
		.or_else(|| tool_response(tool).and_then(of))
}

/// ACP's title without the backticks agents wrap commands and paths in.
fn plain_title(tool: &Tool) -> Option<String> {
	let t = tool.title.replace('`', "");
	let t = t.trim();
	(!t.is_empty()).then(|| t.to_owned())
}

/// The texts of the call's `content` items.
fn texts(tool: &Tool) -> impl Iterator<Item = &str> {
	tool.content.iter().filter_map(|c| match c {
		acp::ToolCallContent::Content(acp::Content {
			content: acp::ContentBlock::Text(t), ..
		}) => Some(t.text.as_str()),
		_ => None,
	})
}

/// Text inside a Markdown code fence that wraps all of it, else the text.
fn unfence(text: &str) -> &str {
	let t = text.trim();
	let Some(rest) = t.strip_prefix("```") else {
		return text;
	};
	let Some(body) = rest.strip_suffix("```") else {
		return text;
	};
	body
		.split_once('\n')
		.map_or_default(|(_, b)| b)
		.trim_end_matches('\n')
}

/// The content as omp's generic body: text → `md`, an uploaded image (an
/// `image` item, a link to a local image file) → `image`, other resource
/// links → linked `text`, an embedded resource → `code`.
fn content_body(tool: &Tool) -> Vec<Node<Msg>> {
	let mut out = Vec::new();
	for (i, c) in tool.content.iter().enumerate() {
		let acp::ToolCallContent::Content(c) = c else {
			continue;
		};
		let key = format!("c{i}");
		let node: Node<Msg> = match &c.content {
			acp::ContentBlock::Text(t) if !t.text.trim().is_empty() => {
				ui::md(t.text.as_str()).key(key).into()
			},
			acp::ContentBlock::Image(image) if let Some(blob) = tool.image(i) => ui::image()
				.key(key)
				.blob(blob)
				.alt(image.mime_type.as_str())
				.into(),
			acp::ContentBlock::ResourceLink(link) => match tool.image(i) {
				Some(blob) => ui::image()
					.key(key)
					.blob(blob)
					.alt(link.name.as_str())
					.into(),
				None => ui::text(
					Span::new(link.title.as_deref().unwrap_or(&link.name)).href(link.uri.as_str()),
				)
				.key(key)
				.wrap("word")
				.into(),
			},
			acp::ContentBlock::Resource(res) => match &res.resource {
				acp::EmbeddedResourceResource::TextResourceContents(t) => {
					let mut code = ui::code(t.text.as_str()).key(key);
					if let Some(lang) = lang_of(Path::new(&t.uri)) {
						code = code.lang(lang);
					}
					code.into()
				},
				other => match Attachment::of_resource(other) {
					Some(a) => super::attachment(&a, key),
					None => continue,
				},
			},
			_ => continue,
		};
		out.push(node);
	}
	out
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// `path` absolute (joined onto `cwd` when relative).
fn absolute(path: &Path, cwd: &Path) -> PathBuf {
	if path.is_absolute() {
		path.to_owned()
	} else {
		cwd.join(path)
	}
}

/// omp's `displayPath`: relative to `cwd` when inside it, else with the home
/// directory as `~`.
fn display_path(path: &Path, cwd: &Path) -> String {
	let abs = absolute(path, cwd);
	if let Ok(rel) = abs.strip_prefix(cwd)
		&& !rel.is_empty()
	{
		return rel.to_string_lossy().into_owned();
	}
	if let Some(home) = stencil_os::user::home()
		&& let Ok(rel) = abs.strip_prefix(&home)
	{
		return format!("~/{}", rel.display());
	}
	abs.to_string_lossy().into_owned()
}

/// omp's `fileHref`: the `file://` link of `path` (made absolute against
/// `cwd`).
fn file_href(path: &Path, cwd: &Path) -> String {
	format!("file://{}", absolute(path, cwd).display())
}

/// The path input of a file call (`file_path`, `path`, `notebook_path`,
/// Antigravity's `Path`).
fn path_input(tool: &Tool) -> Option<&str> {
	input(tool, "file_path")
		.or_else(|| input(tool, "path"))
		.or_else(|| input(tool, "notebook_path"))
		.or_else(|| input(tool, "Path"))
}

/// The file the call is about: its first location, else its path input.
fn path_of(tool: &Tool) -> Option<PathBuf> {
	tool
		.locations
		.first()
		.map(|l| l.path.clone())
		.or_else(|| path_input(tool).map(PathBuf::from))
}

/// The line of the call's only location (ACP `locations[].line`, 1-based),
/// when that location is `path` (made absolute against `cwd`).
fn location_line(tool: &Tool, path: &Path, cwd: &Path) -> Option<u32> {
	match tool.locations.as_slice() {
		[one] if absolute(&one.path, cwd) == absolute(path, cwd) => one.line,
		_ => None,
	}
}

/// `href` pointing at `line` (`#L12`), when there is one.
fn line_href(href: String, line: Option<impl std::fmt::Display>) -> String {
	match line {
		Some(line) => format!("{href}#L{line}"),
		None => href,
	}
}

/// The highlight grammar used by tool previews for this file.
pub fn lang_of(path: &Path) -> Option<&'static str> {
	use FileType as F;
	Some(match F::from_path(path)?.syntax() {
		F::C => "c",
		F::Cpp => "cpp",
		F::Css => "css",
		F::Go => "go",
		F::Html | F::Xhtml => "html",
		F::Java => "java",
		F::JavaScript => "javascript",
		F::Json | F::Jsonc | F::Json5 => "json",
		F::Jsx => "jsx",
		F::Markdown | F::Mdx => "markdown",
		F::Python => "python",
		F::Ruby => "ruby",
		F::Rust => "rust",
		F::Shell | F::Bash | F::Zsh => "bash",
		F::Swift => "swift",
		F::Toml => "toml",
		F::TypeScript => "typescript",
		F::Tsx => "tsx",
		F::Yaml => "yaml",
		_ => return None,
	})
}

// ---------------------------------------------------------------------------
// Diffs
// ---------------------------------------------------------------------------

/// The hunks of `old` → `new` (3 lines of context) as a `diff` node's
/// `hunks` (omp's `nativeDiff` shape: `oldStart`, `newStart`, `+`/`-`/` `
/// lines).
fn diff_hunks(old: Option<&str>, new: &str) -> Vec<Hunk> {
	stencil_diff::structured_patch_hunks(old.unwrap_or(""), new, Some(3))
		.into_iter()
		.map(|h| Hunk {
			old_start: Some(u64::from(h.old_start)),
			new_start: Some(u64::from(h.new_start)),
			lines:     h
				.lines
				.into_iter()
				.filter(|l| !l.starts_with('\\'))
				.collect(),
		})
		.collect()
}

/// Added and removed lines of `hunks`.
fn hunk_stats(hunks: &[Hunk]) -> (usize, usize) {
	hunks
		.iter()
		.flat_map(|h| &h.lines)
		.fold((0, 0), |(a, r), l| match l.as_bytes().first() {
			Some(b'+') => (a + 1, r),
			Some(b'-') => (a, r + 1),
			_ => (a, r),
		})
}

/// The `+a −r` head stat (U+2212; both parts always, as Clawdi reads it).
fn diff_meta(added: usize, removed: usize) -> String {
	format!("+{added} −{removed}")
}

/// A unified diff of `old` → `new` from its first hunk on: `@@ -a,b +c,d @@`
/// heads and `+`/`-`/` `-prefixed lines, 3 lines of context.
pub fn diff_text(old: Option<&str>, new: &str) -> String {
	let mut out = String::new();
	for hunk in stencil_diff::structured_patch_hunks(old.unwrap_or(""), new, Some(3)) {
		if !out.is_empty() {
			out.push('\n');
		}
		// Starts are one-based, but a unified head names the line before an
		// empty range.
		let _ = write!(
			out,
			"@@ -{},{} +{},{} @@",
			hunk.old_start - u32::from(hunk.old_lines == 0),
			hunk.old_lines,
			hunk.new_start - u32::from(hunk.new_lines == 0),
			hunk.new_lines
		);
		for line in hunk.lines {
			out.push('\n');
			out.push_str(&line);
		}
	}
	out
}

// ---------------------------------------------------------------------------
// Body pieces
// ---------------------------------------------------------------------------

/// The optional parts of a [`file_row`].
#[derive(Default)]
struct FileRow<'a> {
	/// A quiet suffix after the name (`:13-36`).
	range:  Option<&'a str>,
	/// A count chip and its tooltip.
	chip:   Option<(String, Option<String>)>,
	/// A muted detail after the chip.
	detail: Option<String>,
	/// The name's link.
	href:   Option<String>,
	/// The icon (default `file`, `folder` for a path ending in `/`).
	icon:   Option<&'static str>,
	/// The row's (and icon's) tone.
	tone:   Option<&'static str>,
	/// The node key (default: the path).
	key:    Option<String>,
}

/// omp's `fileRow`: one 22px row (role `omp.tool.file`): icon, the path with
/// a dim directory and a strong name (cut in the middle), a muted range, a
/// count chip, a muted detail.
fn file_row(path: &str, p: FileRow<'_>) -> Node<Msg> {
	let dir = path.ends_with('/');
	let bare = path.strip_suffix('/').unwrap_or(path);
	let cut = bare.rfind('/').map_or_default(|i| i + 1);
	let mut spans = Vec::with_capacity(3);
	if cut > 0 {
		spans.push(Span::new(&bare[..cut]).style("dim"));
	}
	let name = if bare[cut..].is_empty() {
		"…"
	} else {
		&bare[cut..]
	};
	let mut name = Span::new(format!("{name}{}", if dir { "/" } else { "" })).style("strong");
	if let Some(href) = p.href {
		name = name.href(href);
	}
	spans.push(name);
	if let Some(range) = p.range {
		spans.push(Span::new(range).style("muted"));
	}
	let mut icon = ui::icon(p.icon.unwrap_or(if dir { "folder" } else { "file" })).key("icon");
	if let Some(tone) = p.tone {
		icon = icon.tone(tone);
	}
	let mut row = ui::row()
		.key(p.key.unwrap_or_else(|| path.to_owned()))
		.role("omp.tool.file")
		.child(icon)
		.child(
			ui::text(spans)
				.key("path")
				.lines(1_u32)
				.truncate("middle")
				.shrink(1.0)
				.title(path),
		);
	if let Some(tone) = p.tone {
		row = row.tone(tone);
	}
	if let Some((text, title)) = p.chip {
		let mut chip = ui::badge(text).key("chip");
		if let Some(title) = title {
			chip = chip.title(title);
		}
		row = row.child(chip);
	}
	if let Some(detail) = p.detail {
		row = row.child(
			ui::text(Span::new(detail).style("muted"))
				.key("detail")
				.lines(1_u32)
				.truncate("end")
				.shrink(1.0),
		);
	}
	row.into()
}

/// One source line for [`numbered_code`]: its number (`None`: an elision
/// marker), text and whether it is a match.
struct NumLine<'a> {
	/// The line number.
	n:    Option<u64>,
	/// The text.
	text: &'a str,
	/// A match line (marked `accent`).
	mark: bool,
}

/// omp's `numberedCode`: the numbered lines as one `code` (key `c<first>`,
/// matches marked), counting from `start` while the numbers follow each
/// other, else numbered by `nums` (Tern draws a `…` row where they jump
/// unless both sides are matches; elision markers add no line, so they leave
/// a jump). `None` without numbered lines.
fn numbered_code(lines: &[NumLine<'_>], lang: Option<&str>) -> Option<Node<Msg>> {
	let numbered: Vec<(u64, &NumLine<'_>)> = lines.iter().filter_map(|l| Some((l.n?, l))).collect();
	let &(first, _) = numbered.first()?;
	let text: Vec<&str> = numbered.iter().map(|(_, l)| l.text).collect();
	let mut code = ui::code(text.join("\n"))
		.key(format!("c{first}"))
		.numbers(true);
	let nums: Vec<u64> = numbered.iter().map(|&(n, _)| n).collect();
	code = if nums.array_windows().all(|&[a, b]| b == a + 1) {
		code.start(i64::try_from(first).unwrap_or(i64::MAX))
	} else {
		code.nums(nums)
	};
	if let Some(lang) = lang {
		code = code.lang(lang);
	}
	let marks: Vec<CodeMark> = numbered
		.iter()
		.filter(|(_, l)| l.mark)
		.map(|&(line, _)| CodeMark { line, tone: Some("accent".into()), ..CodeMark::default() })
		.collect();
	if !marks.is_empty() {
		code = code.marks(marks);
	}
	Some(code.into())
}

/// omp's grouped search output for one file (`describeGroupedOutput`): a
/// `col` (role `omp.tool.search.file`, key `f:<path>`) of its [`file_row`]
/// (chip: the match count) and its [`numbered_code`].
fn search_file(path: &str, href: Option<String>, lines: &[NumLine<'_>]) -> Node<Msg> {
	let count = lines.iter().filter(|l| l.mark).count();
	let chip = (count > 0)
		.then(|| (count.to_string(), Some(stencil_i18n::tr!("counts.matches", count = count))));
	let row =
		file_row(path, FileRow { chip, href, key: Some("file".to_owned()), ..FileRow::default() });
	let lang = lang_of(Path::new(path));
	ui::col()
		.key(format!("f:{path}"))
		.role("omp.tool.search.file")
		.gap("xs")
		.child(row)
		.children(numbered_code(lines, lang))
		.into()
}

/// omp's `formatArgsInline` with a character budget: `key=value` pairs
/// (strings quoted, cut to 24 characters, newlines escaped; containers as
/// `[N items]` / `{N keys}`) joined by `, ` until `max` characters, then `…`.
/// `None` for no visible arguments (omp hides `i` and `__partialJson`).
fn args_summary(args: &Value, max: usize) -> Option<String> {
	fn scalar(v: &Value) -> String {
		match v {
			Value::String(s) => {
				let escaped = s.replace('\n', "\\n").replace('\t', "\\t");
				if escaped.chars().count() > 24 {
					let cut: String = escaped.chars().take(23).collect();
					format!("\"{cut}…\"")
				} else {
					format!("\"{escaped}\"")
				}
			},
			Value::Array(a) => stencil_i18n::tr!("view_tools_mod.items", count = a.len()),
			Value::Object(o) => stencil_i18n::tr!("view_tools_mod.keys", count = o.len()),
			other => other.to_string(),
		}
	}
	let Value::Object(map) = args else {
		return None;
	};
	let mut out = String::new();
	let mut pairs = 0;
	for (key, value) in map {
		if key == "i" || key == "__partialJson" {
			continue;
		}
		let pair = format!("{key}={}", scalar(value));
		let sep = if pairs > 0 { ", " } else { "" };
		if pairs > 0 && out.chars().count() + sep.len() + pair.chars().count() > max {
			out.push_str(", …");
			break;
		}
		out.push_str(sep);
		out.push_str(&pair);
		pairs += 1;
	}
	(!out.is_empty()).then_some(out)
}

/// omp's `statsText`: a muted `a · b · c` line (role `omp.tool.stats`);
/// `None` without parts.
fn stats_text<S: AsRef<str>>(parts: &[S]) -> Option<Node<Msg>> {
	if parts.is_empty() {
		return None;
	}
	let text = parts
		.iter()
		.map(AsRef::as_ref)
		.collect::<Vec<_>>()
		.join(" · ");
	Some(
		ui::text(Span::new(text).style("muted"))
			.key("stats")
			.wrap("word")
			.role("omp.tool.stats")
			.into(),
	)
}

/// omp's `truncationNotice`: a warning line (role `omp.tool.notice`).
fn notice_text(text: impl Into<String>) -> Node<Msg> {
	ui::text(Span::new(text.into()).style("warning"))
		.key("notice")
		.wrap("word")
		.role("omp.tool.notice")
		.into()
}

/// omp's `noteText`: a wrapped muted line (`(no output)`, `No matches`).
fn note_text(text: impl Into<String>) -> Node<Msg> {
	ui::text(Span::new(text.into()).style("muted"))
		.key("note")
		.wrap("word")
		.into()
}

/// A context line (role `omp.tool.context`): the pattern or prompt a body
/// answers, as spans.
fn context_text(spans: Vec<Span>) -> Node<Msg> {
	ui::text(spans)
		.key("context")
		.wrap("word")
		.role("omp.tool.context")
		.into()
}

/// omp's `errorText`: a JSON `code` block when the message is structured
/// (several lines starting `{` or `[`), else wrapped error text; role
/// `omp.tool.error`.
fn error_text(message: &str) -> Node<Msg> {
	let body = message.trim();
	if body.contains('\n') && body.starts_with(['{', '[']) {
		return ui::code(body)
			.key("error")
			.lang("json")
			.tone("error")
			.role("omp.tool.error")
			.into();
	}
	ui::text(Span::new(body).style("error"))
		.key("error")
		.wrap("word")
		.role("omp.tool.error")
		.into()
}

/// A JSON result as Tern's `json` viewer (key `json`): small containers on
/// one row, larger ones folding to previews.
fn json_view(value: Value) -> Node<Msg> {
	ui::json(value).key("json").into()
}

#[cfg(test)]
mod tests {
	use super::bare_error;

	#[test]
	fn claudes_error_wrapping_comes_off() {
		for raw in [
			"```\n<tool_use_error>File does not exist.</tool_use_error>\n```",
			"<tool_use_error>Error: File does not exist.</tool_use_error>",
			"Error: File does not exist.",
			"File does not exist.",
		] {
			assert_eq!(bare_error(raw), "File does not exist.", "{raw:?}");
		}
	}
}
