//! Shell shapes in omp's vocabulary: `bash` (Claude `Bash` / `PowerShell`,
//! Codex terminal `commandExecution`, Antigravity `run_command`, user shell
//! commands; omp's `bash.ts`) and `proc` (Claude `BashOutput` / `TaskOutput`
//! / `KillShell` / `KillBash`, Codex `write_stdin`, Antigravity
//! `manage_task`; omp's `proc-render.ts`).
//!
//! Output comes from a client terminal when the agent made one, else the
//! terminal channel the agents stream in `_meta` (`terminal_output` /
//! `terminal_exit`), else Claude's structured `toolResponse` (`stdout`,
//! `stderr`, …), else Antigravity's `rawOutput {output, exit_code}`, else
//! the result text.

use std::path::Path;

use serde_json::Value;
use stencil_acp::acp;
use tern_sdk::ui::{self, BadgeSpec, Node, Span};

use super::{
	Card, Clamp, Cx, absolute, content_body, display_path, error_message, error_text, input,
	input_bool, input_value, note_text, output_text, plain_title, texts, tool_response,
};
use crate::{
	model::{Tool, ToolStatus},
	msg::Msg,
};

/// Titles agents give a shell call before its command is known (Claude's
/// stub, Codex's permission title).
const STUB_TITLES: [&str; 2] = ["Terminal", "Run command"];

/// The input section's collapsed clamp (omp's `RUN_INPUT_PREVIEW_LINES`).
const INPUT_PREVIEW_LINES: u32 = 6;

/// The output section's collapsed tail clamp (omp's `previewLines`).
const OUTPUT_PREVIEW_LINES: u32 = 10;

/// omp's bash (`createShellRenderer`): head `Bash` with the description as
/// a text `target` (and `intent`), the command line as `command` (`cd <dir>
/// &&` when it runs outside the session's directory), `exit` when non-zero,
/// `timed out` note, a `background` badge; body one run box
/// (`col` role `omp.run`, key `run`, `tone` error / warning): the command
/// as `code` (`omp.tool.bash.command`, key `input`, 6-line preview), the
/// output as `ansi` (`omp.tool.bash.output`, key `output`, following its
/// 10-line tail) and the foot row (`omp.run.foot`: state word, elapsed
/// time, facts); result images and a failure's message after the box. The
/// tool previews its children (`preview: "children"`).
pub(super) fn bash(tool: &Tool, cx: &Cx<'_>) -> Card {
	let powershell = tool
		.given
		.as_deref()
		.is_some_and(|g| g.eq_ignore_ascii_case("powershell"));
	let mut card = Card::new(if powershell { "PowerShell" } else { "Bash" }, "text");
	let description = input(tool, "description")
		.or_else(|| input(tool, "toolSummary"))
		.map(str::to_owned);
	card.target.clone_from(&description);
	card.intent = description;
	let command = command_line(tool, cx);
	card.command = Some(command.clone());
	card.preview = Some(Clamp::Children);
	let response = tool_response(tool);
	let field = |key: &str| response.and_then(|r| r.get(key));
	let job = field("backgroundTaskId").and_then(Value::as_str);
	if let Some(job) = job {
		card.badges.push(BadgeSpec {
			text:  "background".into(),
			tone:  None,
			title: Some(stencil_i18n::tr!("view_tools_shell.background_job", job = job)),
		});
	} else if input_bool(tool, "run_in_background") == Some(true) {
		card.badges.push(BadgeSpec {
			text:  "background".into(),
			tone:  None,
			title: Some(stencil_i18n::tr!("view_tools_shell.runs_in_the_background").into_owned()),
		});
	}
	let settled = tool.status.settled();
	let timed_out = settled && field("timedOutAfterMs").is_some_and(|v| !v.is_null());
	if timed_out {
		card.note = Some(stencil_i18n::tr!("view_tools_shell.timeout_notice").into_owned());
		if tool.status == ToolStatus::Error {
			card.tone = Some("warning");
		}
	}
	// Before the command is known there is nothing to box.
	if command_input(tool).is_none() {
		return card;
	}
	let run = run(tool, cx);
	card.exit = run.exit;
	let mut output = run.output.as_str();
	// Claude leads a failure's output with `Exit code N`; the foot says it.
	if let Some(code) = run.exit.filter(|&c| c != 0)
		&& let Some(rest) = output.strip_prefix(&format!("Exit code {code}"))
	{
		output = rest.trim_start_matches(['\r', '\n']);
	}
	// Claude's persisted-output notice moves to the foot facts.
	let mut notice = None;
	let trimmed = output.trim_end();
	let (head, last) = trimmed.rsplit_once('\n').unwrap_or(("", trimmed));
	if let Some(inner) = last.strip_circumfix("[Output truncated", ']') {
		notice = Some(stencil_i18n::tr!("view_tools_shell.output_truncated", detail = inner));
		output = head;
	}
	let output = output.trim_end();
	let failed = run.exit.is_some_and(|c| c != 0) || tool.status == ToolStatus::Error;
	let mut code = ui::code(command.trim_end())
		.key("input")
		.role("omp.tool.bash.command")
		.wrap(true);
	if !powershell {
		code = code.lang("bash");
	}
	let mut boxed: Vec<Node<Msg>> = vec![
		code
			.prop("preview", serde_json::json!({ "lines": INPUT_PREVIEW_LINES }))
			.into(),
	];
	if !output.trim().is_empty() {
		boxed.push(
			ui::ansi(output)
				.key("output")
				.role("omp.tool.bash.output")
				.follow(true)
				.preview(OUTPUT_PREVIEW_LINES)
				.into(),
		);
	}
	let started = tool.status != ToolStatus::Pending || !output.is_empty();
	if started {
		let state = if !settled {
			if job.is_some() {
				(stencil_i18n::tr!("view_tools_shell.in_background").into_owned(), "pending")
			} else {
				(stencil_i18n::tr!("view_tools_shell.running").into_owned(), "pending")
			}
		} else if timed_out {
			(stencil_i18n::tr!("view_tools_shell.timed_out").into_owned(), "warning")
		} else if tool.status == ToolStatus::Cancelled {
			(stencil_i18n::tr!("view_tools_shell.cancelled").into_owned(), "muted")
		} else if let Some(code) = run.exit.filter(|&c| c != 0) {
			(stencil_i18n::tr!("view_tools_shell.exit_code", code = code), "error")
		} else if tool.status == ToolStatus::Error {
			(stencil_i18n::tr!("view_tools_shell.failed").into_owned(), "error")
		} else if job.is_some() {
			(stencil_i18n::tr!("view_tools_shell.in_background").into_owned(), "pending")
		} else {
			(stencil_i18n::tr!("view_tools_shell.done").into_owned(), "success")
		};
		let mut foot: Vec<Node<Msg>> = vec![
			ui::text(vec![Span::new(state.0)])
				.role("omp.run.state")
				.prop("tone", state.1)
				.into(),
		];
		if !settled {
			let age = i64::try_from(cx.now.saturating_sub(tool.started)).unwrap_or(i64::MAX);
			foot.push(ui::elapsed().role("omp.run.time").age(age).into());
		} else if let Some(took) = tool.took {
			foot.push(
				ui::elapsed()
					.role("omp.run.time")
					.age(i64::try_from(took).unwrap_or(i64::MAX))
					.stopped(took)
					.into(),
			);
		}
		let mut facts: Vec<Span> = Vec::new();
		let interpretation = field("returnCodeInterpretation").and_then(Value::as_str);
		for (text, style) in job
			.map(|j| (stencil_i18n::tr!("view_tools_shell.job", id = j), "muted"))
			.into_iter()
			.chain(interpretation.map(|t| (t.to_owned(), "muted")))
			.chain(notice.map(|t| (t, "warning")))
		{
			if !facts.is_empty() {
				facts.push(Span::new(" · ").style("muted"));
			}
			facts.push(Span::new(text).style(style));
		}
		if !facts.is_empty() {
			foot.push(ui::text(facts).role("omp.run.facts").into());
		}
		boxed.push(
			ui::row()
				.key("foot")
				.role("omp.run.foot")
				.prop("gap", "sm")
				.prop("align", "center")
				.children(foot)
				.into(),
		);
	}
	let mut run_box = ui::col().key("run").role("omp.run").prop("gap", "none");
	if timed_out {
		run_box = run_box.prop("tone", "warning");
	} else if failed {
		run_box = run_box.prop("tone", "error");
	}
	card.body.push(run_box.children(boxed).into());
	if run.images {
		card.body.extend(content_body(tool));
	}
	if tool.status == ToolStatus::Error
		&& output.trim().is_empty()
		&& let Some(message) = error_message(tool)
	{
		card.tone = Some("error");
		card.body.push(error_text(&message));
	}
	card
}

