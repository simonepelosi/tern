//! Chrome Trace Event JSON profiles: both top-level event arrays (`[...]`) and
//! object wrappers (`{"traceEvents": [...]}`).
//!
//! Supports complete duration events (`X`), begin/end pairs (`B`/`E`), metadata
//! naming events (`M`: `thread_name`, `process_name`), `Profile`/`ProfileChunk`
//! V8 CPU profile events, and `P`/top-level `samples` + `stackFrames` events.

use serde::Deserialize;
use stencil_hash::{HashMap, HashSet};

use super::{Builder, Error, Meta, Profile, demangle};

/// Upper bound on total flattened call frames emitted from an untrusted trace.
const MAX_CALLS: usize = 16_000_000;
/// Maximum call stack depth reconstructed per thread.
const MAX_STACK_DEPTH: usize = 4096;

/// Numeric or string process/thread/event identifier in Chrome trace JSON.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(untagged)]
enum IdVal {
	Int(i64),
	Uint(u64),
	Str(String),
	#[default]
	None,
}

impl IdVal {
	fn display(&self) -> String {
		match self {
			Self::Int(v) => v.to_string(),
			Self::Uint(v) => v.to_string(),
			Self::Str(s) => s.clone(),
			Self::None => String::new(),
		}
	}

	fn as_u32(&self) -> Option<u32> {
		match self {
			Self::Int(v) => u32::try_from(*v).ok(),
			Self::Uint(v) => u32::try_from(*v).ok(),
			Self::Str(s) => s.parse().ok(),
			Self::None => None,
		}
	}
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TraceFile {
	Array(Vec<TraceEvent>),
	Object(TraceObject),
}

#[derive(Deserialize)]
struct TraceObject {
	#[serde(rename = "traceEvents")]
	trace_events: Vec<TraceEvent>,
	#[serde(default, rename = "stackFrames")]
	stack_frames: HashMap<String, StackFrame>,
	#[serde(default)]
	samples:      Vec<TopSample>,
}

#[derive(Deserialize)]
struct StackFrame {
	#[serde(default)]
	name:     String,
	#[serde(default)]
	category: Option<String>,
	#[serde(default)]
	parent:   Option<IdVal>,
}

#[derive(Deserialize)]
struct TopSample {
	#[serde(default)]
	pid:    IdVal,
	#[serde(default)]
	tid:    IdVal,
	#[serde(default)]
	sf:     Option<IdVal>,
	#[serde(default)]
	weight: Option<f64>,
}

#[derive(Deserialize)]
struct TraceEvent {
	#[serde(default)]
	name:   Option<String>,
	#[serde(default)]
	cat:    Option<String>,
	#[serde(default)]
	ph:     Option<String>,
	#[serde(default)]
	ts:     Option<f64>,
	#[serde(default)]
	dur:    Option<f64>,
	#[serde(default)]
	tdur:   Option<f64>,
	#[serde(default)]
	pid:    IdVal,
	#[serde(default)]
	tid:    IdVal,
	#[serde(default)]
	id:     IdVal,
	#[serde(default)]
	sf:     Option<IdVal>,
	#[serde(default)]
	weight: Option<f64>,
	#[serde(default)]
	args:   Option<serde_json::Value>,
}

/// At the same timestamp, unwind complete events before processing explicit
/// ends in file order. Both kinds of close precede any new opens.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
	CompleteClose,
	End,
	Open,
}

/// One boundary transition on a thread's timeline (`X` open/close or `B`/`E`).
struct Boundary {
	ts:       f64,
	priority: Priority,
	/// For `X` open: `end_ts`; for `X` close: `start_ts`; for `B`/`E`: `+inf`.
	tie:      f64,
	seq:      usize,
	frame:    Option<u32>,
	/// Unique id pairing an `X` event's open and close (`None` for `B`/`E`).
	token:    Option<usize>,
}

/// An active call frame currently open on a thread's reconstructed stack.
struct ActiveFrame {
	frame: u32,
	token: Option<usize>,
}

