//! MCP calls (Claude `mcp__server__tool`, Codex `mcpToolCall` and MCP
//! startup failures) and every call without a shape of its own (Codex
//! dynamic tools, image generation, Claude tools like `ReportFindings`), in
//! omp's MCP shape (`describeMCPCall` / `describeMCPResult`) and default
//! shape (`describeDefaultToolExecution`).
//!
//! Head: title `server/tool` (MCP) or the tool's name (default), target the
//! arguments summary. Body once settled: `(no output)`, a JSON tree of JSON
//! output, else the text as `ansi`; images and links from the content as
//! they come. MCP bodies clamp to 4 lines; a pending MCP call is inline.

use serde_json::Value;
use tern_sdk::ui::{self, Node};

use super::{
	Card, Clamp, Cx, args, args_summary, content_body, json_view, note_text, plain_title, texts,
};
use crate::{model::Tool, msg::Msg};

/// Characters of the head's arguments summary (`MCP_ARGS_SUMMARY_CHARS`).
const ARGS_CHARS: usize = 160;

/// The MCP or default card of `tool`.
pub(super) fn generic(tool: &Tool, _cx: &Cx<'_>) -> Card {
	let mcp = tool
		.name
		.strip_prefix("mcp__")
		.and_then(|rest| rest.split_once("__"));
	let title = match mcp {
		Some((server, name)) => format!("{server}/{name}"),
		// Image generation (Cursor's `generate_image`): role `omp.tool.image`
		// draws the image icon.
		None if tool.name == "image" => {
			stencil_i18n::tr!("view_tools_generic.generate_image").into_owned()
		},
		None => tool
			.given
			.clone()
			.filter(|g| !g.is_empty())
			.or_else(|| plain_title(tool))
			.unwrap_or_else(|| stencil_i18n::tr!("view_tools_generic.tool").into_owned()),
	};
	let mut card = Card::new(title, "text");
	card.target = args(tool)
		.and_then(|a| args_summary(a, ARGS_CHARS))
		.or_else(|| plain_title(tool).filter(|t| *t != card.title));
	if mcp.is_some() {
		card.preview = Some(Clamp::Lines(4));
		card.inline = !tool.status.settled();
		if !tool.status.settled()
			&& let Some(progress) = tool
				.meta
				.get("mcp_output_delta")
				.and_then(|d| d.get("data"))
				.and_then(Value::as_str)
				.filter(|s| !s.is_empty())
		{
			card.note = Some(progress.to_owned());
		}
	}
	if tool.status == crate::model::ToolStatus::Error {
		// `node` shows the failure (omp's `errorText`).
		return card;
	}
	card.body = body(tool);
	if card.body.is_empty() && tool.status.settled() {
		card
			.body
			.push(note_text(stencil_i18n::tr!("view_tools_generic.no_output")));
	}
	card
}

