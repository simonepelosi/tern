//! `tern mcp`: an MCP server over standard input and output whose one tool,
//! `draft_feedback`, lets an agent draft a report to the Tern team.
//!
//! The draft opens in the window showing the pane the server runs in
//! ([`open::draft`]), remote hosts' panes too: the user edits it there and
//! sends or discards it. The server itself never sends anything, and the
//! agent hears only that the draft opened, not what became of it.
//!
//! Chats with ACP agents (`crate::acp`) start it once the user turned it on
//! (Settings › Agents › MCP servers,
//! [`AgentSettings::feedback_mcp`](crate::settings::agents::AgentSettings::feedback_mcp)).
//!
//! It speaks JSON-RPC, one message per line, and needs no more of MCP than
//! `initialize`, `ping`, `tools/list` and `tools/call`.

use std::{
	io::{self, BufRead, Write},
	process::ExitCode,
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
	daemon::open::{self, Feedback},
	report::MAX_MESSAGE,
};

/// The server's name in agents' sessions.
pub const SERVER: &str = "tern-feedback";
/// Its tool.
const TOOL: &str = "draft_feedback";
/// The protocol versions it speaks, newest first; a client asking for
/// another is offered the newest.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// JSON-RPC's error codes.
const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;

/// Serves standard input until it ends.
pub fn main() -> ExitCode {
	if std::env::args_os().len() > 2 {
		stencil_trace::errln!("Usage: tern mcp\n\nServes MCP on standard input and output.");
		return ExitCode::from(2);
	}
	match serve(io::stdin().lock(), io::stdout().lock(), open::draft) {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			stencil_trace::errln!("tern mcp: {error}");
			ExitCode::FAILURE
		},
	}
}

/// Answers each message of `input` on `output`; `draft` opens a draft.
fn serve(
	input: impl BufRead,
	mut output: impl Write,
	mut draft: impl FnMut(Feedback) -> io::Result<()>,
) -> io::Result<()> {
	for line in input.lines() {
		if let Some(reply) = answer(&line?, &mut draft) {
			writeln!(output, "{reply}")?;
			output.flush()?;
		}
	}
	Ok(())
}