/// Incremental V8 CPU profile accumulated from `Profile` / `ProfileChunk`
/// events.
#[derive(Default)]
struct ChunkProfile {
	nodes:       Vec<ChunkNode>,
	samples:     Vec<u64>,
	time_deltas: Vec<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChunkData {
	#[serde(default)]
	cpu_profile: Option<ChunkCpuProfile>,
	#[serde(default)]
	time_deltas: Vec<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChunkCpuProfile {
	#[serde(default)]
	nodes:       Vec<ChunkNode>,
	#[serde(default)]
	samples:     Vec<u64>,
	#[serde(default)]
	time_deltas: Vec<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChunkNode {
	id:         u64,
	call_frame: ChunkCallFrame,
	#[serde(default)]
	parent:     Option<u64>,
	#[serde(default)]
	children:   Vec<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChunkCallFrame {
	#[serde(default)]
	function_name: String,
	#[serde(default)]
	url:           String,
	#[serde(default = "unknown_pos")]
	line_number:   i64,
	#[serde(default = "unknown_pos")]
	column_number: i64,
}

const fn unknown_pos() -> i64 {
	-1
}

/// Parses Chrome Trace Event JSON bytes into a [`Profile`].
pub(super) fn parse(bytes: &[u8]) -> Result<Profile, Error> {
	let trace: TraceFile = serde_json::from_slice(bytes)
		.map_err(|err| Error::Unreadable(format!("invalid Chrome trace JSON: {err}")))?;
	let (events, stack_frames, top_samples) = match trace {
		TraceFile::Array(events) => (events, HashMap::default(), Vec::new()),
		TraceFile::Object(obj) => (obj.trace_events, obj.stack_frames, obj.samples),
	};

	let mut process_names: HashMap<IdVal, String> = HashMap::default();
	let mut thread_names: HashMap<(IdVal, IdVal), String> = HashMap::default();
	let mut distinct_pids: HashSet<IdVal> = HashSet::default();
	let mut first_pid: Option<IdVal> = None;

	// First pass: collect process/thread metadata names.
	for ev in &events {
		if ev.pid != IdVal::None {
			if first_pid.is_none() {
				first_pid = Some(ev.pid.clone());
			}
			distinct_pids.insert(ev.pid.clone());
		}
		if ev.ph.as_deref() != Some("M") {
			continue;
		}
		let Some(meta_name) = ev
			.args
			.as_ref()
			.and_then(|a| a.get("name"))
			.and_then(serde_json::Value::as_str)
			.map(str::trim)
			.filter(|s| !s.is_empty())
		else {
			continue;
		};
		match ev.name.as_deref() {
			Some("process_name") => {
				process_names.insert(ev.pid.clone(), meta_name.to_owned());
			},
			Some("thread_name") => {
				thread_names.insert((ev.pid.clone(), ev.tid.clone()), meta_name.to_owned());
			},
			_ => {},
		}
	}

	let multi_process = distinct_pids.len() > 1;
	let main_process = first_pid
		.as_ref()
		.and_then(|pid| process_names.get(pid))
		.cloned()
		.unwrap_or_default();
	let main_pid = first_pid.as_ref().and_then(IdVal::as_u32).unwrap_or(0);

	let mut builder = Builder::new(Meta {
		process: main_process,
		pid: main_pid,
		tool: String::from("chrome-trace"),
		..Meta::default()
	});

	let mut thread_order: Vec<(IdVal, IdVal)> = Vec::new();
	let mut thread_boundaries: HashMap<(IdVal, IdVal), Vec<Boundary>> = HashMap::default();
	let mut chunk_order: Vec<(IdVal, IdVal, IdVal)> = Vec::new();
	let mut chunk_profiles: HashMap<(IdVal, IdVal, IdVal), ChunkProfile> = HashMap::default();
	let mut sample_stacks: Vec<(u32, Vec<u32>, u64)> = Vec::new();
	let mut sample_stack_index: HashMap<(u32, Vec<u32>), usize> = HashMap::default();
	let mut total_calls = 0usize;
	let mut next_token = 0usize;
	let mut min_ts = f64::INFINITY;
	let mut max_ts = f64::NEG_INFINITY;
	let mut has_timed = false;

	let mut observe_ts = |ts: f64| {
		if ts.is_finite() {
			if ts < min_ts {
				min_ts = ts;
			}
			if ts > max_ts {
				max_ts = ts;
			}
		}
	};

	for (seq, ev) in events.iter().enumerate() {
		let Some(ph) = ev.ph.as_deref() else {
			continue;
		};
		match ph {
			"X" => {
				let Some(ts) = ev.ts.filter(|v| v.is_finite()) else {
					continue;
				};
				let Some(dur) = ev.dur.or(ev.tdur).filter(|v| v.is_finite() && *v > 0.0) else {
					continue;
				};
				let Some(name) = ev.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
					continue;
				};
				let end_ts = ts + dur;
				if !end_ts.is_finite() {
					continue;
				}
				observe_ts(ts);
				observe_ts(end_ts);
				let frame = builder.frame(name, ev.cat.as_deref().filter(|s| !s.is_empty()));
				let key = (ev.pid.clone(), ev.tid.clone());
				let list = thread_boundaries.entry(key.clone()).or_insert_with(|| {
					thread_order.push(key);
					Vec::new()
				});
				let token = next_token;
				next_token += 1;
				list.push(Boundary {
					ts,
					priority: Priority::Open,
					tie: end_ts,
					seq,
					frame: Some(frame),
					token: Some(token),
				});
				list.push(Boundary {
					ts: end_ts,
					priority: Priority::CompleteClose,
					tie: ts,
					seq,
					frame: Some(frame),
					token: Some(token),
				});
			},
			"B" => {
				let Some(ts) = ev.ts.filter(|v| v.is_finite()) else {
					continue;
				};
				let Some(name) = ev.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
					continue;
				};
				observe_ts(ts);
				let frame = builder.frame(name, ev.cat.as_deref().filter(|s| !s.is_empty()));
				let key = (ev.pid.clone(), ev.tid.clone());
				let list = thread_boundaries.entry(key.clone()).or_insert_with(|| {
					thread_order.push(key);
					Vec::new()
				});
				list.push(Boundary {
					ts,
					priority: Priority::Open,
					tie: f64::INFINITY,
					seq,
					frame: Some(frame),
					token: None,
				});
			},
			"E" => {
				let Some(ts) = ev.ts.filter(|v| v.is_finite()) else {
					continue;
				};
				observe_ts(ts);
				let frame = ev
					.name
					.as_deref()
					.map(str::trim)
					.filter(|s| !s.is_empty())
					.map(|name| builder.frame(name, ev.cat.as_deref().filter(|s| !s.is_empty())));
				let key = (ev.pid.clone(), ev.tid.clone());
				let list = thread_boundaries.entry(key.clone()).or_insert_with(|| {
					thread_order.push(key);
					Vec::new()
				});
				list.push(Boundary {
					ts,
					priority: Priority::End,
					tie: f64::INFINITY,
					seq,
					frame,
					token: None,
				});
			},
			"P" => {
				if let Some(ts) = ev.ts {
					observe_ts(ts);
				}
				match ev.name.as_deref() {
					Some("Profile") => {
						let key = (ev.pid.clone(), ev.tid.clone(), ev.id.clone());
						chunk_profiles.entry(key.clone()).or_insert_with(|| {
							chunk_order.push(key);
							ChunkProfile::default()
						});
					},
					Some("ProfileChunk") => {
						if let Some(data_val) = ev.args.as_ref().and_then(|a| a.get("data"))
							&& let Ok(data) = serde_json::from_value::<ChunkData>(data_val.clone())
						{
							let key = (ev.pid.clone(), ev.tid.clone(), ev.id.clone());
							let entry = chunk_profiles.entry(key.clone()).or_insert_with(|| {
								chunk_order.push(key);
								ChunkProfile::default()
							});
							if !data.time_deltas.is_empty() {
								entry.time_deltas.extend(data.time_deltas);
							}
							if let Some(cpu) = data.cpu_profile {
								entry.nodes.extend(cpu.nodes);
								entry.samples.extend(cpu.samples);
								if !cpu.time_deltas.is_empty() {
									entry.time_deltas.extend(cpu.time_deltas);
								}
							}
						}
					},
					_ => {
						let weight = positive_weight(ev.weight).unwrap_or(1);
						let calls = if let Some(sf) = &ev.sf {
							resolve_sf(sf, &stack_frames, &mut builder)
						} else if let Some(name) =
							ev.name.as_deref().map(str::trim).filter(|s| !s.is_empty())
						{
							vec![builder.frame(name, ev.cat.as_deref().filter(|s| !s.is_empty()))]
						} else {
							Vec::new()
						};
						if !calls.is_empty() {
							let label = format_thread_name(
								&ev.pid,
								&ev.tid,
								&thread_names,
								&process_names,
								multi_process,
							);
							let thread = builder.thread(&label);
							add_stack(
								&mut sample_stacks,
								&mut sample_stack_index,
								&mut total_calls,
								thread,
								calls,
								weight,
							)?;
						}
					},
				}
			},
			_ => {},
		}
	}

	// Process top-level `samples` referencing `stackFrames` if present.
	for sample in &top_samples {
		let Some(sf) = &sample.sf else {
			continue;
		};
		let calls = resolve_sf(sf, &stack_frames, &mut builder);
		if calls.is_empty() {
			continue;
		}
		let weight = positive_weight(sample.weight).unwrap_or(1);
		let label =
			format_thread_name(&sample.pid, &sample.tid, &thread_names, &process_names, multi_process);
		let thread = builder.thread(&label);
		add_stack(
			&mut sample_stacks,
			&mut sample_stack_index,
			&mut total_calls,
			thread,
			calls,
			weight,
		)?;
	}

	// Sweep each thread's `X` and `B`/`E` boundaries into exclusive flame
	// stacks.
	for key in thread_order {
		let Some(mut boundaries) = thread_boundaries.remove(&key) else {
			continue;
		};
		boundaries.sort_by(|a, b| {
			a.ts
				.total_cmp(&b.ts)
				.then_with(|| a.priority.cmp(&b.priority))
				// Open outermost first (latest end), close innermost first
				// (latest start). Identical spans close in reverse file order.
				.then_with(|| b.tie.total_cmp(&a.tie))
				.then_with(|| {
					if a.priority == Priority::CompleteClose {
						b.seq.cmp(&a.seq)
					} else {
						a.seq.cmp(&b.seq)
					}
				})
		});

		let label = format_thread_name(&key.0, &key.1, &thread_names, &process_names, multi_process);
		let thread = builder.thread(&label);
		let mut active: Vec<ActiveFrame> = Vec::new();
		let mut last_ts: Option<f64> = None;
		let mut acc_order: Vec<Vec<u32>> = Vec::new();
		let mut acc_us: HashMap<Vec<u32>, f64> = HashMap::default();

		for ev in boundaries {
			if let Some(prev) = last_ts
				&& !active.is_empty()
			{
				let dt = ev.ts - prev;
				if dt > 0.0 && dt.is_finite() {
					let stack: Vec<u32> = active.iter().map(|a| a.frame).collect();
					if let Some(existing) = acc_us.get_mut(&stack) {
						*existing += dt;
					} else {
						acc_order.push(stack.clone());
						acc_us.insert(stack, dt);
					}
				}
			}
			last_ts = Some(ev.ts);
			if ev.priority == Priority::Open {
				if let Some(frame) = ev.frame
					&& active.len() < MAX_STACK_DEPTH
				{
					active.push(ActiveFrame { frame, token: ev.token });
				}
			} else if let Some(tok) = ev.token {
				if let Some(pos) = active.iter().rposition(|a| a.token == Some(tok)) {
					active.remove(pos);
				}
			} else if let Some(frame) = ev.frame {
				if let Some(pos) = active
					.iter()
					.rposition(|a| a.token.is_none() && a.frame == frame)
					.or_else(|| active.iter().rposition(|a| a.token.is_none()))
				{
					active.remove(pos);
				}
			} else if let Some(pos) = active.iter().rposition(|a| a.token.is_none()) {
				active.remove(pos);
			}
		}

		for stack in acc_order {
			let us = acc_us.remove(&stack).unwrap_or(0.0);
			if us <= 0.0 || !us.is_finite() {
				continue;
			}
			let weight = (us.round() as u64).max(1);
			has_timed = true;
			add_stack(
				&mut sample_stacks,
				&mut sample_stack_index,
				&mut total_calls,
				thread,
				stack,
				weight,
			)?;
		}
	}

	// Reconstruct any embedded `Profile` / `ProfileChunk` V8 CPU profiles.
	for key in chunk_order {
		let Some(chunk) = chunk_profiles.remove(&key) else {
			continue;
		};
		if chunk.nodes.is_empty() || chunk.samples.is_empty() {
			continue;
		}
		let label = format_thread_name(&key.0, &key.1, &thread_names, &process_names, multi_process);
		let thread = builder.thread(&label);
		if emit_chunk_profile(
			&chunk,
			thread,
			&mut builder,
			&mut sample_stacks,
			&mut sample_stack_index,
			&mut total_calls,
		)? {
			has_timed = true;
		}
	}

	let meta = builder.meta_mut();
	meta.time_weighted = has_timed;
	if min_ts.is_finite() && max_ts.is_finite() && max_ts > min_ts {
		let dur_ms = (max_ts - min_ts) / 1000.0;
		if dur_ms.is_finite() && dur_ms <= u64::MAX as f64 {
			meta.duration_ms = dur_ms as u64;
		}
	}

	for (thread, calls, weight) in sample_stacks {
		builder.stack(thread, &calls, weight);
	}
	Ok(builder.finish())
}

/// Emits stacks from a `ProfileChunk` node graph; returns whether weights are
/// elapsed microseconds.
fn emit_chunk_profile(
	chunk: &ChunkProfile,
	thread: u32,
	builder: &mut Builder,
	stacks: &mut Vec<(u32, Vec<u32>, u64)>,
	stack_index: &mut HashMap<(u32, Vec<u32>), usize>,
	total_calls: &mut usize,
) -> Result<bool, Error> {
	let n = chunk.nodes.len();
	let mut id_to_idx: HashMap<u64, usize> = HashMap::default();
	id_to_idx.reserve(n);
	for (i, node) in chunk.nodes.iter().enumerate() {
		id_to_idx.entry(node.id).or_insert(i);
	}
	let mut parents: Vec<Option<usize>> = vec![None; n];
	for (i, node) in chunk.nodes.iter().enumerate() {
		if let Some(pid) = node.parent
			&& let Some(&pidx) = id_to_idx.get(&pid)
			&& pidx != i
		{
			parents[i] = Some(pidx);
		}
		for &cid in &node.children {
			if let Some(&cidx) = id_to_idx.get(&cid)
				&& cidx != i
				&& parents[cidx].is_none()
			{
				parents[cidx] = Some(i);
			}
		}
	}
	let frames: Vec<u32> = chunk
		.nodes
		.iter()
		.map(|node| {
			let cf = &node.call_frame;
			let base = if cf.function_name.is_empty() {
				"(anonymous)"
			} else {
				&cf.function_name
			};
			let demangled = demangle(base);
			let name = if cf.line_number >= 0 {
				if cf.column_number >= 0 {
					format!("{demangled}:{}:{}", cf.line_number as u64 + 1, cf.column_number as u64 + 1)
				} else {
					format!("{demangled}:{}", cf.line_number as u64 + 1)
				}
			} else {
				demangled.into_owned()
			};
			let module = (!cf.url.is_empty()).then_some(cf.url.as_str());
			builder.frame(&name, module)
		})
		.collect();

	let timed =
		chunk.time_deltas.len() == chunk.samples.len() && chunk.time_deltas.iter().any(|&d| d > 0);
	let mut calls = Vec::new();
	for (i, &sample_id) in chunk.samples.iter().enumerate() {
		let Some(&idx) = id_to_idx.get(&sample_id) else {
			continue;
		};
		let weight = if timed {
			let d = chunk.time_deltas[i];
			if d <= 0 {
				continue;
			}
			d as u64
		} else {
			1
		};
		calls.clear();
		let mut cur = idx;
		let mut steps = 0usize;
		loop {
			let is_root = parents[cur].is_none();
			let synthetic_root = is_root && chunk.nodes[cur].call_frame.function_name == "(root)";
			if !synthetic_root || cur == idx {
				calls.push(frames[cur]);
			}
			steps += 1;
			if steps > MAX_STACK_DEPTH.min(n) {
				break;
			}
			match parents[cur] {
				Some(p) => cur = p,
				None => break,
			}
		}
		calls.reverse();
		if !calls.is_empty() {
			add_stack(stacks, stack_index, total_calls, thread, calls.clone(), weight)?;
		}
	}
	Ok(timed)
}

/// Resolves a `stackFrames` id chain to outermost-first frame ids.
fn resolve_sf(
	sf: &IdVal,
	stack_frames: &HashMap<String, StackFrame>,
	builder: &mut Builder,
) -> Vec<u32> {
	let mut calls = Vec::new();
	let mut visited: HashSet<String> = HashSet::default();
	let mut cur = sf.display();
	while !cur.is_empty() && calls.len() < MAX_STACK_DEPTH {
		if !visited.insert(cur.clone()) {
			break;
		}
		let Some(frame) = stack_frames.get(&cur) else {
			break;
		};
		let name = frame.name.trim();
		if !name.is_empty() {
			let module = frame
				.category
				.as_deref()
				.map(str::trim)
				.filter(|s| !s.is_empty());
			calls.push(builder.frame(name, module));
		}
		cur = frame
			.parent
			.as_ref()
			.map_or_else(String::new, IdVal::display);
	}
	calls.reverse();
	calls
}

/// Formats a thread's display label from metadata names and `(pid, tid)`.
fn format_thread_name(
	pid: &IdVal,
	tid: &IdVal,
	thread_names: &HashMap<(IdVal, IdVal), String>,
	process_names: &HashMap<IdVal, String>,
	multi_process: bool,
) -> String {
	let tname = thread_names.get(&(pid.clone(), tid.clone()));
	let pname = process_names.get(pid);
	match (tname, pname) {
		(Some(t), Some(p)) if multi_process => format!("{p}: {t}"),
		(Some(t), _) => t.clone(),
		(None, Some(p)) => {
			let tid_str = tid.display();
			if tid_str.is_empty() || tid == pid {
				p.clone()
			} else {
				format!("{p} ({tid_str})")
			}
		},
		(None, None) => {
			let tid_str = tid.display();
			if tid_str.is_empty() {
				String::from("Main thread")
			} else {
				format!("Thread {tid_str}")
			}
		},
	}
}

fn positive_weight(val: Option<f64>) -> Option<u64> {
	let v = val?;
	if !v.is_finite() || v <= 0.0 || v > u64::MAX as f64 {
		return None;
	}
	Some((v.round() as u64).max(1))
}

fn add_stack(
	stacks: &mut Vec<(u32, Vec<u32>, u64)>,
	stack_index: &mut HashMap<(u32, Vec<u32>), usize>,
	total_calls: &mut usize,
	thread: u32,
	calls: Vec<u32>,
	weight: u64,
) -> Result<(), Error> {
	if calls.is_empty() || weight == 0 {
		return Ok(());
	}
	if let Some(&idx) = stack_index.get(&(thread, calls.clone())) {
		stacks[idx].2 = stacks[idx].2.saturating_add(weight);
		return Ok(());
	}
	*total_calls = total_calls
		.checked_add(calls.len())
		.ok_or_else(|| Error::Unreadable(String::from("Chrome trace profile too large")))?;
	if *total_calls > MAX_CALLS {
		return Err(Error::Unreadable(String::from("Chrome trace profile too large")));
	}
	let idx = stacks.len();
	let key_calls = calls.clone();
	stacks.push((thread, calls, weight));
	stack_index.insert((thread, key_calls), idx);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::profiling::{Shape, parse};

	#[test]
	fn parses_array_format_complete_and_begin_end_events_with_metadata() {
		let json = r#"[
			{"name": "process_name", "ph": "M", "pid": 42, "tid": 0, "args": {"name": "renderer"}},
			{"name": "thread_name", "ph": "M", "pid": 42, "tid": 1, "args": {"name": "CrRendererMain"}},
			{"name": "thread_name", "ph": "M", "pid": 42, "tid": 2, "args": {"name": "Compositor"}},
			{"name": "frame", "cat": "blink", "ph": "X", "ts": 100, "dur": 100, "pid": 42, "tid": 1},
			{"name": "layout", "cat": "blink", "ph": "X", "ts": 120, "dur": 50, "pid": 42, "tid": 1},
			{"name": "paint", "cat": "gpu", "ph": "B", "ts": 100, "pid": 42, "tid": 2},
			{"name": "raster", "cat": "gpu", "ph": "B", "ts": 110, "pid": 42, "tid": 2},
			{"name": "raster", "cat": "gpu", "ph": "E", "ts": 140, "pid": 42, "tid": 2},
			{"name": "paint", "cat": "gpu", "ph": "E", "ts": 160, "pid": 42, "tid": 2}
		]"#;
		let p = parse(json).expect("chrome trace array");
		assert_eq!(p.meta.tool, "chrome-trace");
		assert_eq!(p.meta.process, "renderer");
		assert_eq!(p.meta.pid, 42);
		assert!(p.meta.time_weighted);
		assert_eq!(p.threads, ["CrRendererMain", "Compositor"]);
		assert_eq!(p.samples(), 160);

		let names = |s: &crate::profiling::Stack| {
			p.calls(s)
				.iter()
				.map(|&f| p.frames[f as usize].name.as_str())
				.collect::<Vec<_>>()
		};
		let find_stack = |t: u32, expected: &[&str]| -> u64 {
			p.stacks
				.iter()
				.filter(|s| s.thread == t && names(s) == expected)
				.map(|s| s.weight)
				.sum()
		};
		// Main thread: frame total=100 (self=50), layout=50
		assert_eq!(find_stack(0, &["frame"]), 50);
		assert_eq!(find_stack(0, &["frame", "layout"]), 50);
		// Compositor: paint total=60 (self=30), raster=30
		assert_eq!(find_stack(1, &["paint"]), 30);
		assert_eq!(find_stack(1, &["paint", "raster"]), 30);

		let tree = p.tree(Shape::default());
		assert_eq!(tree.nodes[0].total, 160);
	}

	#[test]
	fn mixed_closes_at_one_timestamp_preserve_exclusive_stack_weights() {
		// Interleave complete events and explicit ends in a fixed, unsorted
		// order, as in a capture that starts partway through a call stack.
		let mut seed = 1_u64;
		let mut events = Vec::new();
		for _ in 0..200 {
			seed = seed
				.wrapping_mul(6_364_136_223_846_793_005)
				.wrapping_add(1_442_695_040_888_963_407);
			if seed >> 62 == 0 {
				events.push(serde_json::json!({"ph":"E", "ts":100}));
			} else {
				let start = (seed >> 32) % 99;
				events.push(serde_json::json!({"ph":"X", "name":"f", "ts":start, "dur":100-start}));
			}
		}
		let p = parse(&serde_json::to_string(&events).unwrap()).unwrap();
		// The spans cover [0, 100), all 153 active for the last two µs.
		assert_eq!(p.samples(), 100);
		let deepest = p.stacks.iter().max_by_key(|s| p.calls(s).len()).unwrap();
		assert_eq!(p.calls(deepest).len(), 153);
		assert_eq!(deepest.weight, 2);
	}

	#[test]
	fn parses_object_format_with_profile_chunks() {
		let json = r#"{
			"traceEvents": [
				{"name": "thread_name", "ph": "M", "pid": 7, "tid": 1, "args": {"name": "Main"}},
				{"name": "Profile", "ph": "P", "id": "0x1", "pid": 7, "tid": 1, "ts": 1000, "args": {"data": {"startTime": 1000}}},
				{
					"name": "ProfileChunk", "ph": "P", "id": "0x1", "pid": 7, "tid": 1, "ts": 2000,
					"args": {
						"data": {
							"cpuProfile": {
								"nodes": [
									{"id": 1, "callFrame": {"functionName": "(root)", "url": "", "lineNumber": -1, "columnNumber": -1}},
									{"id": 2, "parent": 1, "callFrame": {"functionName": "run", "url": "app.js", "lineNumber": 9, "columnNumber": 0}},
									{"id": 3, "parent": 2, "callFrame": {"functionName": "compute", "url": "app.js", "lineNumber": 24, "columnNumber": 4}}
								],
								"samples": [3, 2, 3]
							},
							"timeDeltas": [200, 100, 300]
						}
					}
				}
			]
		}"#;
		let p = parse(json).expect("chrome trace object");
		assert!(p.meta.time_weighted);
		assert_eq!(p.threads, ["Main"]);
		assert_eq!(p.samples(), 600);
		let names = |s: &crate::profiling::Stack| {
			p.calls(s)
				.iter()
				.map(|&f| p.frames[f as usize].name.as_str())
				.collect::<Vec<_>>()
		};
		let compute = p
			.stacks
			.iter()
			.find(|s| s.weight == 500)
			.expect("compute stack");
		assert_eq!(names(compute), ["run:10:1", "compute:25:5"]);
		assert_eq!(p.module(p.calls(compute)[0]), Some("app.js"));
		let run = p
			.stacks
			.iter()
			.find(|s| s.weight == 100)
			.expect("run stack");
		assert_eq!(names(run), ["run:10:1"]);
	}

	#[test]
	fn rejects_empty_and_corrupt_chrome_trace() {
		assert!(matches!(parse("[]"), Err(Error::Empty)));
		assert!(matches!(parse(r#"{"traceEvents": []}"#), Err(Error::Empty)));
		assert!(matches!(parse(r#"[{"ph": "X""#), Err(Error::Unreadable(_))));
	}
}