/// omp's proc views (`describeProcRead` / `describeProcWrite`): Codex
/// `write_stdin` is `Proc stdin` over the process's command and log; Claude's
/// `KillShell` / `KillBash` is `Proc kill` · the shell id; `BashOutput` /
/// `TaskOutput` is `Proc` · the job id with its state, the job row and its
/// log (`omp.tool.proc.log`, following while the job runs).
pub(super) fn proc(tool: &Tool, cx: &Cx<'_>) -> Card {
	match tool
		.given
		.as_deref()
		.map(str::to_ascii_lowercase)
		.as_deref()
	{
		Some("write_stdin") => stdin(tool, cx),
		Some("killshell" | "killbash") => kill(tool),
		Some("manage_task") if input(tool, "Action") == Some("kill") => kill(tool),
		_ => job(tool),
	}
}

/// Codex `write_stdin`: input to a running unified-exec process (its stdin
/// echoes into the output).
fn stdin(tool: &Tool, cx: &Cx<'_>) -> Card {
	let mut card =
		Card::new(stencil_i18n::tr!("view_tools_shell.proc_stdin").into_owned(), "command");
	card.target = Some(command_line(tool, cx));
	card.lang = Some("bash");
	let run = run(tool, cx);
	card.exit = run.exit;
	let output = run.output.trim_end();
	if !output.trim().is_empty() {
		card.body.push(
			ui::ansi(output)
				.key("log")
				.role("omp.tool.proc.log")
				.follow(run.running)
				.into(),
		);
	}
	card
}

/// Claude `KillShell` / `KillBash`, Antigravity's `manage_task` kill.
fn kill(tool: &Tool) -> Card {
	let mut card = Card::new(stencil_i18n::tr!("view_tools_shell.proc_kill").into_owned(), "text");
	card.target = job_id(tool);
	if tool.status == ToolStatus::Done {
		card.tone = Some("warning");
		let said = texts(tool).collect::<Vec<_>>().join("\n");
		let message = tool_response(tool)
			.and_then(|r| r.get("message"))
			.and_then(Value::as_str)
			.map(str::to_owned)
			.or_else(|| (!said.trim().is_empty()).then_some(said))
			.or_else(|| output_text(tool));
		if let Some(message) = message.filter(|m| !m.trim().is_empty()) {
			card.body.push(preview(message.trim()));
		}
	}
	card
}

