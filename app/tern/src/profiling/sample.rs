//! macOS `sample` reports: the text `/usr/bin/sample` writes (and Activity
//! Monitor's Sample Process saves).
//!
//! The report's header names the process; its call graph is a tree per
//! thread (and dispatch queue), each line a frame with how many samples
//! went through it, indented two columns a level behind tree-drawing marks
//! (`+ ! : |`):
//!
//! ```text
//! Call graph:
//!     1624 Thread_25618358   DispatchQueue_1: com.apple.main-thread  (serial)
//!     + 1624 start  (in dyld) + 6688  [0x18b437e80]
//!     +   1624 ???  (in Finder)  load address 0x1026f4000 + 0x47b8  [0x1026f87b8]
//! ```
//!
//! A frame's samples less its children's are samples that ended in it; each
//! becomes a [`Profile`] stack. [`super::Parser`] reads a report a line at a
//! time, however its text arrives.

use super::{Builder, Error, Meta, Profile};

/// Whether `text` (a report, or its first non-blank line) is a `sample`
/// report.
pub fn is_report(text: &str) -> bool {
	text.trim_start().starts_with("Analysis of sampling ")
}

/// A node on the way down the call graph: its depth, frame (`None` for a
/// thread), samples and its children's samples so far.
struct Open {
	/// Levels under the thread line.
	depth:    usize,
	/// The frame (`None`: the thread line).
	frame:    Option<u32>,
	/// Samples through it.
	count:    u64,
	/// Its children's samples so far.
	children: u64,
}

/// Where in a report a [`Reader`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
	/// The header, up to `Call graph:`.
	Header,
	/// The call graph's indented lines.
	Graph,
	/// Past the call graph: the rest is not read.
	After,
}

/// A `sample` report being read a line at a time.
pub(super) struct Reader {
	/// The profile so far.
	builder: Builder,
	/// Where in the report it is.
	part:    Part,
	/// The nodes from the current thread down to the last frame read.
	open:    Vec<Open>,
	/// The current thread, once a depth-0 thread line has been seen.
	thread:  Option<u32>,
	/// Scratch for a stack's frames.
	calls:   Vec<u32>,
}

impl Reader {
	/// Nothing read yet.
	pub(super) fn new() -> Self {
		Self {
			builder: Builder::new(Meta { tool: String::from("sample"), ..Meta::default() }),
			part:    Part::Header,
			open:    Vec::new(),
			thread:  None,
			calls:   Vec::new(),
		}
	}

	/// Reads the report's next line.
	pub(super) fn line(&mut self, line: &str) {
		let Self { builder, part, open, thread, calls } = self;
		match *part {
			Part::Header => {
				if line.starts_with("Call graph:") {
					*part = Part::Graph;
				} else {
					header(builder.meta_mut(), line);
				}
			},
			Part::Graph => {
				let Some(body) = line.strip_prefix("    ") else {
					*part = Part::After;
					return;
				};
				let marks = body
					.bytes()
					.take_while(|b| matches!(b, b' ' | b'+' | b'!' | b':' | b'|'))
					.count();
				let rest = &body[marks..];
				let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
				let Ok(count) = rest[..digits].parse::<u64>() else {
					return;
				};
				let what = rest[digits..].trim_start();
				let depth = marks / 2;
				if let Some(current) = *thread {
					close(builder, open, calls, current, depth);
				}
				if depth == 0 {
					*thread = Some(builder.thread(&thread_name(what)));
					open.push(Open { depth, frame: None, count, children: 0 });
					return;
				}
				if thread.is_none() {
					return;
				}
				let (symbol, module) = frame(what);
				let frame = builder.frame(&symbol, module);
				if let Some(parent) = open.last_mut() {
					parent.children += count;
				}
				open.push(Open { depth, frame: Some(frame), count, children: 0 });
			},
			Part::After => {},
		}
	}

	/// The profile read.
	///
	/// # Errors
	/// [`Error::Unreadable`] when the report had no call graph.
	pub(super) fn finish(mut self) -> Result<Profile, Error> {
		if self.part == Part::Header {
			return Err(Error::Unreadable(
				stencil_i18n::tr!("cli.profiling_sample.the_sample_report_has_no_call_graph")
					.into_owned(),
			));
		}
		if let Some(thread) = self.thread {
			close(&mut self.builder, &mut self.open, &mut self.calls, thread, 0);
		}
		Ok(self.builder.finish())
	}
}

