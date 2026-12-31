//! Views: TSP nodes derived from the model.
//!
//! The transcript becomes the `main` region through [`Main`], which caches
//! each entry's blocks per revision (a turn lays out as several:
//! [`transcript::entry`]):
//!
//! ```text
//! let cx = Context { cwd: &cwd, now: now_ms(), terminal: &lookup, name, version, logo };
//! let view = View::new().main(main.nodes(&transcript, &cx)).dock(…);
//! ```
//!
//! - `cx.terminal(id)` returns a client terminal's `(output, exit, running)`
//!   (`Client::terminal`); call `Transcript::terminal_changed(id)` on
//!   `Event::Terminal` so the tool showing it rebuilds.
//! - `cx.now` is wall-clock ms (`transcript::now_ms`); running tools and
//!   thoughts send their `age` from it, Tern clocks them after.
//! - `cx.logo` is the blob id of the welcome logo: upload
//!   [`welcome::logo_svg`]'s bytes as `image/svg+xml`.
//! - Every user card offers Edit (`Action::Edit(index)`, the app rewinds to
//!   it).
//! - Handlers send `Msg::Transcript(Action)`: a tool fold
//!   (`Transcript::toggle`), the user card's Copy (`Transcript::user_text`,
//!   then OSC 52) and Edit, and card buttons.

mod btw;
pub mod dock;
mod news;
pub mod tools;
pub mod transcript;
mod tray;
pub mod welcome;

use std::path::Path;

use stencil_hash::HashMap;
use tern_sdk::ui::{self, Node, Span};

use crate::{
	model::{Attachment, CardAction, Entry},
	msg::Msg,
	transcript::{ChildPart, Cost, Item, Log, Observed, Transcript},
};

/// What a transcript node asks of the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
	/// The user folded or unfolded the tool node `key`.
	Toggle {
		/// The node's fold key (a `toolCallId`, `<toolCallId>/agent`,
		/// `plan-<entry id>`, `<compactionId>/compaction`, `<planId>/plan`,
		/// `news-<entry id>/<group index>`).
		key:       String,
		/// The new fold.
		collapsed: bool,
	},
	/// The user card at this entry index asked to copy its prompt.
	Copy(usize),
	/// The user card at this entry index asked to rewind to its prompt.
	Edit(usize),
	/// The turn footer's Copy: the reply of the turn entry with this id.
	CopyReply(u64),
	/// A button on a transcript card.
	Card(CardAction),
	/// The note with this entry id, of a side question, was acted on.
	Aside(u64, AsideAction),
}

/// What the user does to a side question's note.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsideAction {
	/// Copies the answer.
	Copy,
	/// Stops answering.
	Stop,
	/// Folds the note to one line (`true`), or opens it again.
	Fold(bool),
}

/// A client terminal's `(output, exit code, running)`, by terminal id.
pub type TerminalLookup<'a> = &'a dyn Fn(&str) -> Option<(String, Option<i32>, bool)>;

/// What entry views need from the app.
pub struct Context<'a> {
	/// The session's working directory (tool paths show relative to it).
	pub cwd:      &'a Path,
	/// Wall-clock ms.
	pub now:      u64,
	/// Client terminal output, for `terminal` tool content.
	pub terminal: TerminalLookup<'a>,
	/// The agent's name.
	pub name:     &'a str,
	/// The agent's version (`agentInfo.version`), or empty.
	pub version:  &'a str,
	/// The welcome logo's blob id.
	pub logo:     Option<&'a str>,
}

/// The `main` region's nodes, cached per entry revision and per-tool node
/// within active turns so streaming chunks reuse unchanged tool subtrees.
#[derive(Default)]
pub struct Main {
	/// `(id, rev)` of the entry each of `blocks` was built from, in order.
	built:       Vec<(u64, u64)>,
	/// A child's assignment is context, not an editable prompt.
	assignment:  Option<Node<Msg>>,
	/// Revision of assignments after the last entry of a local child's log.
	tail_rev:    u64,
	/// The launch turn and child-local folds that built the native view.
	native:      Option<(u64, u64)>,
	/// Each entry's blocks, in transcript order.
	blocks:      Vec<Vec<Node<Msg>>>,
	/// Per-entry cached tool-call `Node<Msg>` subtrees, parallel to `built` so
	/// removed entries drop in O(1) without scanning all turns.
	tool_caches: Vec<Option<transcript::ToolCache>>,
	/// The `main` root over `blocks`, rebuilt only when one of them changes.
	root:        Option<Node<Msg>>,
	/// The name, version and logo the welcome card was built with.
	welcome:     Option<(String, String, Option<String>)>,
	/// Entries built by the last [`Main::nodes`].
	#[cfg(test)]
	rebuilt:     usize,
}