/// Claude `BashOutput` / `TaskOutput`, Antigravity's other `manage_task`
/// actions: a background job's state and log.
fn job(tool: &Tool) -> Card {
	let mut card = Card::new(stencil_i18n::tr!("view_tools_shell.proc").into_owned(), "text");
	card.target = job_id(tool);
	if tool.status == ToolStatus::Error {
		return card;
	}
	let Some(job) = JobState::of(tool) else {
		return card;
	};
	if let Some(status) = &job.status {
		card.meta.push(status.clone().into());
	}
	if let Some(retrieval) = job.retrieval.as_ref().filter(|r| *r != "success") {
		card.meta.push(retrieval.clone().into());
	}
	card.exit = job.exit;
	if job.kind.is_some() || job.label.is_some() {
		let id = card.target.clone().unwrap_or_default();
		let mut label = Vec::new();
		if let Some(kind) = &job.kind {
			label.push(Span::new(kind.clone()).style("accent"));
			label.push(Span::new(" "));
		}
		label.push(Span::new(id.clone()).style("toolOutput"));
		let mut item = ui::item(label).key(id);
		if let Some(text) = &job.label {
			item = item.detail(Span::new(text.clone()).style("muted"));
		}
		if let Some(tone) = job.status.as_deref().map(job_tone) {
			item = item.tone(tone);
		}
		card.body.push(ui::list().key("job").child(item).into());
	}
	let running = job.status.as_deref() == Some("running") || !tool.status.settled();
	let log = job.log.trim_end();
	if !log.trim().is_empty() {
		card.body.push(
			ui::ansi(log)
				.key("log")
				.role("omp.tool.proc.log")
				.follow(running)
				.into(),
		);
	} else if tool.status.settled() && tool.status != ToolStatus::Cancelled {
		card
			.body
			.push(note_text(stencil_i18n::tr!("view_tools_shell.no_output")));
	}
	card
}

/// What a `BashOutput` / `TaskOutput` result says about the job.
#[derive(Default)]
struct JobState {
	/// Its state (`running`, `completed`, `failed`, `killed`).
	status:    Option<String>,
	/// Whether the read got the output (`success`, `timeout`, `not_ready`).
	retrieval: Option<String>,
	/// Its exit code.
	exit:      Option<i32>,
	/// Its type (`local_bash`, `local_agent`, …).
	kind:      Option<String>,
	/// Its description.
	label:     Option<String>,
	/// What it printed.
	log:       String,
}

impl JobState {
	/// The job from Claude's structured result (`TaskOutput`'s
	/// `{retrieval_status, task}` or `BashOutput`'s `{status, exitCode,
	/// stdout, stderr}`), else from the result text's tags (`<status>`,
	/// `<exit_code>`, `<stdout>`, …), else the text as the log.
	fn of(tool: &Tool) -> Option<Self> {
		if let Some(response) = tool_response(tool).filter(|r| r.is_object()) {
			let task = response.get("task").filter(|t| t.is_object());
			let src = task.unwrap_or(response);
			let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
			let log = match text(src, "output") {
				Some(out) => out,
				None => [text(src, "stdout"), text(src, "stderr")]
					.into_iter()
					.flatten()
					.filter(|s| !s.is_empty())
					.collect::<Vec<_>>()
					.join("\n"),
			};
			return Some(Self {
				status: text(src, "status"),
				retrieval: text(response, "retrieval_status"),
				exit: ["exitCode", "exit_code"]
					.into_iter()
					.find_map(|k| src.get(k)?.as_i64())
					.and_then(|c| i32::try_from(c).ok()),
				kind: text(src, "task_type"),
				label: text(src, "description").or_else(|| text(src, "command")),
				log,
			});
		}
		let out = output_text(tool)?;
		let status = tag(&out, "status").map(str::to_owned);
		if status.is_none() && tag(&out, "output").is_none() && tag(&out, "stdout").is_none() {
			return Some(Self { log: out, ..Self::default() });
		}
		let log = match tag(&out, "output") {
			Some(log) => log.to_owned(),
			None => [tag(&out, "stdout"), tag(&out, "stderr")]
				.into_iter()
				.flatten()
				.filter(|s| !s.is_empty())
				.collect::<Vec<_>>()
				.join("\n"),
		};
		Some(Self {
			status,
			retrieval: tag(&out, "retrieval_status").map(str::to_owned),
			exit: tag(&out, "exit_code").and_then(|c| c.trim().parse().ok()),
			kind: tag(&out, "task_type").map(str::to_owned),
			label: tag(&out, "description").map(str::to_owned),
			log,
		})
	}
}

/// The trimmed text inside `<name>…</name>` in `text`.
fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
	let open = format!("<{name}>");
	let close = format!("</{name}>");
	let start = text.find(&open)? + open.len();
	let end = start + text[start..].find(&close)?;
	Some(text[start..end].trim_matches(['\r', '\n']))
}

/// omp's `jobTone`.
fn job_tone(status: &str) -> &'static str {
	match status {
		"failed" => "error",
		"killed" | "cancelled" => "warning",
		"running" => "info",
		_ => "success",
	}
}

/// The job or shell id a proc call names; Antigravity's `TaskId` without
/// its `<session>/` lead.
fn job_id(tool: &Tool) -> Option<String> {
	["bash_id", "shell_id", "task_id", "id"]
		.into_iter()
		.find_map(|k| input(tool, k))
		.or_else(|| input(tool, "TaskId").and_then(|id| id.rsplit('/').next()))
		.map(str::to_owned)
}

/// omp's `quotedPreview`: a muted wrapped line (role `omp.tool.proc.preview`).
fn preview(text: &str) -> Node<Msg> {
	ui::text(Span::new(text).style("muted"))
		.key("preview")
		.wrap("word")
		.role("omp.tool.proc.preview")
		.into()
}

/// What a shell call printed, how it exited, whether it still runs, and
/// whether its result is images instead (Claude's image output).
struct Run {
	/// The output.
	output:  String,
	/// The exit code, once it exited.
	exit:    Option<i32>,
	/// Still running (the output follows its tail).
	running: bool,
	/// The result is image content.
	images:  bool,
}

