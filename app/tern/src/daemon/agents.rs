//! `tern agents`: a window's agents as its plugins see them
//! ([`super::cli`] reads the command line and prints).
//!
//! What an agent's conversation shows lives in the window, not in the
//! daemon: whether it waits for input, its model, its last message, its
//! transcript. So every verb asks the window, with the `agents` world
//! commands (`crate::view::sessworld`) over the control relay
//! ([`Script::control`]), and reads the fields of the reply line. The rows
//! are `cx.agents:list()`'s, with the window's key added as `window`.

use std::{
	fmt::{self, Write as _},
	io, process,
	time::{Duration, Instant},
};

use serde_json::Value;
use stencil_i18n::{Arg, tr};
use stencil_window::grammar::quoted;

use super::script::{Script, spell_window};
use crate::plugins::cx::agents::WaitFacts;

/// How long [`wait`] waits unless told, as `cx.agents:wait` does.
pub const WAIT: Duration = Duration::from_secs(30);

/// How long a list or transcript gives its window to answer.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// How often [`wait`] asks the window again.
const WAIT_POLL: Duration = Duration::from_millis(250);

/// Runs the world command `line` and returns its successful reply.
fn ask(script: &Script, line: &str, timeout: Duration) -> io::Result<Value> {
	let reply = script.control(line, timeout)?;
	let value: Value = serde_json::from_str(&reply)
		.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
	if value["ok"] != Value::Bool(true) {
		return Err(io::Error::other(value["error"].as_str().unwrap_or(&reply).to_owned()));
	}
	Ok(value)
}

/// The window did not return the payload the command promised.
fn invalid_reply() -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, tr!("daemon.cli.agents_invalid_reply").into_owned())
}

/// Takes the array of objects in the window's `field`.
fn object_rows(mut reply: Value, field: &str) -> io::Result<Vec<Value>> {
	match reply.get_mut(field).map(Value::take) {
		Some(Value::Array(rows)) if rows.iter().all(Value::is_object) => Ok(rows),
		_ => Err(invalid_reply()),
	}
}

/// A validated object `row` with the key of `script`'s window as its `window`.
fn keyed(script: &Script, mut row: Value) -> Value {
	row["window"] = script.key().into();
	row
}

/// The agents of `script`'s window, a row each.
///
/// # Errors
/// When no window on this machine shows these sessions, or it cannot answer.
pub fn list(script: &Script) -> io::Result<Vec<Value>> {
	let rows = object_rows(ask(script, "agents list", READ_TIMEOUT)?, "agents")?;
	Ok(rows.into_iter().map(|row| keyed(script, row)).collect())
}

/// The agents of every window on `script`'s machine, window by window.
///
/// # Errors
/// When the daemon does not report relay targets or a window cannot answer.
/// A window's error names its key.
pub fn everywhere(script: &Script) -> io::Result<Vec<Value>> {
	let mut rows = Vec::new();
	for key in script.window_keys()? {
		let found = script
			.in_window(&key)
			.and_then(|window| list(&window))
			.map_err(|error| {
				io::Error::new(
					error.kind(),
					tr!(
						"daemon.cli.agents_window_failed",
						window = Arg::display(&spell_window(&key)),
						error = Arg::display(&error),
					),
				)
			})?;
		rows.extend(found);
	}
	Ok(rows)
}

/// The last `last` messages of `agent`'s conversation in `script`'s window
/// (50 unless given, at most 1000).
///
/// # Errors
/// When `agent` names no agent there, or the window cannot answer.
pub fn transcript(script: &Script, agent: &str, last: Option<u16>) -> io::Result<Vec<Value>> {
	let mut line = format!("agents transcript {}", fmt::from_fn(|f| quoted(f, agent)));
	if let Some(last) = last {
		let _ = write!(line, " {last}");
	}
	object_rows(ask(script, &line, READ_TIMEOUT)?, "messages")
}

/// The agent's id, row and queued-turn facts from a successful `agents get`.
fn wait_reply(mut reply: Value) -> io::Result<(i64, Value, WaitFacts<String>)> {
	let row = reply
		.get_mut("agent")
		.map(Value::take)
		.ok_or_else(invalid_reply)?;
	let pane = row["pane"].as_i64().ok_or_else(invalid_reply)?;
	if !matches!(row["state"].as_str(), Some("working" | "waiting_input" | "idle" | "exited")) {
		return Err(invalid_reply());
	}
	let facts = reply
		.get_mut("wait")
		.map(Value::take)
		.ok_or_else(invalid_reply)?;
	let facts = serde_json::from_value(facts).map_err(|_| invalid_reply())?;
	Ok((pane, row, facts))
}

/// The states of an agent that end a [`wait`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Until {
	/// It is idle.
	pub idle:          bool,
	/// It needs the user's input.
	pub waiting_input: bool,
}