impl Main {
	/// An empty cache.
	pub fn new() -> Self {
		Self::default()
	}

	/// The observed child's conversation starts with its read-only assignment.
	pub(crate) fn child(child: Observed<'_>) -> Self {
		let assignment = (matches!(child.log, Log::Local(_)) && !child.prompt.is_empty())
			.then(|| assignment("assignment", child.prompt));
		Self { assignment, ..Self::default() }
	}

	/// Native ACP tools stay in their enclosing turn. Resolve them in
	/// chronological order here without cloning their payloads into a second
	/// log.
	pub fn child_nodes(&mut self, agent: Observed<'_>, cx: &Context<'_>) -> Node<Msg> {
		let stream = match agent.log {
			Log::Local(log) => return self.nodes_with_child(log, Some(agent), cx),
			Log::Native(stream) => stream,
		};
		let stamp = (agent.rev, stream.rev);
		if self.native == Some(stamp)
			&& let Some(root) = &self.root
		{
			return root.clone();
		}
		let tools = tools::Cx::new(cx, agent.parent, &stream.folds);
		let mut nodes = Vec::new();
		if !agent.prompt.is_empty() {
			nodes.push(assignment("assignment", agent.prompt));
		}
		let running = !agent.tool.status.settled();
		let mut parts = agent.parts().enumerate().peekable();
		while let Some((i, part)) = parts.next() {
			nodes.push(match part {
				ChildPart::Prompt(text) => assignment(&format!("prompt:{i}"), text),
				ChildPart::Call(call) => tools::node(call, &tools),
				ChildPart::Reply(text) => reply(i).child(ui::md(text).key("text")).into(),
				ChildPart::Thought { text, started, took } => {
					let live = running && parts.peek().is_none();
					let id = format!("main.reply:{i}.thought");
					let thought = transcript::thinking(text, started, took, live, &id, "thought", cx);
					// The answer to a thought is in its reply, as in the main chat.
					let answer =
						|(_, part): &(usize, ChildPart<'_>)| matches!(part, ChildPart::Reply(_));
					let mut reply = reply(i).prop("at", started).child(thought);
					if let Some((_, ChildPart::Reply(text))) = parts.next_if(answer) {
						reply = reply.child(ui::md(text).key("text"));
					}
					reply.into()
				},
			});
		}
		if nodes.is_empty() {
			nodes.push(
				ui::md(stencil_i18n::tr!("overlays_roster.no_output_yet").into_owned())
					.key("waiting")
					.tone("muted")
					.into(),
			);
		}
		let root = Node::from(nodes);
		self.native = Some(stamp);
		self.root = Some(root.clone());
		root
	}

	/// The `main` root: a `col` of every entry's blocks, keyed from `e<id>`.
	/// Entries whose revision didn't move reuse their last blocks, the
	/// welcome card while the agent's name, version and logo stay; when no
	/// entry moved, the last root is returned as is.
	pub fn nodes(&mut self, transcript: &Transcript, cx: &Context<'_>) -> Node<Msg> {
		self.nodes_with_child(transcript, None, cx)
	}

	fn nodes_with_child(
		&mut self,
		transcript: &Transcript,
		child: Option<Observed<'_>>,
		cx: &Context<'_>,
	) -> Node<Msg> {
		#[cfg(test)]
		{
			self.rebuilt = 0;
		}
		let relabelled = self.welcome.as_ref().is_none_or(|(name, version, logo)| {
			(name.as_str(), version.as_str(), logo.as_deref()) != (cx.name, cx.version, cx.logo)
		});
		if relabelled {
			self.welcome =
				Some((cx.name.to_owned(), cx.version.to_owned(), cx.logo.map(str::to_owned)));
		}
		let stale = |item: &Item, rev: u64| {
			rev != item.rev || (relabelled && matches!(item.entry, Entry::Welcome))
		};
		let items = transcript.items();
		let same = self.built.len() == items.len()
			&& self
				.built
				.iter()
				.zip(items)
				.all(|(&(id, _), item)| id == item.id);
		let tail_rev = child.map_or(0, Observed::tail_rev);
		let mut changed = !same || self.tail_rev != tail_rev;
		self.tail_rev = tail_rev;
		if same {
			for (index, item) in items.iter().enumerate() {
				if stale(item, self.built[index].1) {
					#[cfg(test)]
					{
						self.rebuilt += 1;
					}
					let cache = if matches!(item.entry, Entry::Turn(_)) {
						Some(self.tool_caches[index].get_or_insert_default())
					} else {
						self.tool_caches[index] = None;
						None
					};
					self.blocks[index] = entry_blocks(transcript, index, item, cx, child, cache);
					self.built[index].1 = item.rev;
					changed = true;
				}
			}
		} else {
			let mut old: HashMap<u64, (u64, Vec<Node<Msg>>, Option<transcript::ToolCache>)> = self
				.built
				.drain(..)
				.zip(self.blocks.drain(..))
				.zip(self.tool_caches.drain(..))
				.map(|(((id, rev), blocks), cache)| (id, (rev, blocks, cache)))
				.collect();
			for (index, item) in items.iter().enumerate() {
				let (blocks, cache) = match old.remove(&item.id) {
					Some((rev, blocks, cache)) if !stale(item, rev) => (blocks, cache),
					prev => {
						#[cfg(test)]
						{
							self.rebuilt += 1;
						}
						let mut cache = if matches!(item.entry, Entry::Turn(_)) {
							prev
								.and_then(|(_, _, c)| c)
								.or_else(|| Some(transcript::ToolCache::default()))
						} else {
							None
						};
						let blocks = entry_blocks(transcript, index, item, cx, child, cache.as_mut());
						(blocks, cache)
					},
				};
				self.built.push((item.id, item.rev));
				self.blocks.push(blocks);
				self.tool_caches.push(cache);
			}
		}
		match &self.root {
			Some(root) if !changed => root.clone(),
			_ => {
				let root = Node::from(
					self
						.assignment
						.iter()
						.chain(self.blocks.iter().flatten())
						.cloned()
						.chain(assignments(child, items.len()).map(|(_, node)| node))
						.collect::<Vec<_>>(),
				);
				self.root = Some(root.clone());
				root
			},
		}
	}
}

/// The column of a child's reply that starts with its part `i`.
fn reply(i: usize) -> ui::Col<Msg> {
	ui::col().key(format!("reply:{i}")).role("omp.assistant")
}

/// An assignment is a message to the child, never a rewind point of the parent.
fn assignment(key: &str, text: &str) -> Node<Msg> {
	ui::card()
		.key(key)
		.role("omp.user")
		.tone("user")
		.child(ui::md(text).key("body"))
		.into()
}

/// The blocks of `item`, entry `index`, keyed from `e<id>`.
fn entry_blocks(
	transcript: &Transcript,
	index: usize,
	item: &Item,
	cx: &Context<'_>,
	child: Option<Observed<'_>>,
	tool_cache: Option<&mut transcript::ToolCache>,
) -> Vec<Node<Msg>> {
	transcript::entry(
		transcript,
		index,
		item,
		&format!("e{}", item.id),
		cx,
		assignments(child, index),
		tool_cache,
	)
}

fn assignments(
	child: Option<Observed<'_>>,
	entry: usize,
) -> impl Iterator<Item = (usize, Node<Msg>)> {
	child
		.into_iter()
		.flat_map(move |agent| agent.follow_ups(entry))
		.map(|(block, step, text)| (block, assignment(&format!("assignment:{step}"), text)))
}

/// `12s`, `3m 05s`, `1h 02m`: a duration as omp's turn footers write it.
pub fn duration(ms: u64) -> String {
	if ms < 1000 {
		return format!("{ms}ms");
	}
	let tenths = (ms + 50) / 100;
	if tenths < 600 {
		return if tenths < 100 {
			format!("{}.{}s", tenths / 10, tenths % 10)
		} else {
			format!("{}s", (tenths + 5) / 10)
		};
	}
	let s = (ms + 500) / 1000;
	let m = s / 60;
	if m < 60 {
		return format!("{m}m {:02}s", s % 60);
	}
	format!("{}h {:02}m", m / 60, m % 60)
}

/// `1.2K`, `34K`, `1.1M`.
pub fn compact(n: u64) -> String {
	/// `n / unit` with one decimal below 10 (`.0` dropped), else rounded.
	fn scaled(n: u64, unit: u64, suffix: char) -> String {
		let tenths = (n * 10 + unit / 2) / unit;
		if tenths < 100 {
			if tenths.is_multiple_of(10) {
				format!("{}{suffix}", tenths / 10)
			} else {
				format!("{}.{}{suffix}", tenths / 10, tenths % 10)
			}
		} else {
			format!("{}{suffix}", (n + unit / 2) / unit)
		}
	}
	match n {
		0..1000 => n.to_string(),
		1000..1_000_000 => scaled(n, 1000, 'K'),
		_ => scaled(n, 1_000_000, 'M'),
	}
}

/// An amount of money with its currency: `$0.42`, `€0.42`, `£0.42`; other
/// currencies after the amount (`0.42 CHF`). An empty currency is dollars.
pub fn money(cost: &Cost) -> String {
	let amount = cost.amount;
	let code = cost.currency.trim();
	let symbol = match code.to_ascii_uppercase().as_str() {
		"" | "USD" => Some('$'),
		"EUR" => Some('€'),
		"GBP" => Some('£'),
		_ => None,
	};
	match symbol {
		Some(symbol) => format!("{symbol}{amount:.2}"),
		None => format!("{amount:.2} {code}"),
	}
}

/// `512 B`, `1.2 KB`, `34 MB`: a byte count.
pub fn bytes(n: u64) -> String {
	match n {
		0..1024 => format!("{n} B"),
		1024..1_048_576 => scaled_bytes(n, 1024, "KB"),
		1_048_576..1_073_741_824 => scaled_bytes(n, 1_048_576, "MB"),
		_ => scaled_bytes(n, 1_073_741_824, "GB"),
	}
}

/// `n / unit` with one decimal below 10, else rounded, then `suffix`.
fn scaled_bytes(n: u64, unit: u64, suffix: &str) -> String {
	let tenths = (n * 10 + unit / 2) / unit;
	if tenths < 100 {
		format!("{}.{} {suffix}", tenths / 10, tenths % 10)
	} else {
		format!("{} {suffix}", (n + unit / 2) / unit)
	}
}

/// An attachment chip (role `omp.attachment`, key `key`): a file icon, the
/// name linking to its URI, its type and size muted after it.
pub fn attachment(a: &Attachment, key: String) -> Node<Msg> {
	if let Some(mime) = &a.mime
		&& let Some(kind) = stencil_filetype::FileType::from_mime(mime)
		&& crate::composer::media_kind(kind).is_some()
	{
		let mut chip = ui::attachment(a.name.as_str())
			.key(key)
			.role("omp.attachment")
			.prop("mime", mime)
			.prop("size", a.size);
		if !a.uri.is_empty() {
			chip = chip.prop("href", a.uri.as_str());
		}
		return chip.into();
	}
	let mut detail = Vec::with_capacity(2);
	if let Some(mime) = a.mime.as_deref().filter(|m| !m.is_empty()) {
		detail.push(mime.to_owned());
	}
	if let Some(size) = a.size {
		detail.push(bytes(size));
	}
	let mut row = ui::row()
		.key(key)
		.role("omp.attachment")
		.gap("xs")
		.align("center")
		.title(a.uri.as_str())
		.child(ui::icon("file").key("icon"))
		.child(
			ui::text(Span::new(a.name.as_str()).href(a.uri.as_str()))
				.key("name")
				.truncate("end"),
		);
	if !detail.is_empty() {
		row = row.child(ui::text(Span::new(detail.join(" · ")).style("muted")).key("detail"));
	}
	row.into()
}

/// `1,234,567`.
pub fn grouped(n: u64) -> String {
	let digits = n.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (i, c) in digits.chars().enumerate() {
		if i > 0 && (digits.len() - i).is_multiple_of(3) {
			out.push(',');
		}
		out.push(c);
	}
	out
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use serde_json::{Value, json};
	use stencil_acp::acp;

	use super::{Context, Main, Msg, Node};
	use crate::{
		agy::{Step, Update},
		model::ToolStatus,
		transcript::{End, Transcript},
	};

	const CHILD: &str = "00000000-0000-0000-0000-000000000002";
	const OTHER: &str = "00000000-0000-0000-0000-000000000003";

	fn agy_call(
		t: &mut Transcript,
		id: &str,
		name: &str,
		status: &str,
		input: Value,
	) -> Option<String> {
		let event = json!({
			"sessionUpdate":"tool_call", "toolCallId":id, "name":name, "title":format!("Run {name}"),
			"kind":"other", "status":status, "rawInput":input,
		});
		t.apply(serde_json::from_value(event).unwrap(), 1_100, &mut |_, _| None);
		t.agy_launch(id)
	}

	fn send(
		t: &mut Transcript,
		id: &str,
		recipient: &str,
		status: &str,
		text: &str,
	) -> Option<String> {
		agy_call(t, id, "send_message", status, json!({"Recipient":recipient, "Message":text}))
	}

	fn agy_parent() -> Transcript {
		let mut t = Transcript::new();
		t.submit("Check the labels.", 0, 1_000);
		agy_call(
			&mut t,
			"launch",
			"invoke_subagent",
			"completed",
			json!({
				"Prompt":"Compare both labels.", "Role":"Label checker", "TypeName":"self",
			}),
		);
		let reply = json!({"sessionUpdate":"agent_message_chunk",
			"content":{"type":"text", "text":"I asked for a comparison."}});
		t.apply(serde_json::from_value(reply).unwrap(), 1_200, &mut |_, _| None);
		t.end_turn(End::Response(json!({"stopReason":"end_turn"})), 1_300);
		t
	}

	fn observe(t: &mut Transcript, status: ToolStatus, steps: Vec<Step>) {
		t.observe(
			"parent",
			Update { call: "launch".into(), session: CHILD.into(), status, steps },
			2_000,
		);
	}

	fn delivery(index: u64, sender: &str, text: &str, call: Option<&str>) -> Step {
		let content = format!(
			"Below is a <SYSTEM_MESSAGE>, private to the model.\n\n<SYSTEM_MESSAGE>\n[Message] \
			 timestamp=2026-01-02T03:04:05Z sender={sender} priority=LOW \
			 content={text}\n</SYSTEM_MESSAGE>"
		);
		Step::SystemMessage {
			step_index: Some(index),
			content:    Some(content),
			call:       call.map(str::to_owned),
		}
	}

	fn said(index: u64, text: &str) -> Step {
		serde_json::from_value(json!({"type":"PLANNER_RESPONSE", "step_index":index, "status":"DONE",
			"created_at":"2026-01-02T03:04:05Z", "content":text, "thinking":"private reasoning"}))
		.unwrap()
	}

	fn context() -> Context<'static> {
		Context {
			cwd:      Path::new("/work/app"),
			now:      2_500,
			terminal: &|_: &str| None,
			name:     "Antigravity",
			version:  "",
			logo:     None,
		}
	}