/// The call's output: a client terminal's, else the `_meta` terminal
/// channel's, else Claude's `stdout` / `stderr` (joined like its terminal
/// channel joins them), else Antigravity's ([`command_result`]), else the
/// result text unless it failed (a failure's text is the error `node`
/// shows).
fn run(tool: &Tool, cx: &Cx<'_>) -> Run {
	let running = !tool.status.settled();
	let client = tool.content.iter().find_map(|c| match c {
		acp::ToolCallContent::Terminal(t) => (cx.terminal)(&t.terminal_id.0),
		_ => None,
	});
	if let Some((output, exit, running)) = client {
		return Run { output, exit, running, images: false };
	}
	let exit = tool.term.as_ref().and_then(|t| t.exit);
	if let Some(buf) = tool.term.as_ref().filter(|t| !t.output().is_empty()) {
		return Run { output: buf.output().to_owned(), exit, running, images: false };
	}
	if let Some(response) = tool_response(tool) {
		let part = |key: &str| {
			response
				.get(key)
				.and_then(Value::as_str)
				.filter(|s| !s.is_empty())
		};
		let output = [part("stdout"), part("stderr")]
			.into_iter()
			.flatten()
			.collect::<Vec<_>>()
			.join("\n");
		if !output.is_empty() {
			return Run { output, exit, running, images: false };
		}
	}
	if !tool.images.is_empty() {
		return Run { output: String::new(), exit, running, images: true };
	}
	if let Some((output, exit)) = command_result(tool) {
		return Run { output: output.to_owned(), exit, running, images: false };
	}
	let output = if tool.term.is_none() && tool.status != ToolStatus::Error {
		output_text(tool).unwrap_or_default()
	} else {
		String::new()
	};
	Run { output, exit, running, images: false }
}

/// Antigravity's `run_command` result (`rawOutput {output, exit_code}`): the
/// output after its `Command output:` line (none after `No output from the
/// command.`), and the exit code unless the command was killed (`-1`). The
/// lines before (`Duration: 8s`, `Command exited with code N.`) restate the
/// run box's foot.
fn command_result(tool: &Tool) -> Option<(&str, Option<i32>)> {
	let raw = tool.raw_output.as_ref()?;
	let text = raw.get("output")?.as_str()?;
	let exit = raw
		.get("exit_code")?
		.as_i64()
		.and_then(|c| i32::try_from(c).ok())
		.filter(|&c| c >= 0);
	let output = match text.split_once("Command output:\n") {
		Some((_, output)) => output,
		None if text.ends_with("No output from the command.") => "",
		None => text,
	};
	Some((output, exit))
}

/// The command input: `command` (a string or Codex's argv), Antigravity's
/// `CommandLine`.
fn command_input(tool: &Tool) -> Option<&Value> {
	input_value(tool, "command").or_else(|| input_value(tool, "CommandLine"))
}

/// omp's `formatBashCommandText`: `cd <dir> && <command>` when the call runs
/// outside the session's directory (Codex `rawInput.cwd` /
/// `terminal_info.cwd`, Antigravity `Cwd`), the command with Codex's `bash
/// -lc` wrapper removed; `…` before the command is known.
fn command_line(tool: &Tool, cx: &Cx<'_>) -> String {
	let command = match command_input(tool) {
		Some(Value::String(s)) if !s.trim().is_empty() => Some(unwrap_shell(s).to_owned()),
		Some(Value::Array(argv)) => {
			let argv: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
			match argv.as_slice() {
				[shell, flag, script] if is_shell(shell) && matches!(*flag, "-lc" | "-c") => {
					Some((*script).to_owned())
				},
				_ if !argv.is_empty() => Some(argv.join(" ")),
				_ => None,
			}
		},
		_ => None,
	}
	.or_else(|| plain_title(tool).filter(|t| !STUB_TITLES.contains(&t.as_str())))
	.unwrap_or_else(|| "…".to_owned());
	let cwd = input(tool, "cwd")
		.or_else(|| input(tool, "Cwd"))
		.or_else(|| {
			tool
				.meta
				.get("terminal_info")
				.and_then(|i| i.get("cwd"))
				.and_then(Value::as_str)
				.filter(|s| !s.is_empty())
		});
	match cwd.map(Path::new) {
		Some(dir) if absolute(dir, cx.cwd) != cx.cwd => {
			format!("cd {} && {command}", display_path(dir, cx.cwd))
		},
		_ => command,
	}
}

/// Whether `program` is a POSIX shell (`bash`, `/bin/zsh`, …).
fn is_shell(program: &str) -> bool {
	matches!(program.rsplit('/').next(), Some("bash" | "zsh" | "sh"))
}

