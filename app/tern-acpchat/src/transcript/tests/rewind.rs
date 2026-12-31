//! What a rewind keeps: where the agent's own session is cut, and what goes
//! along to a new one when it can't be.

use super::*;

fn done() -> End {
	End::Response(json!({"stopReason": "end_turn"}))
}

/// A finished call `id` that ran `command` and printed `output`.
fn ran(id: &str, command: &str, output: &str) -> Value {
	json!({"sessionUpdate": "tool_call", "toolCallId": id, "name": "Bash", "title": "Run it",
		"kind": "execute", "status": "completed", "rawInput": {"command": command},
		"content": [{"type": "content", "content": {"type": "text", "text": output}}]})
}

/// An image as sent, `data` its base64.
fn image(data: &str) -> acp::ContentBlock {
	acp::ContentBlock::Image(acp::ImageContent::new(data, "image/png"))
}

/// A chat whose first prompt took along `files` and whose answer is `updates`,
/// rewound to the prompt after it.
fn rewound(files: Vec<acp::ContentBlock>, updates: Vec<Value>) -> Transcript {
	let mut t = Transcript::new();
	t.submit("first", 0, 1_000);
	t.keep_files(files);
	for update in updates {
		apply(&mut t, update, 1_100);
	}
	t.end_turn(done(), 1_200);
	let kept = t.items().len();
	t.submit("second", 0, 2_000);
	t.end_turn(done(), 2_100);
	t.start_session(kept);
	t
}

/// The text of the first of `blocks`.
fn history(blocks: &[acp::ContentBlock]) -> &str {
	match blocks.first() {
		Some(acp::ContentBlock::Text(history)) => &history.text,
		other => panic!("no text: {other:?}"),
	}
}

#[test]
fn a_new_session_gets_the_calls_with_their_results_and_the_attachments() {
	let notes = acp::TextResourceContents::new("buy milk", "file:///work/notes.txt");
	let files = vec![
		acp::ContentBlock::Text(acp::TextContent::new("first")),
		image("QUFB"),
		acp::ContentBlock::Resource(acp::EmbeddedResource::new(
			acp::EmbeddedResourceResource::TextResourceContents(notes),
		)),
	];
	let shot = json!({"sessionUpdate": "tool_call", "toolCallId": "shot", "title": "Screenshot",
		"status": "completed", "content": [{"type": "content", "content":
			{"type": "image", "data": "QkJC", "mimeType": "image/jpeg"}}]});
	let edit = json!({"sessionUpdate": "tool_call", "toolCallId": "edit", "title": "Edit a.rs",
		"kind": "edit", "status": "failed",
		"content": [{"type": "diff", "path": "/work/a.rs", "oldText": "one", "newText": "two"}]});
	let t = rewound(files, vec![ran("ls", "ls", "a.rs\nb.rs"), shot, edit, said("Two files.")]);

	let sent = brought(&t, usize::MAX);
	let text = history(&sent);
	let at = |what: &str| {
		text
			.find(what)
			.unwrap_or_else(|| panic!("no {what} in {text}"))
	};
	let order = [
		at("User: \"first\""),
		at("buy milk"),
		at("{\"command\":\"ls\"}"),
		at("a.rs\\nb.rs"),
		at("Screenshot"),
		at("\"error\""),
		at("+++ /work/a.rs\\ntwo"),
		at("Assistant: \"Two files.\""),
	];
	assert!(order.is_sorted(), "{text}");
	assert!(!text.contains("second") && !text.contains("left out"), "{text}");
	// The newest attachment goes first, each named where it belongs.
	assert_eq!(&sent[1..], [
		acp::ContentBlock::Image(acp::ImageContent::new("QkJC", "image/jpeg")),
		image("QUFB"),
	]);
	let (png, jpeg) = (at("\"attached\":2,\"type\":\"image/png\""), at("\"attached\":1,\"type\""));
	assert!(png < jpeg, "{text}");

	// An agent without images hears that there were some.
	let caps = acp::PromptCapabilities::new();
	let images = ext::ImageLimits::default();
	let carry = Carry { room: usize::MAX, caps: &caps, images, terminal: &|_: &str| None };
	let sent = t.rewind_context(&carry);
	assert_eq!(sent.len(), 1);
	assert!(history(&sent).contains("{\"type\":\"image/png\",\"left out\":true}"));
}