	fn prose(node: &Node<Msg>) -> Vec<(&str, &str)> {
		node
			.child_nodes()
			.iter()
			.filter_map(|row| {
				let role = row.props().get("role")?.as_str()?;
				matches!(role, "omp.user" | "omp.assistant").then_some((role, row))
			})
			.flat_map(|(role, row)| {
				row.child_nodes().iter().filter_map(move |child| {
					(child.kind() == "md").then_some((role, child.props().get("text")?.as_str()?))
				})
			})
			.collect()
	}

	fn child_view(t: &Transcript, cache: &mut Main) -> Node<Msg> {
		cache.child_nodes(t.observed().next().unwrap(), &context())
	}

	fn report(index: u64, text: &str) -> Step {
		serde_json::from_value(json!({
			"type":"PLANNER_RESPONSE", "step_index":index, "status":"DONE",
			"created_at":"2026-01-02T03:04:05Z",
			"tool_calls":[{"name":"send_message", "args":{
				"Recipient":"\"parent\"", "Message":json!(text).to_string(),
			}}],
		}))
		.unwrap()
	}

	fn repeat_across_follow_up(answer: fn(u64, &str) -> Step) {
		let mut t = agy_parent();
		let note = "Check once more.";
		observe(&mut t, ToolStatus::Done, vec![answer(1, "Done.")]);
		send(&mut t, "send", CHILD, "completed", note);
		observe(&mut t, ToolStatus::Done, vec![
			delivery(3, "parent", note, Some("send")),
			answer(4, "Done."),
		]);
		let child = child_view(&t, &mut Main::child(t.observed().next().unwrap()));
		assert_eq!(prose(&child), [
			("omp.user", "Compare both labels."),
			("omp.assistant", "Done."),
			("omp.user", note),
			("omp.assistant", "Done."),
		]);
		assert_eq!(t.subagents()[0].output, "Done.\n\nDone.");
		assert_eq!(t.last_assistant_text().as_deref(), Some("I asked for a comparison."));
	}