/// The result: rich content (images, links, resources) as omp's generic
/// body; else the output text (Codex MCP `rawOutput.result.content` texts, a
/// string `rawOutput`, the content's texts) as a JSON tree when it is JSON,
/// else `ansi`; else a structured `rawOutput` as a JSON tree unless it is
/// empty (Antigravity's `{}`).
fn body(tool: &Tool) -> Vec<Node<Msg>> {
	let rich = tool.content.iter().any(|c| match c {
		stencil_acp::acp::ToolCallContent::Content(c) => {
			!matches!(c.content, stencil_acp::acp::ContentBlock::Text(_))
		},
		_ => false,
	});
	if rich {
		return content_body(tool);
	}
	let result = tool
		.raw_output
		.as_ref()
		.map(|o| o.get("result").unwrap_or(o));
	let output = match result {
		Some(Value::String(s)) => Some(s.clone()),
		Some(Value::Object(o)) => o.get("content").and_then(Value::as_array).map(|items| {
			items
				.iter()
				.filter_map(|i| i.get("text").and_then(Value::as_str))
				.filter(|t| !t.is_empty())
				.collect::<Vec<_>>()
				.join("\n\n")
		}),
		_ => None,
	}
	.filter(|s| !s.trim().is_empty())
	.or_else(|| {
		let text = texts(tool).collect::<Vec<_>>().join("\n\n");
		(!text.trim().is_empty()).then_some(text)
	});
	if let Some(output) = output {
		let output = output.trim_end();
		if output.starts_with(['{', '['])
			&& let Ok(parsed) = serde_json::from_str::<Value>(output)
		{
			return vec![json_view(parsed)];
		}
		return vec![ui::ansi(output).key("output").into()];
	}
	match result {
		Some(Value::Object(o)) if !o.is_empty() => {
			let shown = o
				.get("structuredContent")
				.unwrap_or(result.unwrap_or(&Value::Null));
			vec![json_view(shown.clone())]
		},
		Some(v @ Value::Array(items)) if !items.is_empty() => vec![json_view(v.clone())],
		_ => Vec::new(),
	}
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};

	use super::super::testkit::{all, apply, end, live, render, tool};

	#[test]
	fn mcp_and_unknown_calls_take_omps_generic_shapes() {
		let mut t = live();
		apply(&mut t, &[
			// Codex mcpToolCall, pending first.
			json!({"sessionUpdate":"tool_call","toolCallId":"item_0004","kind":"execute","title":"mcp.github.search_issues","status":"in_progress","rawInput":{"server":"github","tool":"search_issues","arguments":{"q":"is:open label:bug"}},"_meta":{"is_mcp_tool_call":true}}),
			json!({"sessionUpdate":"tool_call_update","toolCallId":"item_0004","_meta":{"mcp_output_delta":{"data":"searching…"}}}),
		]);
		let nodes = render(&t);
		let pending = tool(&nodes, "item_0004").props();
		assert_eq!(pending["frame"], "inline");
		assert_eq!(pending["note"], "searching…");
		apply(&mut t, &[
			json!({"sessionUpdate":"tool_call_update","toolCallId":"item_0004","status":"completed","rawInput":{"server":"github","tool":"search_issues","arguments":{"q":"is:open label:bug"}},"rawOutput":{"result":{"content":[{"type":"text","text":"[{\"number\":7}]"}]},"error":null}}),
			// Claude MCP failure.
			json!({"sessionUpdate":"tool_call","toolCallId":"toolu_13M","name":"mcp__github__create_issue","rawInput":{"title":"Bug","body":"…"},"status":"pending","title":"mcp__github__create_issue","kind":"other","content":[],"_meta":{"claudeCode":{"toolName":"mcp__github__create_issue"}}}),
			json!({"sessionUpdate":"tool_call_update","toolCallId":"toolu_13M","status":"failed","rawOutput":"Resource not accessible by integration","_meta":{"claudeCode":{"toolName":"mcp__github__create_issue"}}}),
			// Codex dynamic tool.
			json!({"sessionUpdate":"tool_call","toolCallId":"item_0005","name":"open","kind":"execute","title":"open","status":"in_progress","rawInput":{"arguments":{"url":"https://example.com"}}}),
			json!({"sessionUpdate":"tool_call_update","toolCallId":"item_0005","name":"open","status":"completed","content":[{"type":"content","content":{"type":"text","text":"Opened page"}}]}),
			// A Claude tool without a shape, no output.
			json!({"sessionUpdate":"tool_call","toolCallId":"toolu_RF","name":"ReportFindings","rawInput":{},"status":"completed","title":"ReportFindings","kind":"other","content":[],"_meta":{"claudeCode":{"toolName":"ReportFindings"}}}),
			// An Antigravity tool without a shape, an empty object as its result.
			json!({"sessionUpdate":"tool_call","toolCallId":"call_DS","name":"define_subagent","rawInput":{"Name":"critic"},"status":"completed","title":"Run define_subagent","kind":"other","rawOutput":{}}),
			// Antigravity's MCP call (agy 1.6.1).
			json!({"sessionUpdate":"tool_call","toolCallId":"call_MCP","name":"call_mcp_tool","title":"MCP Tool hindsight_recall","kind":"execute","status":"in_progress",
				"rawInput":{"Arguments":{"query":"retry"},"ServerName":"hindsight","ToolName":"hindsight_recall"}}),
			json!({"sessionUpdate":"tool_call_update","toolCallId":"call_MCP","name":"call_mcp_tool","status":"completed",
				"content":[{"type":"content","content":{"type":"text","text":"- Retries back off."}}],"rawOutput":"- Retries back off."}),
			// Another MCP tool's own `Arguments` parameter is no wrapper.
			json!({"sessionUpdate":"tool_call","toolCallId":"toolu_AR","name":"mcp__docs__search","rawInput":{"Arguments":{"query":"retry"},"workspace":"docs"},"status":"completed","title":"mcp__docs__search","kind":"other","content":[],"_meta":{"claudeCode":{"toolName":"mcp__docs__search"}}}),
		]);
		end(&mut t);
		let nodes = render(&t);

		let mcp = tool(&nodes, "item_0004");
		let p = mcp.props();
		assert_eq!(p["role"], "omp.tool.mcp__github__search_issues");
		assert_eq!(p["title"], "github/search_issues");
		assert_eq!(
			(p["target"].clone(), p["targetKind"].clone()),
			(json!("q=\"is:open label:bug\""), json!("text"))
		);
		assert_eq!((p["frame"].clone(), p["preview"].clone()), (json!("card"), json!({"lines": 4})));
		assert_eq!(p.get("note"), None);
		assert_eq!(all(mcp, "json").len(), 1, "JSON output is Tern's JSON viewer");

		let failed = tool(&nodes, "toolu_13M");
		let p = failed.props();
		assert_eq!((p["status"].clone(), p["tone"].clone()), (json!("error"), json!("error")));
		assert_eq!(p["title"], "github/create_issue");
		assert_eq!(p["collapsed"], true, "errors collapse too");
		let roles = all(failed, "text")
			.iter()
			.filter_map(|n| n.props().get("role").and_then(Value::as_str))
			.collect::<Vec<_>>();
		assert_eq!(roles, ["omp.tool.error"]);

		let dynamic = tool(&nodes, "item_0005");
		let p = dynamic.props();
		assert_eq!((p["role"].clone(), p["title"].clone()), (json!("omp.tool.tool"), json!("open")));
		assert_eq!(p["target"], "url=\"https://example.com\"");
		assert_eq!(all(dynamic, "ansi").len(), 1);

		let findings = tool(&nodes, "toolu_RF");
		assert_eq!(findings.props()["title"], "ReportFindings");
		assert_eq!(all(findings, "text").len(), 1, "(no output)");

		let empty = tool(&nodes, "call_DS");
		assert!(all(empty, "json").is_empty(), "`{{}}` is no output, not a JSON tree");
		assert_eq!(all(empty, "text").len(), 1, "(no output)");

		let agy = tool(&nodes, "call_MCP").props();
		assert_eq!(agy["role"], "omp.tool.mcp__hindsight__hindsight_recall");
		assert_eq!(
			(agy["title"].clone(), agy["target"].clone()),
			(json!("hindsight/hindsight_recall"), json!("query=\"retry\""))
		);
		assert_eq!(
			tool(&nodes, "toolu_AR").props()["target"],
			"Arguments={1 key}, workspace=\"docs\""
		);
	}
}