#[test]
fn what_a_client_terminal_printed_is_its_calls_result() {
	let call = json!({"sessionUpdate": "tool_call", "toolCallId": "run", "title": "make",
		"kind": "execute", "status": "completed",
		"content": [{"type": "terminal", "terminalId": "term-1"}]});
	let t = rewound(Vec::new(), vec![call]);
	let caps = acp::PromptCapabilities::new();
	let printed = |id: &str| (id == "term-1").then(|| "all built".to_owned());
	let images = ext::ImageLimits::default();
	let carry = Carry { room: usize::MAX, caps: &caps, images, terminal: &printed };
	let sent = t.rewind_context(&carry);
	assert!(history(&sent).contains("\"result\":\"all built\""));
}

#[test]
fn long_results_are_cut_and_the_oldest_calls_go_before_any_message() {
	let log = |n: usize| format!("start {n} {} end {n}", "\"line\"\n".repeat(20_000));
	let mut updates = Vec::new();
	for n in 0..40 {
		updates.push(said(&format!("step {n}.")));
		updates.push(ran(&format!("call{n}"), &format!("run {n}"), &log(n)));
	}
	let t = rewound(Vec::new(), updates);

	let sent = brought(&t, usize::MAX);
	let text = history(&sent);
	assert!(text.len() < 300_000, "{} bytes", text.len());
	assert!((0..40).all(|n| text.contains(&format!("step {n}."))));
	assert!(text.contains("start 39 ") && text.contains(" end 39") && text.contains("<truncated "));
	assert!(!text.contains("start 0 "));
	let calls = text.matches("Tool: ").count();
	assert!(text.contains(&format!("({} tool calls and attachments are left out.)", 40 - calls)));

	// What the agent reads bounds all of it.
	for room in [600, 3_000, 40_000] {
		let sent = brought(&t, room);
		let text = history(&sent);
		assert!(text.len() < room + 200, "{} of {room}", text.len());
		assert!(text.contains("step 39."));
	}
}

/// The agent replays the first prompt of a session that took over another's
/// conversation with that conversation in front.
#[test]
fn a_replayed_rewind_shows_only_the_prompt_and_can_be_rewound_again() {
	let t = rewound(vec![image("QUFB")], vec![ran("ls", "ls", "a.rs"), said("One file.")]);
	let sent = brought(&t, usize::MAX);
	let mut loaded = Transcript::new();
	loaded.push(Entry::Welcome);
	let edited = acp::ContentBlock::Text(acp::TextContent::new("edited"));
	for block in sent.iter().chain([&edited]) {
		// Not every agent stores whom a block is for.
		let mut content = serde_json::to_value(block).expect("a block");
		if let Some(content) = content.as_object_mut() {
			content.remove("annotations");
		}
		let update =
			json!({"sessionUpdate": "user_message_chunk", "messageId": "u1", "content": content});
		apply(&mut loaded, update, 3_000);
	}
	assert_eq!(loaded.user_text(1), Some("edited"));

	assert_eq!(loaded.rewind_point(1, false, None), Some(Rewind::WithContext(1)));
	loaded.start_session(1);
	let again = brought(&loaded, usize::MAX);
	let text = history(&again);
	assert!(text.contains("User: \"first\"") && text.contains("Assistant: \"One file.\""), "{text}");
	assert!(text.contains("\"result\":\"a.rs\"") && !text.contains("edited"), "{text}");
	// A chat of its own takes none of it along.
	loaded.start_session(0);
	loaded.submit("new", 0, 4_000);
	assert_eq!(loaded.rewind_point(1, false, None), Some(Rewind::Start));
}