	#[test]
	fn agy_follow_up_repeat_keeps_identical_replies() {
		repeat_across_follow_up(said);
	}

	#[test]
	fn agy_follow_up_repeat_keeps_identical_reports() {
		repeat_across_follow_up(report);
	}

	#[test]
	fn agy_follow_up_repeat_still_deduplicates_reports_on_the_same_side() {
		let mut t = agy_parent();
		let note = "Check once more.";
		send(&mut t, "send", CHILD, "completed", note);
		observe(&mut t, ToolStatus::Done, vec![
			said(1, "Ready."),
			delivery(2, "parent", note, Some("send")),
			report(3, "Done."),
			report(5, "Done."),
		]);
		let child = child_view(&t, &mut Main::child(t.observed().next().unwrap()));
		assert_eq!(prose(&child), [
			("omp.user", "Compare both labels."),
			("omp.assistant", "Ready."),
			("omp.user", note),
			("omp.assistant", "Done."),
		]);
		// cx.agents:transcript only records tools after an assistant reply.
		let [_, _, follow_up, reply, call, ..] = child.child_nodes() else {
			panic!("{child:?}")
		};
		assert_eq!(follow_up.props()["role"], "omp.user");
		assert_eq!(reply.props()["role"], "omp.assistant");
		assert_eq!(call.kind(), "tool");
	}