/// The reply to message `line`; none to a notification.
fn answer(line: &str, draft: &mut impl FnMut(Feedback) -> io::Result<()>) -> Option<Value> {
	let failed = |id: Value, code: i32, message: &str| {
		Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
	};
	let Ok(message) = serde_json::from_str::<Value>(line) else {
		return failed(Value::Null, PARSE_ERROR, "Not JSON");
	};
	let Some(method) = message["method"].as_str() else {
		return failed(message["id"].clone(), INVALID_REQUEST, "Not a request");
	};
	let id = message.get("id")?.clone();
	let params = &message["params"];
	let result = match method {
		"initialize" => initialize(params),
		"ping" => json!({}),
		"tools/list" => json!({"tools": [tool()]}),
		"tools/call" if params["name"] == TOOL => call(&params["arguments"], draft),
		"tools/call" => return failed(id, INVALID_PARAMS, "Unknown tool"),
		_ => return failed(id, METHOD_NOT_FOUND, "Method not found"),
	};
	Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// The answer to `initialize`.
fn initialize(params: &Value) -> Value {
	let version = VERSIONS
		.into_iter()
		.find(|version| params["protocolVersion"] == *version)
		.unwrap_or(VERSIONS[0]);
	json!({
		"protocolVersion": version,
		"capabilities": {"tools": {}},
		"serverInfo": {"name": SERVER, "version": crate::VERSION},
	})
}

/// The tool as `tools/list` describes it.
fn tool() -> Value {
	json!({
		"name": TOOL,
		"title": "Draft feedback to Tern",
		"description": "Opens a bug report or feature request about Tern (the terminal app this chat \
			runs in) as a draft in its window. Use it only when the user asks to report a problem \
			with Tern or suggest a feature for it. The user edits the draft and decides whether to \
			send it: say it is open for review, never that it was sent.",
		"inputSchema": {
			"type": "object",
			"properties": {
				"kind": {
					"type": "string",
					"enum": ["issue", "feature"],
					"description": "issue: something in Tern went wrong. feature: something Tern should do.",
				},
				"text": {
					"type": "string",
					"description": "The report in plain text, at most 16 KiB of UTF-8. For an issue: what \
						happened, what the user expected and the steps to reproduce it, as far as they \
						are known; don't guess the rest. Leave out secrets, private code and paths, and \
						don't paste the conversation or terminal output. Tern adds its version and the \
						system's details.",
				},
			},
			"required": ["kind", "text"],
			"additionalProperties": false,
		},
		"annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
	})
}

/// The answer to a call of the tool: what went wrong is the agent's to read,
/// so it is a result, not a protocol error.
fn call(arguments: &Value, draft: &mut impl FnMut(Feedback) -> io::Result<()>) -> Value {
	let opened = Feedback::deserialize(arguments)
		.map_err(|error| error.to_string())
		.and_then(|feedback| {
			if feedback.text.trim().is_empty() {
				Err("The text is blank".into())
			} else if feedback.text.len() > MAX_MESSAGE {
				Err("The text exceeds 16 KiB".into())
			} else {
				draft(feedback).map_err(|error| error.to_string())
			}
		});
	let (text, failed) = match opened {
		Ok(()) => (
			"The draft is open in the Tern window for the user to edit, then send or discard. \
			 Nothing has been sent."
				.into(),
			false,
		),
		Err(error) => (error, true),
	};
	json!({"content": [{"type": "text", "text": text}], "isError": failed})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::daemon::open::Topic;

	/// What the server answers `lines`, and the drafts it opened; opening
	/// one fails with `refusal`, if any.
	fn converse(lines: &[&str], refusal: Option<&str>) -> (Vec<Value>, Vec<Feedback>) {
		let mut output = Vec::new();
		let mut drafts = Vec::new();
		serve(lines.join("\n").as_bytes(), &mut output, |feedback| {
			drafts.push(feedback);
			refusal.map_or(Ok(()), |why| Err(io::Error::other(why)))
		})
		.expect("served");
		let replies = String::from_utf8(output)
			.expect("UTF-8")
			.lines()
			.map(|line| serde_json::from_str(line).expect("a reply is one line of JSON"))
			.collect();
		(replies, drafts)
	}

	/// A `tools/call` line with `arguments`.
	fn calling(name: &str, arguments: &Value) -> String {
		json!({
			"jsonrpc": "2.0", "id": 1, "method": "tools/call",
			"params": {"name": name, "arguments": arguments},
		})
		.to_string()
	}

	#[test]
	fn a_client_greets_lists_the_tool_and_opens_a_draft() {
		let call = calling(TOOL, &json!({"kind": "feature", "text": "Tabs\nin \"rows\""}));
		let (replies, drafts) = converse(
			&[
				r#"{"jsonrpc":"2.0","id":"a","method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}"#,
				r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
				r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
				&call,
			],
			None,
		);
		let [hello, list, opened] = replies.as_slice() else {
			panic!("a notification gets no reply: {replies:?}");
		};
		assert_eq!(
			(&hello["id"], &hello["result"]["protocolVersion"]),
			(&json!("a"), &json!("2025-06-18"))
		);
		assert_eq!(list["result"]["tools"][0]["name"], TOOL);
		assert_eq!(opened["result"]["isError"], false);
		assert_eq!(drafts, [Feedback { topic: Topic::Feature, text: "Tabs\nin \"rows\"".into() }]);
	}

	#[test]
	fn an_unknown_protocol_version_is_offered_the_newest() {
		let (replies, _) = converse(
			&[
				r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
			],
			None,
		);
		assert_eq!(replies[0]["result"]["protocolVersion"], VERSIONS[0]);
	}

	#[test]
	fn unusable_arguments_open_nothing_and_say_why() {
		for arguments in [
			json!({"kind": "issue"}),
			json!({"kind": "performance", "text": "slow"}),
			json!({"kind": "issue", "text": " \n"}),
			json!({"kind": "issue", "text": "x".repeat(MAX_MESSAGE + 1)}),
			Value::Null,
		] {
			let (replies, drafts) = converse(&[&calling(TOOL, &arguments)], None);
			assert_eq!(replies[0]["result"]["isError"], true, "{arguments}");
			assert!(drafts.is_empty(), "{arguments}");
		}
	}

	#[test]
	fn a_window_that_opens_no_draft_is_an_error_the_agent_reads() {
		let call = calling(TOOL, &json!({"kind": "issue", "text": "x"}));
		let (replies, _) = converse(&[&call], Some("no Tern window shows this pane"));
		assert_eq!(replies[0]["result"]["isError"], true);
		assert_eq!(replies[0]["result"]["content"][0]["text"], "no Tern window shows this pane");
	}

	#[test]
	fn bad_messages_get_errors_and_the_server_goes_on() {
		let (replies, _) = converse(
			&[
				"{",
				"[]",
				r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#,
				&calling("send_feedback", &json!({})),
				r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#,
			],
			None,
		);
		let codes: Vec<&Value> = replies
			.iter()
			.map(|reply| &reply["error"]["code"])
			.collect();
		assert_eq!(codes, [
			&json!(PARSE_ERROR),
			&json!(INVALID_REQUEST),
			&json!(METHOD_NOT_FOUND),
			&json!(INVALID_PARAMS),
			&Value::Null,
		]);
		assert_eq!(replies[4]["result"], json!({}));
	}
}