#[test]
fn old_attachments_make_room_for_new_ones() {
	let mut t = Transcript::new();
	let blob = acp::BlobResourceContents::new("A".repeat(5 << 20), "file:///work/plan.pdf");
	let pdf = acp::ContentBlock::Resource(acp::EmbeddedResource::new(
		acp::EmbeddedResourceResource::BlobResourceContents(blob),
	));
	for (text, file) in [("old", pdf), ("new", image(&"B".repeat(5 << 20)))] {
		t.submit(text, 0, 1_000);
		t.keep_files([file]);
		t.end_turn(done(), 1_100);
	}
	let kept = t.items().len();
	t.start_session(kept);
	let sent = brought(&t, usize::MAX);
	assert_eq!(sent.len(), 2);
	assert!(matches!(sent[1], acp::ContentBlock::Image(_)));
	assert!(history(&sent).contains("file:///work/plan.pdf"), "still named");
}

/// A turn stopped after a call has its last message before the call.
#[test]
fn a_fork_never_drops_the_calls_after_the_last_message() {
	let cursor = |id: &str, at| ext::Cursor { id: id.to_owned(), at };
	let mut t = Transcript::new();
	t.submit("first", 0, 1_000);
	let mut answer = said("Let me look.");
	answer["messageId"] = json!("msg_1");
	apply(&mut t, answer, 1_100);
	apply(&mut t, ran("call_1", "ls", "a.rs"), 1_150);
	t.end_turn(End::Response(json!({"stopReason": "cancelled"})), 1_200);
	t.submit("second", 0, 2_000);
	t.end_turn(done(), 2_100);

	assert_eq!(t.rewind_point(2, true, Some(Cut::Message)), Some(Rewind::WithContext(2)));
	assert!(matches!(t.rewind_point(2, true, Some(Cut::Turn)), Some(Rewind::At(Fork::Answer(_)))));
	// A cursor before the call would drop it as well.
	t.cursor(cursor("early", ext::Anchor::AfterMessage("msg_1".to_owned())));
	assert_eq!(t.rewind_point(2, true, None), Some(Rewind::WithContext(2)));
	// Two are after it: the later one is after the unanswered second prompt.
	for id in ["before:second", "before:third"] {
		t.cursor(cursor(id, ext::Anchor::AfterTool("call_1".to_owned())));
	}
	t.submit("third", 0, 3_000);
	let at = |id: &str| Some(Rewind::At(Fork::Cursor(id.to_owned())));
	assert_eq!(t.rewind_point(2, true, Some(Cut::Message)), at("before:second"));
	assert_eq!(t.rewind_point(4, true, Some(Cut::Message)), Some(Rewind::WithContext(4)));
	assert_eq!(t.rewind_point(2, false, None), Some(Rewind::WithContext(2)), "no forks");
}

#[test]
fn a_replayed_prompt_is_cut_at_by_its_cursor_or_by_the_prompt_before_it() {
	let mut t = Transcript::new();
	for (id, text) in [("u1", "first"), ("u2", "second")] {
		apply(
			&mut t,
			json!({"sessionUpdate": "user_message_chunk", "messageId": id,
				"content": {"type": "text", "text": text}}),
			1_000,
		);
		apply(&mut t, said("Done."), 1_100);
	}
	assert_eq!(t.rewind_point(2, true, None), Some(Rewind::WithContext(2)));
	// Mistral Vibe forks after the turn of a prompt.
	let vibe = Some(Rewind::At(Fork::Prompt("u1".to_owned())));
	assert_eq!(t.rewind_point(2, true, Some(Cut::Prompt)), vibe);
	let at = ext::Anchor::BeforeUser("u2".to_owned());
	t.cursor(ext::Cursor { id: "before:u2".to_owned(), at });
	let cursor = Some(Rewind::At(Fork::Cursor("before:u2".to_owned())));
	assert_eq!(t.rewind_point(2, true, Some(Cut::Prompt)), cursor);
	// A prompt sent since has no id: only what it says can go along.
	t.submit("third", 0, 2_000);
	t.end_turn(done(), 2_100);
	t.submit("fourth", 0, 3_000);
	assert_eq!(t.rewind_point(6, true, Some(Cut::Prompt)), Some(Rewind::WithContext(6)));
}