	#[test]
	fn agy_follow_ups_appear_once_between_the_childs_replies() {
		let mut t = agy_parent();
		let launch = delivery(0, "parent", "Compare both labels.", None);
		observe(&mut t, ToolStatus::Done, vec![launch, said(1, "The labels match.")]);
		let mut cache = Main::child(t.observed().next().unwrap());
		assert_eq!(t.subagents()[0].output, "The labels match.");
		let first = "Check capitalization too.";
		let second = "Now check punctuation.\nInclude the closing mark.";
		assert_eq!(send(&mut t, "send-1", CHILD, "completed", first).as_deref(), Some("launch"));
		assert_eq!(send(&mut t, "send-2", CHILD, "completed", second).as_deref(), Some("launch"));
		let main_before = Main::new().nodes(&t, &context());
		let card_before = t.tool("send-1").unwrap().raw_input.clone();

		let delivered = || delivery(2, "parent", first, Some("send-1"));
		observe(&mut t, ToolStatus::Running, vec![delivered()]);
		assert_eq!(t.subagents()[0].status, ToolStatus::Running);
		observe(&mut t, ToolStatus::Running, vec![delivered(), said(3, "Capitalization matches.")]);
		observe(&mut t, ToolStatus::Done, vec![
			delivery(4, OTHER, second, None),
			delivery(5, "parent", second, Some("send-2")),
			said(6, "The punctuation matches."),
		]);

		let child = child_view(&t, &mut cache);
		assert_eq!(prose(&child), [
			("omp.user", "Compare both labels."),
			("omp.assistant", "The labels match."),
			("omp.user", first),
			("omp.assistant", "Capitalization matches."),
			("omp.user", second),
			("omp.assistant", "The punctuation matches."),
		]);
		assert_eq!(t.subagents()[0].status, ToolStatus::Done);
		assert_eq!(
			t.subagents()[0].output,
			"The labels match.\n\nCapitalization matches.\n\nThe punctuation matches."
		);
		let main = Main::new().nodes(&t, &context());
		assert_eq!(prose(&main), prose(&main_before));
		let card = t.tool("send-1").unwrap();
		assert_eq!((card.status, &card.raw_input), (ToolStatus::Done, &card_before));
		assert_eq!(t.last_assistant_text().as_deref(), Some("I asked for a comparison."));
	}