/// Closes the open nodes at `depth` and deeper: the samples that ended in
/// each become a stack of the frames above it.
fn close(
	builder: &mut Builder,
	open: &mut Vec<Open>,
	calls: &mut Vec<u32>,
	thread: u32,
	depth: usize,
) {
	while let Some(node) = open.pop_if(|o| o.depth >= depth) {
		let Some(frame) = node.frame else {
			continue;
		};
		let own = node.count.saturating_sub(node.children);
		if own == 0 {
			continue;
		}
		calls.clear();
		calls.extend(open.iter().filter_map(|o| o.frame));
		calls.push(frame);
		builder.stack(thread, calls, own);
	}
}

/// Fills `meta` from a header line.
fn header(meta: &mut Meta, line: &str) {
	if let Some(rest) = line.strip_prefix("Analysis of sampling ") {
		// `Finder (pid 5915) every 1 millisecond`
		if let Some((_, every)) = rest.rsplit_once(") every ") {
			let mut words = every.split_whitespace();
			let n: u64 = words
				.next()
				.and_then(|n| n.parse().ok())
				.unwrap_or_default();
			let unit = words.next().unwrap_or_default();
			meta.interval_us = if unit.starts_with("micro") {
				n
			} else {
				n * 1000
			};
		}
		return;
	}
	let Some((key, value)) = line.split_once(':') else {
		return;
	};
	let value = value.trim();
	match key {
		"Process" => {
			// `Finder [5915]`
			if let Some((name, pid)) = value.rsplit_once(" [") {
				name.trim().clone_into(&mut meta.process);
				meta.pid = pid.trim_end_matches(']').parse().unwrap_or_default();
			}
		},
		"Path" => meta.path = Some(value.to_owned()),
		"Date/Time" => meta.started = Some(value.to_owned()),
		_ => {},
	}
}

/// A thread line's name: its dispatch queue's label, else the thread's own
/// name, else `Thread <id>` (`Main thread` for the main queue).
fn thread_name(line: &str) -> String {
	let (thread, queue) = match line.split_once("   ") {
		Some((thread, queue)) => (thread.trim(), Some(queue.trim())),
		None => (line.trim(), None),
	};
	if let Some(queue) = queue {
		let label = queue
			.split_once(": ")
			.map_or(queue, |(_, label)| label)
			.trim_end_matches("(serial)")
			.trim_end_matches("(concurrent)")
			.trim_end();
		if label == "com.apple.main-thread" {
			return stencil_i18n::tr!("cli.profiling_sample.main_thread").into_owned();
		}
		if !label.is_empty() {
			return label.to_owned();
		}
	}
	match thread.split_once(": ") {
		Some((_, name)) if !name.trim().is_empty() => name.trim().to_owned(),
		_ => {
			let id = thread.trim_start_matches("Thread_");
			if id == "<multiple>" {
				stencil_i18n::tr!("cli.profiling_sample.several_threads").into_owned()
			} else {
				stencil_i18n::tr!("cli.profiling_sample.thread", id = stencil_i18n::Arg::display(&id))
			}
		},
	}
}

/// A frame line's symbol and binary: `start  (in dyld) + 6688  [0x…]`, or
/// for an address without a symbol `???  (in Finder)  load address 0x… +
/// 0x47b8  [0x…]`, named after its offset in the binary.
fn frame(what: &str) -> (String, Option<&str>) {
	let what = what.rfind("  [0x").map_or(what, |at| &what[..at]);
	let Some(at) = what.rfind("  (in ") else {
		return (what.trim().to_owned(), None);
	};
	let symbol = what[..at].trim();
	let rest = &what[at + 6..];
	let (module, after) = rest.split_once(')').unwrap_or((rest, ""));
	if symbol == "???" {
		let offset = after
			.rsplit_once("+ ")
			.map_or_default(|(_, offset)| offset.trim());
		let name = if offset.is_empty() {
			format!("??? ({module})")
		} else {
			format!("{module} + {offset}")
		};
		return (name, Some(module));
	}
	(symbol.to_owned(), Some(module))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ignores_indented_frames_before_any_thread_header() {
		let mut reader = Reader::new();
		for line in ["Analysis of sampling x", "Call graph:", "      1 foo"] {
			reader.line(line);
		}
		let profile = reader.finish().expect("report with call graph header");
		assert!(profile.threads.is_empty());
		assert!(profile.stacks.is_empty());
		assert!(profile.thread_samples().is_empty());
	}
}