/// `script` of `bash -lc 'script'` (Codex's command wrapper), else
/// `command`.
fn unwrap_shell(command: &str) -> &str {
	let t = command.trim();
	let Some((program, rest)) = t.split_once(' ') else {
		return t;
	};
	if !is_shell(program) {
		return t;
	}
	let Some(script) = rest
		.trim_start()
		.strip_prefix("-lc ")
		.or_else(|| rest.trim_start().strip_prefix("-c "))
	else {
		return t;
	};
	let script = script.trim();
	for q in ['\'', '"'] {
		if let Some(inner) = script.strip_circumfix(q, q) {
			return inner;
		}
	}
	script
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};

	use super::super::testkit::{CWD, all, apply, live, render, tool};

	/// One shell case: updates, the call id, and what its node must show.
	struct Case {
		name:    &'static str,
		updates: Vec<Value>,
		id:      &'static str,
		props:   Vec<(&'static str, Value)>,
		absent:  Vec<&'static str>,
		/// `(kind, role, follow)` of the body's first node.
		body:    Option<(&'static str, &'static str, Option<bool>)>,
		/// Text the first `ansi` must equal.
		output:  Option<&'static str>,
	}

	fn claude_bash() -> Vec<Value> {
		vec![
			json!({"_meta":{"claudeCode":{"toolName":"Bash"},"terminal_info":{"terminal_id":"toolu_01B"}},
				"toolCallId":"toolu_01B","sessionUpdate":"tool_call","name":"Bash",
				"rawInput":{},"status":"pending","title":"Terminal","kind":"execute",
				"content":[{"type":"terminal","terminalId":"toolu_01B"}]}),
			json!({"_meta":{"claudeCode":{"toolName":"Bash"}},"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update",
				"rawInput":{"command":"npm test","description":"Run unit tests","timeout":120000},
				"title":"npm test","kind":"execute","content":[{"type":"terminal","terminalId":"toolu_01B"}]}),
			json!({"_meta":{"terminal_output":{"terminal_id":"toolu_01B","data":"PASS src/a.test.ts\nTests: 3 passed"}},
				"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update"}),
			json!({"_meta":{"claudeCode":{"toolName":"Bash"},"terminal_exit":{"terminal_id":"toolu_01B","exit_code":0,"signal":null}},
				"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update","status":"completed",
				"content":[{"type":"terminal","terminalId":"toolu_01B"}]}),
			json!({"_meta":{"claudeCode":{"toolName":"Bash","toolResponse":{"stdout":"PASS src/a.test.ts\nTests: 3 passed","stderr":"","interrupted":false,"isImage":false,"noOutputExpected":false}}},
				"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update"}),
		]
	}

	fn codex_exec() -> Vec<Value> {
		vec![
			json!({"sessionUpdate":"tool_call","toolCallId":"item_0001","name":"exec_command","kind":"execute","title":"npm test","status":"in_progress","content":[{"type":"terminal","terminalId":"item_0001"}],"rawInput":{"command":"npm test","cwd":"/work/repo"},"_meta":{"terminal_info":{"cwd":"/work/repo","terminal_id":"item_0001"}}}),
			json!({"sessionUpdate":"tool_call_update","toolCallId":"item_0001","_meta":{"terminal_output":{"data":"> repo@1.0.0 test\n> vitest\n\n","terminal_id":"item_0001"}}}),
			json!({"sessionUpdate":"tool_call_update","toolCallId":"item_0001","name":"exec_command","status":"completed","_meta":{"terminal_output":{"data":"PASS  src/a.test.ts\n","terminal_id":"item_0001"},"terminal_exit":{"exit_code":0,"signal":null,"terminal_id":"item_0001"}}}),
		]
	}

	fn cases() -> Vec<Case> {
		let bash = claude_bash();
		let codex = codex_exec();
		vec![
			Case {
				name:    "claude bash settled (8.1)",
				updates: bash.clone(),
				id:      "toolu_01B",
				props:   vec![
					("role", json!("omp.tool.bash")),
					("name", json!("bash")),
					("title", json!("Bash")),
					("target", json!("Run unit tests")),
					("targetKind", json!("text")),
					("command", json!("npm test")),
					("intent", json!("Run unit tests")),
					("status", json!("done")),
					("frame", json!("card")),
					("collapsed", json!(true)),
					("preview", json!("children")),
				],
				absent:  vec!["exit", "note", "badges", "age", "lang"],
				body:    Some(("col", "omp.run", None)),
				output:  Some("PASS src/a.test.ts\nTests: 3 passed"),
			},
			Case {
				name:    "claude bash running follows",
				updates: bash[..3].to_vec(),
				id:      "toolu_01B",
				props:   vec![("status", json!("pending")), ("command", json!("npm test"))],
				absent:  vec!["took"],
				body:    Some(("col", "omp.run", None)),
				output:  None,
			},
			Case {
				name:    "claude bash stub before input",
				updates: bash[..1].to_vec(),
				id:      "toolu_01B",
				props:   vec![("command", json!("…")), ("collapsible", json!(false))],
				absent:  vec!["intent", "target"],
				body:    None,
				output:  None,
			},
			Case {
				name:    "claude bash failure: exit chip, output without the exit line",
				updates: vec![
					bash[0].clone(),
					bash[1].clone(),
					json!({"_meta":{"terminal_output":{"terminal_id":"toolu_01B","data":"Exit code 1\nFAIL src/a.test.ts"}},
						"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update"}),
					json!({"_meta":{"claudeCode":{"toolName":"Bash"},"terminal_exit":{"terminal_id":"toolu_01B","exit_code":1,"signal":null}},
						"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update","status":"failed",
						"content":[{"type":"terminal","terminalId":"toolu_01B"}]}),
				],
				id:      "toolu_01B",
				props:   vec![("status", json!("error")), ("exit", json!(1))],
				absent:  vec!["tone"],
				body:    Some(("col", "omp.run", None)),
				output:  Some("FAIL src/a.test.ts"),
			},
			Case {
				name:    "claude bash timed out, backgrounded",
				updates: vec![
					bash[0].clone(),
					bash[1].clone(),
					json!({"_meta":{"claudeCode":{"toolName":"Bash","toolResponse":{"stdout":"","stderr":"","interrupted":false,"backgroundTaskId":"b7x","timedOutAfterMs":120000}},"terminal_exit":{"terminal_id":"toolu_01B","exit_code":null,"signal":null}},
						"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update","status":"failed"}),
				],
				id:      "toolu_01B",
				props:   vec![
					("note", json!("timed out")),
					("tone", json!("warning")),
					("badges", json!([{"text":"background","title":"Backgrounded as job b7x"}])),
				],
				absent:  vec!["exit"],
				body:    Some(("col", "omp.run", None)),
				output:  None,
			},
			Case {
				name:    "claude bash permission denied (8.18 call, 8.17 result)",
				updates: vec![
					json!({"sessionUpdate":"tool_call","toolCallId":"toolu_17D","name":"Bash","status":"pending",
						"rawInput":{"command":"rm -rf *","description":"Clean"},"title":"rm -rf *","kind":"execute",
						"content":[{"type":"terminal","terminalId":"toolu_17D"}]}),
					json!({"sessionUpdate":"tool_call_update","toolCallId":"toolu_17D","status":"failed",
						"content":[{"type":"content","content":{"type":"text","text":"Permission denied: Blocked by rule: Bash(rm -rf *)"}}],
						"_meta":{"claudeCode":{"toolName":"Bash","toolResponse":{"decisionReasonType":"rule","decisionReason":"Blocked by rule: Bash(rm -rf *)","message":"Blocked by rule: Bash(rm -rf *)"}}}}),
				],
				id:      "toolu_17D",
				props:   vec![
					("status", json!("error")),
					("tone", json!("error")),
					("command", json!("rm -rf *")),
					("target", json!("Clean")),
				],
				absent:  vec!["exit"],
				body:    Some(("col", "omp.run", None)),
				output:  None,
			},
			Case {
				name:    "codex exec_command (13.1): cwd prefix, streamed output",
				updates: codex,
				id:      "item_0001",
				props:   vec![
					("role", json!("omp.tool.bash")),
					("title", json!("Bash")),
					("command", json!("cd /work/repo && npm test")),
					("status", json!("done")),
					("preview", json!("children")),
				],
				absent:  vec!["exit", "intent", "target"],
				body:    Some(("col", "omp.run", None)),
				output:  Some("> repo@1.0.0 test\n> vitest\n\nPASS  src/a.test.ts"),
			},
			Case {
				name:    "codex exec_command running in the session cwd",
				updates: vec![
					json!({"sessionUpdate":"tool_call","toolCallId":"item_0009","name":"exec_command","kind":"execute","title":"cargo build","status":"in_progress","content":[{"type":"terminal","terminalId":"item_0009"}],"rawInput":{"command":"/bin/zsh -lc 'cargo build'","cwd":CWD},"_meta":{"terminal_info":{"cwd":CWD,"terminal_id":"item_0009"}}}),
					json!({"sessionUpdate":"tool_call_update","toolCallId":"item_0009","_meta":{"terminal_output":{"data":"Compiling app\n","terminal_id":"item_0009"}}}),
				],
				id:      "item_0009",
				props:   vec![("command", json!("cargo build")), ("status", json!("running"))],
				absent:  vec!["took"],
				body:    Some(("col", "omp.run", None)),
				output:  Some("Compiling app"),
			},
			Case {
				name:    "codex user shell failing: exit chip, no output note",
				updates: vec![
					json!({"sessionUpdate":"tool_call","toolCallId":"item_0010","kind":"execute","title":"false","status":"in_progress","content":[{"type":"terminal","terminalId":"item_0010"}],"rawInput":{"command":"false","cwd":CWD},"_meta":{"terminal_info":{"cwd":CWD,"terminal_id":"item_0010"}}}),
					json!({"sessionUpdate":"tool_call_update","toolCallId":"item_0010","status":"failed","_meta":{"terminal_exit":{"exit_code":2,"signal":null,"terminal_id":"item_0010"}}}),
				],
				id:      "item_0010",
				props:   vec![
					("role", json!("omp.tool.bash")),
					("exit", json!(2)),
					("status", json!("error")),
				],
				absent:  vec!["tone"],
				body:    Some(("col", "omp.run", None)),
				output:  None,
			},
			Case {
				name:    "codex write_stdin is a proc stdin",
				updates: vec![
					json!({"sessionUpdate":"tool_call","toolCallId":"item_0011","name":"write_stdin","kind":"execute","title":"python3","status":"in_progress","content":[{"type":"terminal","terminalId":"item_0011"}],"rawInput":{"command":"python3","cwd":CWD},"_meta":{"terminal_info":{"cwd":CWD,"terminal_id":"item_0011"}}}),
					json!({"sessionUpdate":"tool_call_update","toolCallId":"item_0011","_meta":{"terminal_output":{"data":"\nprint(1)\n","terminal_id":"item_0011"}}}),
					json!({"sessionUpdate":"tool_call_update","toolCallId":"item_0011","_meta":{"terminal_output":{"data":"1\n","terminal_id":"item_0011"}}}),
				],
				id:      "item_0011",
				props:   vec![
					("role", json!("omp.tool.proc")),
					("title", json!("Proc stdin")),
					("target", json!("python3")),
					("targetKind", json!("command")),
					("status", json!("running")),
				],
				absent:  vec![],
				body:    Some(("ansi", "omp.tool.proc.log", Some(true))),
				output:  Some("\nprint(1)\n1"),
			},
			Case {
				name:    "claude BashOutput (tagged text)",
				updates: vec![
					json!({"_meta":{"claudeCode":{"toolName":"BashOutput"}},"toolCallId":"toolu_20O","sessionUpdate":"tool_call","name":"BashOutput",
						"rawInput":{"bash_id":"bash_1"},"status":"pending","title":"BashOutput","kind":"other"}),
					json!({"_meta":{"claudeCode":{"toolName":"BashOutput"}},"toolCallId":"toolu_20O","sessionUpdate":"tool_call_update","status":"completed",
						"rawOutput":"<status>running</status>\n\n<stdout>\nwatching…\nbuilt in 3ms\n</stdout>\n\n<timestamp>2026-10-09T02:00:00Z</timestamp>",
						"content":[{"type":"content","content":{"type":"text","text":"<status>running</status>"}}]}),
				],
				id:      "toolu_20O",
				props:   vec![
					("role", json!("omp.tool.proc")),
					("title", json!("Proc")),
					("target", json!("bash_1")),
					("meta", json!(["running"])),
					("status", json!("done")),
				],
				absent:  vec!["exit"],
				body:    Some(("ansi", "omp.tool.proc.log", Some(true))),
				output:  Some("watching…\nbuilt in 3ms"),
			},
			Case {
				name:    "claude TaskOutput (structured): job row, exit, log",
				updates: vec![
					json!({"_meta":{"claudeCode":{"toolName":"TaskOutput"}},"toolCallId":"toolu_21T","sessionUpdate":"tool_call","name":"TaskOutput",
						"rawInput":{"task_id":"b7x","block":true},"status":"pending","title":"TaskOutput","kind":"other"}),
					json!({"_meta":{"claudeCode":{"toolName":"TaskOutput","toolResponse":{"retrieval_status":"success","task":{"task_id":"b7x","task_type":"local_bash","status":"failed","description":"npm run e2e","output":"1 failing\n","exitCode":1}}}},
						"toolCallId":"toolu_21T","sessionUpdate":"tool_call_update","status":"completed"}),
				],
				id:      "toolu_21T",
				props:   vec![
					("target", json!("b7x")),
					("meta", json!(["failed"])),
					("exit", json!(1)),
				],
				absent:  vec![],
				body:    Some(("list", "", None)),
				output:  Some("1 failing"),
			},
			Case {
				name:    "claude KillShell",
				updates: vec![
					json!({"_meta":{"claudeCode":{"toolName":"KillShell"}},"toolCallId":"toolu_22K","sessionUpdate":"tool_call","name":"KillShell",
						"rawInput":{"shell_id":"bash_1"},"status":"pending","title":"KillShell","kind":"other"}),
					json!({"_meta":{"claudeCode":{"toolName":"KillShell"}},"toolCallId":"toolu_22K","sessionUpdate":"tool_call_update","status":"completed",
						"rawOutput":"{\"message\":\"Successfully killed shell: bash_1 (npm run dev)\",\"shell_id\":\"bash_1\"}",
						"content":[{"type":"content","content":{"type":"text","text":"Successfully killed shell: bash_1 (npm run dev)"}}]}),
				],
				id:      "toolu_22K",
				props:   vec![
					("role", json!("omp.tool.proc")),
					("title", json!("Proc kill")),
					("target", json!("bash_1")),
					("tone", json!("warning")),
				],
				absent:  vec![],
				body:    Some(("text", "omp.tool.proc.preview", None)),
				output:  None,
			},
			Case {
				name:    "antigravity run_command: the output after its preamble, the exit code",
				updates: vec![
					json!({"sessionUpdate":"tool_call","toolCallId":"call_RC","name":"run_command","status":"in_progress","kind":"execute","title":"ls /nonexistent",
						"rawInput":{"CommandLine":"ls /nonexistent","WaitMsBeforeAsync":5000,"toolSummary":"List a missing directory"}}),
					json!({"sessionUpdate":"tool_call_update","toolCallId":"call_RC","name":"run_command","status":"completed","kind":"execute","title":"ls /nonexistent",
						"rawInput":{"CommandLine":"ls /nonexistent","WaitMsBeforeAsync":5000,"toolSummary":"List a missing directory"},
						"rawOutput":{"output":"Duration: 2s\nCommand exited with code 1.\n\nCommand output:\nls: /nonexistent: No such file or directory\r\n","exit_code":1},
						"content":[{"type":"content","content":{"type":"text","text":"Duration: 2s\nCommand exited with code 1.\n\nCommand output:\nls: /nonexistent: No such file or directory\r\n"}}]}),
				],
				id:      "call_RC",
				props:   vec![
					("role", json!("omp.tool.bash")),
					("command", json!("ls /nonexistent")),
					("target", json!("List a missing directory")),
					("exit", json!(1)),
				],
				absent:  vec![],
				body:    Some(("col", "omp.run", None)),
				output:  Some("ls: /nonexistent: No such file or directory"),
			},
			Case {
				name:    "antigravity run_command killed: no exit code",
				updates: vec![
					json!({"sessionUpdate":"tool_call","toolCallId":"call_RK","name":"run_command","status":"in_progress","kind":"execute","title":"sleep 30",
						"rawInput":{"CommandLine":"sleep 30","WaitMsBeforeAsync":500,"toolSummary":"Sleep"}}),
					json!({"sessionUpdate":"tool_call_update","toolCallId":"call_RK","name":"run_command","status":"failed","kind":"execute","title":"sleep 30",
						"rawInput":{"CommandLine":"sleep 30","WaitMsBeforeAsync":500,"toolSummary":"Sleep"},
						"rawOutput":{"output":"Command was terminated by signal or canceled.\n\nNo output from the command.","exit_code":-1},
						"content":[{"type":"content","content":{"type":"text","text":"Command was terminated by signal or canceled.\n\nNo output from the command."}}]}),
				],
				id:      "call_RK",
				props:   vec![("status", json!("error")), ("command", json!("sleep 30"))],
				absent:  vec!["exit"],
				body:    Some(("col", "omp.run", None)),
				output:  None,
			},
			Case {
				name:    "antigravity manage_task kill",
				updates: vec![
					json!({"sessionUpdate":"tool_call","toolCallId":"call_MT","name":"manage_task","status":"in_progress","kind":"other","title":"Run manage_task",
						"rawInput":{"Action":"kill","TaskId":"3a5c61df/task-16"}}),
					json!({"sessionUpdate":"tool_call_update","toolCallId":"call_MT","name":"manage_task","status":"completed","kind":"other","title":"Run manage_task",
						"rawInput":{"Action":"kill","TaskId":"3a5c61df/task-16"}}),
				],
				id:      "call_MT",
				props:   vec![
					("role", json!("omp.tool.proc")),
					("title", json!("Proc kill")),
					("target", json!("task-16")),
				],
				absent:  vec![],
				body:    None,
				output:  None,
			},
		]
	}

	/// `node` as JSON: its kind, props and children (closures dropped).
	fn shape(node: &tern_sdk::ui::Node<crate::msg::Msg>) -> Value {
		let mut out = serde_json::Map::new();
		out.insert("kind".into(), json!(node.kind()));
		for (k, v) in node.props() {
			out.insert(k.clone(), v.clone());
		}
		let children: Vec<Value> = node.child_nodes().iter().map(shape).collect();
		if !children.is_empty() {
			out.insert("children".into(), json!(children));
		}
		Value::Object(out)
	}

	/// The `omp.run` box of call `id` after `updates`, and what follows it.
	fn run_box(updates: &[Value], id: &str) -> Vec<Value> {
		let mut t = live();
		apply(&mut t, updates);
		let nodes = render(&t);
		let n = tool(&nodes, id);
		n.child_nodes().iter().map(shape).collect()
	}

	#[test]
	fn finished_run_box() {
		let body = run_box(&claude_bash(), "toolu_01B");
		assert_eq!(body.len(), 1, "{body:?}");
		let b = &body[0];
		assert_eq!(b["key"], json!("run"));
		assert_eq!(b["gap"], json!("none"));
		assert!(b.get("tone").is_none());
		let parts = b["children"].as_array().cloned().unwrap_or_default();
		assert_eq!(parts.len(), 3, "{parts:?}");
		assert_eq!(parts[0]["kind"], json!("code"));
		assert_eq!(parts[0]["key"], json!("input"));
		assert_eq!(parts[0]["role"], json!("omp.tool.bash.command"));
		assert_eq!(parts[0]["text"], json!("npm test"));
		assert_eq!(parts[0]["lang"], json!("bash"));
		assert_eq!(parts[0]["wrap"], json!(true));
		assert_eq!(parts[0]["preview"], json!({"lines": 6}));
		assert_eq!(parts[1]["key"], json!("output"));
		assert_eq!(parts[1]["follow"], json!(true));
		assert_eq!(parts[1]["preview"], json!({"lines": 10}));
		let foot = &parts[2];
		assert_eq!(foot["role"], json!("omp.run.foot"));
		let foot = foot["children"].as_array().cloned().unwrap_or_default();
		assert_eq!(foot[0]["role"], json!("omp.run.state"));
		assert_eq!(foot[0]["tone"], json!("success"));
		assert_eq!(foot[0]["spans"][0]["t"], json!("Done"));
		assert_eq!(foot[1]["role"], json!("omp.run.time"));
		assert_eq!(foot[1]["age"], foot[1]["stopped"]);
	}

	#[test]
	fn failed_run_box() {
		let bash = claude_bash();
		let updates = [
			bash[0].clone(),
			bash[1].clone(),
			json!({"_meta":{"terminal_output":{"terminal_id":"toolu_01B","data":"Exit code 1\nFAIL src/a.test.ts\n[Output truncated: 2KB]"}},
				"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update"}),
			json!({"_meta":{"claudeCode":{"toolName":"Bash"},"terminal_exit":{"terminal_id":"toolu_01B","exit_code":1,"signal":null}},
				"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update","status":"failed",
				"content":[{"type":"terminal","terminalId":"toolu_01B"}]}),
		];
		let body = run_box(&updates, "toolu_01B");
		let b = &body[0];
		assert_eq!(b["tone"], json!("error"));
		let parts = b["children"].as_array().cloned().unwrap_or_default();
		assert_eq!(parts[1]["text"], json!("FAIL src/a.test.ts"));
		let foot = parts[2]["children"].as_array().cloned().unwrap_or_default();
		assert_eq!(foot[0]["spans"][0]["t"], json!("exit 1"));
		assert_eq!(foot[0]["tone"], json!("error"));
		let facts = foot.last().cloned().unwrap_or_default();
		assert_eq!(facts["role"], json!("omp.run.facts"));
		assert_eq!(facts["spans"][0]["t"], json!("Output truncated: 2KB"));
	}

	#[test]
	fn timed_out_box_warns_and_names_job() {
		let bash = claude_bash();
		let updates = [
			bash[0].clone(),
			bash[1].clone(),
			json!({"_meta":{"claudeCode":{"toolName":"Bash","toolResponse":{"stdout":"","stderr":"","backgroundTaskId":"b7x","timedOutAfterMs":120000}},"terminal_exit":{"terminal_id":"toolu_01B","exit_code":null,"signal":null}},
				"toolCallId":"toolu_01B","sessionUpdate":"tool_call_update","status":"failed"}),
		];
		let body = run_box(&updates, "toolu_01B");
		let b = &body[0];
		assert_eq!(b["tone"], json!("warning"));
		let parts = b["children"].as_array().cloned().unwrap_or_default();
		assert_eq!(parts.len(), 2, "no output section: {parts:?}");
		let foot = parts[1]["children"].as_array().cloned().unwrap_or_default();
		assert_eq!(foot[0]["spans"][0]["t"], json!("Timed out"));
		assert_eq!(foot.last().map(|f| f["spans"][0]["t"].clone()), Some(json!("job b7x")));
	}

	#[test]
	fn shell_shapes() {
		for case in cases() {
			let mut t = live();
			apply(&mut t, &case.updates);
			let nodes = render(&t);
			let n = tool(&nodes, case.id);
			let props = n.props();
			for (key, want) in &case.props {
				assert_eq!(props.get(*key), Some(want), "{}: prop {key} in {props:?}", case.name);
			}
			for key in &case.absent {
				assert!(!props.contains_key(*key), "{}: unexpected {key} in {props:?}", case.name);
			}
			let first = n.child_nodes().first();
			match case.body {
				None => assert!(first.is_none(), "{}: unexpected body", case.name),
				Some((kind, role, follow)) => {
					let first = first.unwrap_or_else(|| panic!("{}: no body", case.name));
					assert_eq!(first.kind(), kind, "{}", case.name);
					let got = first
						.props()
						.get("role")
						.and_then(Value::as_str)
						.unwrap_or("");
					assert_eq!(got, role, "{}", case.name);
					if let Some(follow) = follow {
						assert_eq!(first.props().get("follow"), Some(&json!(follow)), "{}", case.name);
					}
				},
			}
			if let Some(output) = case.output {
				let ansi = all(n, "ansi");
				let text = ansi
					.first()
					.and_then(|a| a.props().get("text"))
					.and_then(Value::as_str);
				assert_eq!(text, Some(output), "{}", case.name);
			}
		}
	}
}