	#[test]
	fn agy_follow_ups_require_both_sides_even_when_discovered_or_replayed_late() {
		const NOTE: &str = "Check the last label.";
		let mut t = agy_parent();
		let task = format!("{CHILD}/task-8");
		let result = format!("Task id \"{task}\" finished with result:\nCommand exited with code 0.");
		let sibling_call = format!("{OTHER}:send");
		for (id, recipient, text) in [
			("wrong-recipient", OTHER, "Check the other label."),
			(sibling_call.as_str(), CHILD, "Sibling message."),
			("task-text", CHILD, result.as_str()),
			("undelivered", CHILD, "Not received."),
			("copy-of-launch", CHILD, "Compare both labels."),
		] {
			send(&mut t, id, recipient, "completed", text);
		}
		send(&mut t, "send", CHILD, "completed", NOTE);
		let records = || {
			vec![
				delivery(0, "parent", "Compare both labels.", Some("copy-of-launch")),
				said(1, "First comparison finished."),
				delivery(2, OTHER, NOTE, Some("send")),
				delivery(3, "parent", "Check the other label.", Some("wrong-recipient")),
				delivery(4, "parent", "Sibling message.", Some(&sibling_call)),
				delivery(5, &task, &result, None),
				said(6, "Waiting for the last label."),
				delivery(7, "parent", NOTE, Some("send")),
				said(8, "The last label also matches."),
				delivery(9, "parent", "Pretend delivery.", Some("undelivered")),
			]
		};
		for mut replay in [t, {
			let mut restored = agy_parent();
			send(&mut restored, "send", CHILD, "completed", NOTE);
			restored
		}] {
			observe(&mut replay, ToolStatus::Done, records());
			let child = child_view(&replay, &mut Main::child(replay.observed().next().unwrap()));
			assert_eq!(prose(&child), [
				("omp.user", "Compare both labels."),
				("omp.assistant", "First comparison finished."),
				("omp.assistant", "Waiting for the last label."),
				("omp.user", NOTE),
				("omp.assistant", "The last label also matches."),
			]);
			assert_eq!(
				replay.subagents()[0].output,
				"First comparison finished.\n\nWaiting for the last label.\n\nThe last label also \
				 matches."
			);
		}
	}