/// Waits until `agent` is in one of the states `until` holds, at most
/// `timeout`; its row then.
///
/// The agent is found once: a title that changes while it works still
/// names the block it named first.
/// If its prompt was queued, an idle snapshot of the previous reply does
/// not end the wait; a question does, as the prompt waits behind it. One
/// already open counts too, unless its user just answered it and its
/// program still shows it: the daemon of the agent's host, which sees every
/// answer, tells the window.
///
/// # Errors
/// When `agent` names no agent, it exits or could not take its prompt, the
/// window cannot answer, or the time runs out ([`io::ErrorKind::TimedOut`]).
pub fn wait(script: &Script, agent: &str, until: Until, timeout: Duration) -> io::Result<Value> {
	let start = Instant::now();
	let timed_out = || {
		io::Error::new(
			io::ErrorKind::TimedOut,
			tr!("daemon.cli.agents_wait_timed_out", agent = Arg::display(&agent)),
		)
	};
	let remaining = || timeout.saturating_sub(start.elapsed());
	let reply = |line: &str| {
		let budget = remaining();
		if budget.is_zero() {
			return Err(timed_out());
		}
		let reply = ask(script, line, budget);
		if remaining().is_zero()
			|| matches!(&reply, Err(error) if error.kind() == io::ErrorKind::TimedOut)
		{
			return Err(timed_out());
		}
		reply
	};
	let get = |line: &str| wait_reply(reply(line)?);
	let line = format!("agents get {}", fmt::from_fn(|f| quoted(f, agent)));
	let (pane, mut row, mut facts) = get(&line)?;
	let baseline = facts.baseline();
	let line = format!("agents get \"{pane}\"");
	// The question was open when last looked: the row asked for after that
	// shows it, not the one before it.
	let mut open = false;
	// After an early read, the budget the regular poll would have had.
	// Zero means the next sleep runs out the clock.
	let mut poll_reserve = None;
	// Every question to the window has a number of its own, so that none
	// gets the answer to an earlier one, of another `tern` either.
	let mut asks = u64::from(process::id()) << 32;
	loop {
		if remaining().is_zero() {
			return Err(timed_out());
		}
		if let Some(error) = row["delivery_error"].as_str() {
			return Err(io::Error::other(error.to_owned()));
		}
		match row["state"].as_str() {
			Some("idle")
				if until.idle && facts.accepts_idle(&baseline, row["last_message"].is_string()) =>
			{
				return Ok(keyed(script, row));
			},
			Some("waiting_input") if until.waiting_input => {
				if open {
					return Ok(keyed(script, row));
				}
				asks += 1;
				let line = format!("agents settled {} {asks}", pane.cast_unsigned());
				// Null while its host is out of reach: asked again.
				open = reply(&line)?["settled"] == false;
			},
			Some("exited") => {
				return Err(io::Error::other(tr!("daemon.cli.agents_wait_exited")));
			},
			_ => open = false,
		}
		if !open {
			let budget = remaining();
			let delay = if let Some(reserve) = poll_reserve {
				// Keep the regular poll, counting time spent on the early read.
				// Once out of polls, reply rejects a read at the deadline.
				poll_reserve = Some(Duration::ZERO);
				budget.saturating_sub(reserve)
			} else if budget <= WAIT_POLL + WAIT_POLL / 4 {
				// A full interval would leave little or no time for an answer.
				poll_reserve = Some(budget.saturating_sub(WAIT_POLL));
				budget.saturating_sub(budget / 4)
			} else {
				WAIT_POLL
			};
			std::thread::sleep(delay);
		}
		let (found, next, next_facts) = get(&line)?;
		if found != pane {
			return Err(io::Error::other(tr!("cli.plugins_cx_agents.agent_is_gone").into_owned()));
		}
		row = next;
		facts = next_facts;
	}
}

/// The rows as lines: block id, state, model (`-` for none) and title,
/// separated by tabs; with `windows`, each after its window's key.
pub fn text(rows: &[Value], windows: bool) -> String {
	let mut out = String::new();
	for row in rows {
		if windows {
			let key = row["window"].as_str().unwrap_or_default();
			let _ = write!(out, "{}\t", spell_window(key));
		}
		let _ = writeln!(
			out,
			"{}\t{}\t{}\t{}",
			row["pane"],
			row["state"].as_str().unwrap_or_default(),
			row["model"].as_str().unwrap_or("-"),
			row["title"].as_str().unwrap_or_default(),
		);
	}
	out
}

/// The messages as text: each as `role: text`, a blank line between them.
pub fn transcript_text(messages: &[Value]) -> String {
	let mut out = String::new();
	for message in messages {
		if !out.is_empty() {
			out.push('\n');
		}
		let _ = writeln!(
			out,
			"{}: {}",
			message["role"].as_str().unwrap_or_default(),
			message["text"].as_str().unwrap_or_default(),
		);
	}
	out
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	#[test]
	fn malformed_success_payloads_are_invalid_data_not_empty_or_agent_rows() {
		for field in ["agents", "messages"] {
			for reply in [
				json!({ "ok": true }),
				json!({ "ok": true, (field): {} }),
				json!({ "ok": true, (field): [null] }),
			] {
				let error = object_rows(reply, field).expect_err("a missing or malformed array");
				assert_eq!(error.kind(), io::ErrorKind::InvalidData);
			}
		}
		for reply in [
			json!({ "ok": true }),
			json!({ "ok": true, "agent": [] }),
			json!({ "ok": true, "agent": "idle" }),
			json!({ "ok": true, "agent": {"pane": 7, "state": "idle"} }),
		] {
			let error = wait_reply(reply)
				.err()
				.expect("a missing or malformed agent payload");
			assert_eq!(error.kind(), io::ErrorKind::InvalidData);
		}
	}
}