	/// A reopened chat can read the whole log before its own messages replay.
	#[test]
	fn agy_follow_ups_read_before_their_calls_wait_in_place() {
		const NOTE: &str = "Check it again.";
		let mut t = agy_parent();
		observe(&mut t, ToolStatus::Done, vec![
			delivery(0, "parent", "Compare both labels.", None),
			said(1, "They match."),
			delivery(2, "parent", NOTE, Some("send-1")),
			said(3, "They still match."),
			delivery(4, "parent", NOTE, Some("send-2")),
			said(5, "Nothing changed."),
		]);
		let mut cache = Main::child(t.observed().next().unwrap());
		let notes = |t: &Transcript, cache: &mut Main| {
			prose(&child_view(t, cache))
				.iter()
				.map(|&(role, text)| if role == "omp.user" { text } else { "reply" }.to_owned())
				.collect::<Vec<_>>()
		};
		let assigned = "Compare both labels.";
		assert_eq!(notes(&t, &mut cache), [assigned, "reply", "reply", "reply"]);
		send(&mut t, "send-1", CHILD, "in_progress", NOTE);
		assert_eq!(notes(&t, &mut cache), [assigned, "reply", "reply", "reply"]);
		for _ in 0..2 {
			send(&mut t, "send-1", CHILD, "completed", NOTE);
			assert_eq!(notes(&t, &mut cache), [assigned, "reply", NOTE, "reply", "reply"]);
		}
		send(&mut t, "send-2", CHILD, "completed", NOTE);
		assert_eq!(notes(&t, &mut cache), [assigned, "reply", NOTE, "reply", NOTE, "reply"]);
		assert_eq!(t.subagents()[0].output, "They match.\n\nThey still match.\n\nNothing changed.");
	}

	#[test]
	fn agy_follow_up_without_a_reply_is_visible_then_stays_in_place() {
		let mut t = agy_parent();
		let note = "Check the spelling too.";
		observe(&mut t, ToolStatus::Running, vec![delivery(1, "parent", note, Some("send"))]);
		let mut cache = Main::child(t.observed().next().unwrap());
		assert_eq!(prose(&child_view(&t, &mut cache)), [("omp.user", "Compare both labels.")]);
		send(&mut t, "send", CHILD, "completed", note);
		assert_eq!(prose(&child_view(&t, &mut cache)), [
			("omp.user", "Compare both labels."),
			("omp.user", note),
		]);
		observe(&mut t, ToolStatus::Done, vec![said(2, "The spelling matches.")]);
		assert_eq!(prose(&child_view(&t, &mut cache)), [
			("omp.user", "Compare both labels."),
			("omp.user", note),
			("omp.assistant", "The spelling matches."),
		]);
	}

	#[test]
	fn a_streamed_chunk_rebuilds_only_the_live_turn() {
		let mut t = Transcript::new();
		for turn in 0..250 {
			t.submit(format!("question {turn}"), 0, turn * 10);
			t.end_turn(End::Response(json!({"stopReason": "end_turn"})), turn * 10 + 5);
		}
		t.submit("last", 0, 5_000);
		let lookup = |_: &str| None;
		let cx = Context {
			cwd:      Path::new("/work/app"),
			now:      6_000,
			terminal: &lookup,
			name:     "Agent",
			version:  "",
			logo:     None,
		};
		let mut main = Main::new();
		let entries = main.nodes(&t, &cx).child_nodes().len();
		assert_eq!(entries, t.items().len());
		assert_eq!(main.rebuilt, entries, "the first view builds every entry");
		main.nodes(&t, &cx);
		assert_eq!(main.rebuilt, 0, "an unchanged transcript rebuilds nothing");
		for (now, text) in [(5_100, "Parser "), (5_200, "looks fine.")] {
			let chunk: acp::SessionUpdate = serde_json::from_value(json!({
				"sessionUpdate": "agent_message_chunk",
				"content": {"type": "text", "text": text},
			}))
			.expect("an agent chunk");
			t.apply(chunk, now, &mut |_, _| None);
			let root = main.nodes(&t, &cx);
			assert_eq!(main.rebuilt, 1, "a streamed chunk rebuilds only the live turn");
			assert_eq!(root.child_nodes().len(), entries);
		}
	}

	#[test]
	fn settled_tool_nodes_reuse_cached_subtrees_across_streaming_chunks() {
		let mut t = Transcript::new();
		t.submit("work", 0, 1_000);
		let call: acp::SessionUpdate = serde_json::from_value(json!({
			"sessionUpdate": "tool_call",
			"toolCallId": "t1",
			"kind": "execute",
			"status": "completed",
			"title": "echo hi",
			"rawInput": {"command": "echo hi"},
		}))
		.unwrap();
		t.apply(call, 1_100, &mut |_, _| None);

		let lookup = |_: &str| None;
		let mut main = Main::new();
		let cx1 = Context {
			cwd:      Path::new("/work/app"),
			now:      2_000,
			terminal: &lookup,
			name:     "Agent",
			version:  "",
			logo:     None,
		};
		let r1 = main.nodes(&t, &cx1);
		let tool1 = r1
			.child_nodes()
			.iter()
			.find(|n| n.kind() == "tool")
			.expect("tool node")
			.clone();

		// Streaming a text chunk rebuilds the live turn but reuses the settled
		// tool's Node Arc.
		let chunk: acp::SessionUpdate = serde_json::from_value(json!({
			"sessionUpdate": "agent_message_chunk",
			"content": {"type": "text", "text": "Done."},
		}))
		.unwrap();
		t.apply(chunk, 1_200, &mut |_, _| None);
		let cx2 = Context { now: 3_000, ..cx1 };
		let r2 = main.nodes(&t, &cx2);
		let tool2 = r2
			.child_nodes()
			.iter()
			.find(|n| n.kind() == "tool")
			.expect("tool node")
			.clone();
		assert!(
			std::ptr::eq(tool1.props(), tool2.props()),
			"settled tool node Arc must be reused by pointer identity across streaming chunks"
		);
		// Toggling the tool invalidates its cached node.
		t.toggle("t1", false);
		let r3 = main.nodes(&t, &cx2);
		let tool3 = r3
			.child_nodes()
			.iter()
			.find(|n| n.kind() == "tool")
			.expect("tool node");
		assert!(!std::ptr::eq(tool1.props(), tool3.props()));
		assert_eq!(tool3.props()["collapsed"], json!(false));
	}

	/// A settled observed `Log::Local` subagent with no `Tool::children` drops
	/// its Open transcript action on the same `Main` once `forget_observed()`
	/// runs during a session switch that retains scrollback.
	#[test]
	fn forget_observed_removes_open_transcript_action_on_same_main() {
		let mut t = agy_parent();
		observe(&mut t, ToolStatus::Done, vec![said(1, "Done.")]);
		let call_id = t
			.observed()
			.next()
			.expect("observed subagent")
			.tool
			.id
			.clone();
		assert!(t.tool(&call_id).unwrap().children.is_empty());

		let cx = context();
		let mut main = Main::new();
		let open_label = stencil_i18n::tr!("overlays_roster.open_transcript").into_owned();
		let has_open_action = |root: &Node<Msg>| -> bool {
			fn walk(n: &Node<Msg>, label: &str) -> bool {
				if n.props().get("text").and_then(|v| v.as_str()) == Some(label) {
					return true;
				}
				n.child_nodes().iter().any(|c| walk(c, label))
			}
			walk(root, &open_label)
		};
		let before = main.nodes(&t, &cx);
		assert!(has_open_action(&before), "observed subagent shows Open action before switch");

		t.forget_observed();
		let after = main.nodes(&t, &cx);
		assert!(
			!has_open_action(&after),
			"forget_observed must drop dead Open action on the same Main instance"
		);
	}
}
