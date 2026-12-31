//! Validating an instance against compiled nodes, collecting problems with
//! human messages, or answering only whether it is valid.

use std::collections::HashMap;

use serde_json::Value as Json;

use super::{
	Fix, Problem, Severity,
	compile::{Id, Node, Store, ty},
};
use crate::Seg;

/// A problem as validation finds it, with what ranking branches needs.
#[derive(Clone, Debug)]
pub(super) struct Issue {
	pub problem: Problem,
	pub kind:    Kind,
}

/// What sort of failure an [`Issue`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
	/// Wrong type; the allowed [`ty`] bits.
	Type(u8),
	/// Not one of a node's `enum`/`const` values.
	Choice(Id),
	/// Anything else.
	Other,
}

/// The path to the value being validated, as a chain on the stack.
#[derive(Clone, Copy)]
pub(super) struct Path<'a> {
	parent: Option<&'a Self>,
	seg:    Step<'a>,
	depth:  usize,
}

#[derive(Clone, Copy)]
enum Step<'a> {
	Root,
	Key(&'a str),
	Index(usize),
}

impl Path<'static> {
	pub const ROOT: Self = Path { parent: None, seg: Step::Root, depth: 0 };
}

impl<'a> Path<'a> {
	const fn key(&'a self, key: &'a str) -> Self {
		Path { parent: Some(self), seg: Step::Key(key), depth: self.depth + 1 }
	}

	const fn index(&'a self, index: usize) -> Self {
		Path { parent: Some(self), seg: Step::Index(index), depth: self.depth + 1 }
	}

	fn to_vec(self) -> Vec<Seg> {
		let mut out = Vec::with_capacity(self.depth);
		let mut at = Some(&self);
		while let Some(p) = at {
			match p.seg {
				Step::Root => {},
				Step::Key(k) => out.push(Seg::Key(k.to_owned())),
				Step::Index(i) => out.push(Seg::Index(i)),
			}
			at = p.parent;
		}
		out.reverse();
		out
	}

	const fn last_key(&self) -> Option<&'a str> {
		match self.seg {
			Step::Key(k) => Some(k),
			_ => None,
		}
	}
}

/// What subschemas evaluated, for `unevaluatedProperties`/`Items`.
#[derive(Default)]
pub(super) struct Seen<'a> {
	props:     Vec<&'a str>,
	all_props: bool,
	items:     usize,
	all_items: bool,
	contained: Vec<usize>,
}

impl Seen<'_> {
	fn merge(&mut self, other: Self) {
		self.props.extend(other.props);
		self.all_props |= other.all_props;
		self.items = self.items.max(other.items);
		self.all_items |= other.all_items;
		self.contained.extend(other.contained);
	}
}

/// The outcome of evaluating a subschema.
pub(super) struct Eval<'a> {
	pub valid: bool,
	seen:      Seen<'a>,
}

impl Eval<'_> {
	const fn invalid() -> Self {
		Self {
			valid: false,
			seen:  Seen {
				props:     Vec::new(),
				all_props: false,
				items:     0,
				all_items: false,
				contained: Vec::new(),
			},
		}
	}
}

/// State through one validation.
#[derive(Default)]
pub(super) struct Cx {
	/// The dynamic scope: resources entered, outermost first.
	scope:     Vec<u32>,
	depth:     u32,
	steps:     usize,
	/// The steps this instance may take.
	max_steps: usize,
	issues:    usize,
}

const MAX_DEPTH: u32 = 400;
/// The steps any instance may take, however small.
const MAX_STEPS: usize = 200_000;
/// The further steps each value of the instance allows: honest validation
/// grows with the document, so a large valid one must not run out.
const STEPS_PER_VALUE: usize = 256;
const MAX_ISSUES: usize = 4096;

impl Cx {
	fn new(value: &Json) -> Self {
		Self { max_steps: MAX_STEPS + STEPS_PER_VALUE * values(value), ..Self::default() }
	}

	const fn exhausted(&self) -> bool {
		self.steps > self.max_steps || self.issues > MAX_ISSUES
	}

	const fn record_issue(&mut self) -> bool {
		self.issues += 1;
		!self.exhausted()
	}
}

/// How many values `value` holds, itself included.
fn values(value: &Json) -> usize {
	1 + match value {
		Json::Array(items) => items.iter().map(values).sum::<usize>(),
		Json::Object(map) => map.values().map(values).sum::<usize>(),
		_ => 0,
	}
}
/// Enum values a message lists before `…`.
const LISTED: usize = 6;

impl Store {
	/// Whether `value` is valid against `id`.
	pub fn is_valid(&self, id: Id, value: &Json) -> bool {
		let mut cx = Cx::new(value);
		self
			.eval(id, value, &Path::ROOT, &mut cx, None, false)
			.valid
			&& !cx.exhausted()
	}

	/// Every issue of `value` against `id`, its paths from `path`.
	pub fn issues(&self, id: Id, value: &Json) -> Vec<Issue> {
		let mut out = Vec::new();
		let mut cx = Cx::new(value);
		self.eval(id, value, &Path::ROOT, &mut cx, Some(&mut out), false);
		// Branches can discard local diagnostics or invert validity (`not`).
		// Only the root can reliably report an incomplete validation.
		if cx.exhausted() {
			out.push(Issue {
				problem: Problem {
					path:     Vec::new(),
					key:      false,
					message:  "Schema validation stopped: too many checks or problems".to_owned(),
					severity: Severity::Error,
					fix:      None,
				},
				kind:    Kind::Other,
			});
		}
		out
	}

	/// Evaluates `value` against node `id`. With `out`, every issue goes
	/// there; without, it stops at the first error. `track` asks for what
	/// was evaluated.
	pub(super) fn eval<'a>(
		&self,
		id: Id,
		value: &'a Json,
		path: &Path<'_>,
		cx: &mut Cx,
		out: Option<&mut Vec<Issue>>,
		track: bool,
	) -> Eval<'a> {
		cx.steps += 1;
		if cx.exhausted() {
			return Eval::invalid();
		}
		if cx.depth >= MAX_DEPTH {
			return Eval { valid: true, seen: Seen::default() };
		}
		let node = &self.nodes[id as usize];
		let enters = self.resources[node.resource as usize].root == id;
		if enters {
			cx.scope.push(node.resource);
		}
		cx.depth += 1;
		let eval = self.eval_node(node, id, value, path, cx, out, track);
		cx.depth -= 1;
		if enters {
			cx.scope.pop();
		}
		eval
	}

	#[expect(clippy::too_many_lines, reason = "one pass over the keyword families")]
	#[expect(clippy::too_many_arguments, reason = "the evaluation context")]
	fn eval_node<'a>(
		&self,
		node: &Node,
		id: Id,
		value: &'a Json,
		path: &Path<'_>,
		cx: &mut Cx,
		mut out: Option<&mut Vec<Issue>>,
		track: bool,
	) -> Eval<'a> {
		let mut valid = true;
		let mut seen = Seen::default();
		// Exhaustion is terminal, even inside contains, not, or a conditional.
		macro_rules! checked {
			($expr:expr) => {{
				let result = $expr;
				if cx.exhausted() {
					return Eval::invalid();
				}
				result
			}};
		}
		// Records an error: collected, or the end of a check.
		macro_rules! fail {
			($path:expr, $kind:expr, $key:expr, $message:expr, $fix:expr) => {{
				valid = false;
				let Some(o) = out.as_deref_mut() else {
					return Eval::invalid();
				};
				if !cx.record_issue() {
					return Eval::invalid();
				}
				o.push(Issue {
					problem: Problem {
						path:     $path.to_vec(),
						key:      $key,
						message:  $message,
						severity: Severity::Error,
						fix:      $fix,
					},
					kind:    $kind,
				});
			}};
		}

		match node.always {
			Some(true) => return Eval { valid: true, seen },
			Some(false) => {
				fail!(path, Kind::Other, false, "Not allowed here".to_owned(), None);
				return Eval { valid, seen };
			},
			None => {},
		}
		let need = track || node.unevaluated_properties.is_some() || node.unevaluated_items.is_some();

		if let Some(slot) = node.reference
			&& let Some(target) = self.refs[slot as usize].target
		{
			let e = checked!(self.eval(target, value, path, cx, out.as_deref_mut(), need));
			if !e.valid {
				valid = false;
				if out.is_none() {
					return Eval::invalid();
				}
			}
			seen.merge(e.seen);
		}
		if let Some(dynamic) = &node.dynamic
			&& let Some(target) = self.dynamic_target(dynamic, cx)
		{
			let e = checked!(self.eval(target, value, path, cx, out.as_deref_mut(), need));
			if !e.valid {
				valid = false;
				if out.is_none() {
					return Eval::invalid();
				}
			}
			seen.merge(e.seen);
		}

		if node.types != 0 && !has_type(value, node.types) {
			fail!(path, Kind::Type(node.types), false, type_message(node.types), None);
			return Eval { valid, seen };
		}
		if let Some(values) = &node.enumeration
			&& !values.iter().any(|v| json_eq(v, value))
		{
			fail!(path, Kind::Choice(id), false, choice_message(values), closest_value(values, value));
		}
		if let Some(constant) = &node.constant
			&& !json_eq(constant, value)
		{
			fail!(
				path,
				Kind::Choice(id),
				false,
				format!("Expected {}", render(constant)),
				closest_value(std::slice::from_ref(constant), value)
			);
		}

		match value {
			Json::Number(n) => {
				let n = n.as_f64().unwrap_or(f64::NAN);
				if let Some(min) = node.minimum
					&& n < min
				{
					fail!(path, Kind::Other, false, format!("Must be at least {}", number(min)), None);
				}
				if let Some(max) = node.maximum
					&& n > max
				{
					fail!(path, Kind::Other, false, format!("Must be at most {}", number(max)), None);
				}
				if let Some(min) = node.exclusive_minimum
					&& n <= min
				{
					fail!(
						path,
						Kind::Other,
						false,
						format!("Must be greater than {}", number(min)),
						None
					);
				}
				if let Some(max) = node.exclusive_maximum
					&& n >= max
				{
					fail!(path, Kind::Other, false, format!("Must be less than {}", number(max)), None);
				}
				if let Some(m) = node.multiple_of
					&& !is_multiple(n, m)
				{
					fail!(
						path,
						Kind::Other,
						false,
						format!("Must be a multiple of {}", number(m)),
						None
					);
				}
			},
			Json::String(s) => {
				if node.min_length.is_some() || node.max_length.is_some() {
					let len = s.chars().count() as u64;
					if let Some(min) = node.min_length
						&& len < min
					{
						fail!(
							path,
							Kind::Other,
							false,
							plural(min, "Must be at least", "character", " long"),
							None
						);
					}
					if let Some(max) = node.max_length
						&& len > max
					{
						fail!(
							path,
							Kind::Other,
							false,
							plural(max, "Must be at most", "character", " long"),
							None
						);
					}
				}
				if let Some((re, source)) = &node.pattern
					&& !re.is_match(s)
				{
					let message = node
						.pattern_message
						.clone()
						.unwrap_or_else(|| format!("Must match the pattern `{source}`"));
					fail!(path, Kind::Other, false, message, None);
				}
			},
			Json::Array(items) => {
				let len = items.len() as u64;
				if let Some(min) = node.min_items
					&& len < min
				{
					fail!(path, Kind::Other, false, plural(min, "Must have at least", "item", ""), None);
				}
				if let Some(max) = node.max_items
					&& len > max
				{
					fail!(path, Kind::Other, false, plural(max, "Must have at most", "item", ""), None);
				}
				if node.unique
					&& let Some((first, again)) = duplicate(items)
				{
					fail!(path.index(again), Kind::Other, false, format!("Repeats item {first}"), None);
				}
				for (i, item) in items.iter().enumerate().take(node.prefix.len()) {
					let e = checked!(self.eval(
						node.prefix[i],
						item,
						&path.index(i),
						cx,
						out.as_deref_mut(),
						false
					));
					if !e.valid {
						valid = false;
						if out.is_none() {
							return Eval::invalid();
						}
					}
				}
				seen.items = seen.items.max(node.prefix.len().min(items.len()));
				if let Some(rest) = node.rest {
					if self.nodes[rest as usize].is_false() {
						if items.len() > node.prefix.len() {
							let max = node.prefix.len() as u64;
							fail!(
								path,
								Kind::Other,
								false,
								plural(max, "Must have at most", "item", ""),
								None
							);
						}
					} else {
						for (i, item) in items.iter().enumerate().skip(node.prefix.len()) {
							let e = checked!(self.eval(
								rest,
								item,
								&path.index(i),
								cx,
								out.as_deref_mut(),
								false
							));
							if !e.valid {
								valid = false;
								if out.is_none() {
									return Eval::invalid();
								}
							}
						}
					}
					seen.all_items = true;
				}
				if let Some(contains) = node.contains {
					let mut count = 0u64;
					for (i, item) in items.iter().enumerate() {
						if checked!(self.eval(contains, item, &path.index(i), cx, None, false)).valid {
							count += 1;
							if need {
								seen.contained.push(i);
							}
						}
					}
					let min = node.min_contains.unwrap_or(1);
					if count < min {
						fail!(
							path,
							Kind::Other,
							false,
							plural(min, "Must contain at least", "matching item", ""),
							None
						);
					}
					if let Some(max) = node.max_contains
						&& count > max
					{
						fail!(
							path,
							Kind::Other,
							false,
							plural(max, "Must contain at most", "matching item", ""),
							None
						);
					}
				}
			},
			Json::Object(map) => {
				let len = map.len() as u64;
				if let Some(min) = node.min_properties
					&& len < min
				{
					fail!(
						path,
						Kind::Other,
						false,
						plural(min, "Must have at least", "property", ""),
						None
					);
				}
				if let Some(max) = node.max_properties
					&& len > max
				{
					fail!(
						path,
						Kind::Other,
						false,
						plural(max, "Must have at most", "property", ""),
						None
					);
				}
				for name in &node.required {
					if !map.contains_key(name) {
						fail!(path, Kind::Other, false, format!("Missing property `{name}`"), None);
					}
				}
				for (name, needed) in &node.dependent_required {
					if map.contains_key(name) {
						for other in needed {
							if !map.contains_key(other) {
								fail!(
									path,
									Kind::Other,
									false,
									format!("`{name}` requires `{other}`"),
									None
								);
							}
						}
					}
				}
				if let Some(names) = node.property_names {
					for key in map.keys() {
						let name = Json::String(key.clone());
						if out.is_none() {
							if !checked!(self.eval(names, &name, path, cx, None, false)).valid {
								return Eval::invalid();
							}
							continue;
						}
						let mut inner = Vec::new();
						// Only the wrapped error survives. Keep the first reason, not
						// a second charge.
						let before = cx.issues;
						let result = self.eval(names, &name, path, cx, Some(&mut inner), false);
						let truncated = cx.issues > MAX_ISSUES;
						cx.issues = before;
						if cx.exhausted() {
							return Eval::invalid();
						}
						let accepted = if truncated {
							checked!(self.eval(names, &name, path, cx, None, false)).valid
						} else {
							result.valid
						};
						if !accepted {
							let why = inner
								.iter()
								.find(|i| i.problem.severity == Severity::Error)
								.map_or_else(String::new, |i| {
									format!(": {}", lowercase_first(&i.problem.message))
								});
							fail!(
								path.key(key),
								Kind::Other,
								true,
								format!("Invalid property name `{key}`{why}"),
								None
							);
						}
					}
				}
				for (key, child) in map {
					let at = path.key(key);
					let mut matched = false;
					if let Some(prop) = node.property(key) {
						matched = true;
						let e = checked!(self.eval(prop, child, &at, cx, out.as_deref_mut(), false));
						if !e.valid {
							valid = false;
							if out.is_none() {
								return Eval::invalid();
							}
						}
					}
					for (re, prop) in &node.pattern_properties {
						if re.is_match(key) {
							matched = true;
							let e = checked!(self.eval(*prop, child, &at, cx, out.as_deref_mut(), false));
							if !e.valid {
								valid = false;
								if out.is_none() {
									return Eval::invalid();
								}
							}
						}
					}
					if matched {
						if need {
							seen.props.push(key);
						}
					} else if let Some(additional) = node.additional {
						if self.nodes[additional as usize].is_false() {
							fail!(
								at,
								Kind::Other,
								true,
								format!("Unknown property `{key}`"),
								self.rename(id, key, map)
							);
						} else {
							let e =
								checked!(self.eval(additional, child, &at, cx, out.as_deref_mut(), false));
							if !e.valid {
								valid = false;
								if out.is_none() {
									return Eval::invalid();
								}
							}
						}
					}
				}
				if node.additional.is_some() {
					seen.all_props = true;
				}
				for (name, schema) in &node.dependent_schemas {
					if map.contains_key(name) {
						let e = checked!(self.eval(*schema, value, path, cx, out.as_deref_mut(), need));
						if !e.valid {
							valid = false;
							if out.is_none() {
								return Eval::invalid();
							}
						}
						seen.merge(e.seen);
					}
				}
			},
			_ => {},
		}

		for &sub in &node.all_of {
			let e = checked!(self.eval(sub, value, path, cx, out.as_deref_mut(), need));
			if !e.valid {
				valid = false;
				if out.is_none() {
					return Eval::invalid();
				}
			}
			seen.merge(e.seen);
		}
		if !node.any_of.is_empty()
			&& !checked!(self.branches(
				&node.any_of,
				false,
				value,
				path,
				cx,
				&mut out,
				need,
				&mut seen
			)) {
			valid = false;
			if out.is_none() {
				return Eval::invalid();
			}
		}
		if !node.one_of.is_empty()
			&& !checked!(self.branches(&node.one_of, true, value, path, cx, &mut out, need, &mut seen))
		{
			valid = false;
			if out.is_none() {
				return Eval::invalid();
			}
		}
		if let Some(not) = node.not
			&& checked!(self.eval(not, value, path, cx, None, false)).valid
		{
			fail!(path, Kind::Other, false, "Not allowed here".to_owned(), None);
		}
		if let Some(when) = node.when {
			let cond = checked!(self.eval(when, value, path, cx, None, need));
			let next = if cond.valid {
				seen.merge(cond.seen);
				node.then
			} else {
				node.otherwise
			};
			if let Some(next) = next {
				let e = checked!(self.eval(next, value, path, cx, out.as_deref_mut(), need));
				if !e.valid {
					valid = false;
					if out.is_none() {
						return Eval::invalid();
					}
				}
				seen.merge(e.seen);
			}
		}

		if let Some(rest) = node.unevaluated_items
			&& let Json::Array(items) = value
			&& !seen.all_items
		{
			let closed = self.nodes[rest as usize].is_false();
			for (i, item) in items.iter().enumerate().skip(seen.items) {
				if seen.contained.contains(&i) {
					continue;
				}
				if closed {
					fail!(path.index(i), Kind::Other, false, "Unexpected item".to_owned(), None);
				} else {
					let e =
						checked!(self.eval(rest, item, &path.index(i), cx, out.as_deref_mut(), false));
					if !e.valid {
						valid = false;
						if out.is_none() {
							return Eval::invalid();
						}
					}
				}
			}
			seen.all_items = true;
		}
		if let Some(rest) = node.unevaluated_properties
			&& let Json::Object(map) = value
			&& !seen.all_props
		{
			let closed = self.nodes[rest as usize].is_false();
			for (key, child) in map {
				if seen.props.contains(&key.as_str()) {
					continue;
				}
				let at = path.key(key);
				if closed {
					fail!(
						at,
						Kind::Other,
						true,
						format!("Unknown property `{key}`"),
						self.rename(id, key, map)
					);
				} else {
					let e = checked!(self.eval(rest, child, &at, cx, out.as_deref_mut(), false));
					if !e.valid {
						valid = false;
						if out.is_none() {
							return Eval::invalid();
						}
					}
				}
			}
			seen.all_props = true;
		}

		if node.deprecated
			&& let Some(o) = out
			&& cx.record_issue()
		{
			let message = node.deprecation.clone().unwrap_or_else(|| {
				path
					.last_key()
					.map_or_else(|| "Deprecated".to_owned(), |k| format!("`{k}` is deprecated"))
			});
			o.push(Issue {
				problem: Problem {
					path: path.to_vec(),
					key: path.last_key().is_some(),
					message,
					severity: Severity::Warning,
					fix: None,
				},
				kind:    Kind::Other,
			});
		}
		Eval { valid, seen }
	}

	/// `anyOf` (`one` false) or `oneOf` (`one` true): whether `value`
	/// passes. Failing, it reports the branch that matched best.
	#[expect(clippy::too_many_arguments, reason = "the evaluation context")]
	fn branches<'a>(
		&self,
		branches: &[Id],
		one: bool,
		value: &'a Json,
		path: &Path<'_>,
		cx: &mut Cx,
		out: &mut Option<&mut Vec<Issue>>,
		need: bool,
		seen: &mut Seen<'a>,
	) -> bool {
		let Some(o) = out.as_deref_mut() else {
			let mut passed = 0;
			for &branch in branches {
				let e = self.eval(branch, value, path, cx, None, need);
				if cx.exhausted() {
					return false;
				}
				if e.valid {
					passed += 1;
					seen.merge(e.seen);
					if (!one && !need) || (one && passed > 1) {
						break;
					}
				}
			}
			return if one { passed == 1 } else { passed > 0 };
		};
		// Only retained diagnostics count after a choice. A valid workflow
		// may discard a failed `oneOf` branch for every step in the file.
		let before = cx.issues;
		let mut passed = 0;
		let mut failed: Vec<Vec<Issue>> = Vec::new();
		let mut warnings = Vec::new();
		let mut truncated = false;
		for &branch in branches {
			let mut issues = Vec::new();
			let mut e = self.eval(branch, value, path, cx, (!truncated).then_some(&mut issues), need);
			if cx.issues > MAX_ISSUES {
				// A discarded alternative must not spend the diagnostic budget.
				// Stop ranking failures and finish checking validity and
				// annotations instead.
				truncated = true;
				failed.clear();
				issues.clear();
				cx.issues = before;
				e = self.eval(branch, value, path, cx, None, need);
			}
			if cx.exhausted() {
				return false;
			}
			if e.valid {
				passed += 1;
				seen.merge(e.seen);
				if passed == 1 {
					warnings = issues;
				}
				if !one && !need {
					break;
				}
			} else if !truncated {
				failed.push(issues);
			}
		}
		if truncated && passed == 0 {
			cx.issues = MAX_ISSUES + 1;
			return false;
		}
		cx.issues = before;
		if passed > 1 && one {
			if !cx.record_issue() {
				return false;
			}
			o.push(Issue {
				problem: Problem {
					path:     path.to_vec(),
					key:      false,
					message:  "Matches more than one of the allowed forms".to_owned(),
					severity: Severity::Error,
					fix:      None,
				},
				kind:    Kind::Other,
			});
			return false;
		}
		let retained = if passed > 0 {
			warnings
		} else {
			self.best(failed, path.depth, value, path)
		};
		cx.issues += retained.len();
		o.extend(retained);
		passed > 0
	}

	/// The issues to report for failed branches: one combined issue when
	/// every branch only wants another type or value, else the issues of the
	/// best-matching branch.
	fn best(
		&self,
		mut failed: Vec<Vec<Issue>>,
		depth: usize,
		value: &Json,
		path: &Path<'_>,
	) -> Vec<Issue> {
		let at_root = |i: &Issue| i.problem.path.len() == depth;
		fn errors(b: &[Issue]) -> impl Iterator<Item = &Issue> {
			b.iter().filter(|i| i.problem.severity == Severity::Error)
		}
		let simple = failed.iter().all(|b| {
			let mut e = errors(b);
			e.next()
				.is_some_and(|i| at_root(i) && i.kind != Kind::Other)
				&& e.next().is_none()
		});
		if simple {
			let mut types = 0;
			let mut choices: Vec<Json> = Vec::new();
			let mut all_choices = true;
			for issue in failed.iter().flat_map(|b| errors(b)) {
				match issue.kind {
					Kind::Type(t) => {
						types |= t;
						all_choices = false;
					},
					Kind::Choice(id) => {
						for v in self.choices_of(id) {
							if !choices.iter().any(|c| json_eq(c, v)) {
								choices.push(v.clone());
							}
						}
					},
					Kind::Other => {},
				}
			}
			let (message, fix, kind) = if all_choices {
				(choice_message(&choices), closest_value(&choices, value), Kind::Other)
			} else if types != 0
				&& failed
					.iter()
					.all(|b| errors(b).all(|i| matches!(i.kind, Kind::Type(_))))
			{
				(type_message(types), None, Kind::Type(types))
			} else {
				(String::new(), None, Kind::Other)
			};
			if !message.is_empty() {
				return vec![Issue {
					problem: Problem {
						path: path.to_vec(),
						key: false,
						message,
						severity: Severity::Error,
						fix,
					},
					kind,
				}];
			}
		}
		let best = (0..failed.len())
			.min_by_key(|&i| self.score(&failed[i], depth))
			.unwrap_or(0);
		if failed.is_empty() {
			Vec::new()
		} else {
			failed.swap_remove(best)
		}
	}

	/// How badly a branch failed, its issues' paths `depth` long at its
	/// root: a wrong type there, a wrong discriminating value (a `const`)
	/// one level down, then the number of errors. Lower is better.
	pub(super) fn score(&self, issues: &[Issue], depth: usize) -> (bool, bool, usize) {
		let errors = || {
			issues
				.iter()
				.filter(|i| i.problem.severity == Severity::Error)
		};
		let root_type =
			errors().any(|i| matches!(i.kind, Kind::Type(_)) && i.problem.path.len() == depth);
		let discriminator = errors().any(|i| match i.kind {
			Kind::Choice(id) => i.problem.path.len() == depth + 1 && self.choices_of(id).len() == 1,
			_ => false,
		});
		(root_type, discriminator, errors().count())
	}

	/// The values `id`'s `enum` or `const` allows.
	fn choices_of(&self, id: Id) -> &[Json] {
		let node = &self.nodes[id as usize];
		node
			.enumeration
			.as_deref()
			.or_else(|| node.constant.as_ref().map(std::slice::from_ref))
			.unwrap_or_default()
	}

	/// Where a dynamic reference leads in scope `cx`.
	fn dynamic_target(&self, dynamic: &super::compile::Dynamic, cx: &Cx) -> Option<Id> {
		let target = self.refs[dynamic.slot as usize].target?;
		let resource = &self.resources[self.nodes[target as usize].resource as usize];
		if let Some(anchor) = &dynamic.anchor {
			if resource.dynamic_anchors.get(anchor) != Some(&target) {
				return Some(target);
			}
			cx.scope
				.iter()
				.find_map(|&r| {
					self.resources[r as usize]
						.dynamic_anchors
						.get(anchor)
						.copied()
				})
				.or(Some(target))
		} else {
			if !resource.recursive_anchor {
				return Some(target);
			}
			cx.scope
				.iter()
				.map(|&r| &self.resources[r as usize])
				.find(|r| r.recursive_anchor)
				.map_or(Some(target), |r| Some(r.root))
		}
	}

	/// The known property closest to unknown `key` that the object does
	/// not have yet.
	fn rename(&self, id: Id, key: &str, map: &serde_json::Map<String, Json>) -> Option<Fix> {
		let mut names = Vec::new();
		self.known_names(id, &mut names, &mut HashMap::new(), 0);
		closest(key, names.into_iter().filter(|n| !map.contains_key(*n))).map(Fix::Rename)
	}

	/// The property names `id` and its in-place subschemas name.
	fn known_names<'s>(
		&'s self,
		id: Id,
		out: &mut Vec<&'s str>,
		visited: &mut HashMap<Id, usize>,
		depth: usize,
	) {
		if depth > 32 || visited.get(&id).is_some_and(|&d| d <= depth) {
			return;
		}
		visited.insert(id, depth);
		let node = &self.nodes[id as usize];
		for (name, _) in &node.properties {
			if !out.contains(&name.as_str()) {
				out.push(name);
			}
		}
		let reference = node.reference.and_then(|s| self.refs[s as usize].target);
		let dynamic = node
			.dynamic
			.as_ref()
			.and_then(|d| self.refs[d.slot as usize].target);
		let subs = node.all_of.iter().chain(&node.any_of).chain(&node.one_of);
		let conditional = [node.then, node.otherwise, reference, dynamic];
		for sub in subs.copied().chain(conditional.into_iter().flatten()) {
			self.known_names(sub, out, visited, depth + 1);
		}
		for (_, sub) in &node.dependent_schemas {
			self.known_names(*sub, out, visited, depth + 1);
		}
	}
}

/// Whether `value` has one of the types in `types`.
pub(super) fn has_type(value: &Json, types: u8) -> bool {
	let bit = match value {
		Json::Null => ty::NULL,
		Json::Bool(_) => ty::BOOLEAN,
		Json::Object(_) => ty::OBJECT,
		Json::Array(_) => ty::ARRAY,
		Json::String(_) => ty::STRING,
		Json::Number(n) => {
			let integer = n.is_i64()
				|| n.is_u64()
				|| n
					.as_f64()
					.is_some_and(|f| f.is_finite() && f.fract() == 0.0);
			return types & ty::NUMBER != 0 || (integer && types & ty::INTEGER != 0);
		},
	};
	types & bit != 0
}

/// `Must be a string or a number`.
pub(super) fn type_message(types: u8) -> String {
	let mut names = Vec::new();
	for (bit, name) in [
		(ty::STRING, "a string"),
		(ty::NUMBER, "a number"),
		(ty::INTEGER, "an integer"),
		(ty::BOOLEAN, "a boolean"),
		(ty::OBJECT, "an object"),
		(ty::ARRAY, "an array"),
		(ty::NULL, "null"),
	] {
		if types & bit != 0 && !(bit == ty::INTEGER && types & ty::NUMBER != 0) {
			names.push(name);
		}
	}
	match names.split_last() {
		Some((last, [])) => format!("Must be {last}"),
		Some((last, rest)) => format!("Must be {} or {last}", rest.join(", ")),
		None => "Wrong type".to_owned(),
	}
}

/// `Expected one of: a, b, c, …`.
fn choice_message(values: &[Json]) -> String {
	match values {
		[] => "Not allowed here".to_owned(),
		[one] => format!("Expected {}", render(one)),
		_ => {
			let mut message = String::from("Expected one of: ");
			for (i, v) in values.iter().take(LISTED).enumerate() {
				if i > 0 {
					message.push_str(", ");
				}
				message.push_str(&render(v));
			}
			if values.len() > LISTED {
				message.push_str(", …");
			}
			message
		},
	}
}

/// A value as a message shows it: strings bare, the rest as JSON.
fn render(value: &Json) -> String {
	match value {
		Json::String(s) => s.clone(),
		v => v.to_string(),
	}
}

/// `Must have at least 2 items`.
fn plural(n: u64, lead: &str, noun: &str, tail: &str) -> String {
	let noun = match (n, noun) {
		(1, _) => noun.to_owned(),
		(_, "property") => "properties".to_owned(),
		_ => format!("{noun}s"),
	};
	format!("{lead} {n} {noun}{tail}")
}

/// A number as a message shows it (`3`, not `3.0`).
fn number(n: f64) -> String {
	if n.fract() == 0.0 && n.abs() < 1e15 {
		format!("{}", n as i64)
	} else {
		n.to_string()
	}
}

fn lowercase_first(s: &str) -> String {
	let mut chars = s.chars();
	chars
		.next()
		.map_or_else(String::new, |c| c.to_lowercase().chain(chars).collect())
}

fn is_multiple(n: f64, m: f64) -> bool {
	let q = n / m;
	q.is_finite() && (q - q.round()).abs() < 1e-9
}

/// JSON equality as JSON Schema defines it: `1` equals `1.0`.
pub(super) fn json_eq(a: &Json, b: &Json) -> bool {
	match (a, b) {
		(Json::Number(x), Json::Number(y)) => {
			x == y || matches!((x.as_f64(), y.as_f64()), (Some(x), Some(y)) if x == y)
		},
		(Json::Array(x), Json::Array(y)) => {
			x.len() == y.len() && x.iter().zip(y).all(|(a, b)| json_eq(a, b))
		},
		(Json::Object(x), Json::Object(y)) => {
			x.len() == y.len()
				&& x
					.iter()
					.all(|(k, v)| y.get(k).is_some_and(|w| json_eq(v, w)))
		},
		_ => a == b,
	}
}

/// A hash consistent with [`json_eq`].
fn json_hash(value: &Json, h: &mut impl std::hash::Hasher) {
	use std::hash::Hash;
	match value {
		Json::Null => 0u8.hash(h),
		Json::Bool(b) => b.hash(h),
		Json::Number(n) => n.as_f64().unwrap_or(0.0).to_bits().hash(h),
		Json::String(s) => s.hash(h),
		Json::Array(items) => {
			items.len().hash(h);
			for item in items {
				json_hash(item, h);
			}
		},
		// Member order does not matter: hash only the size.
		Json::Object(map) => map.len().hash(h),
	}
}

/// The first repeated item: `(first, again)` indices.
fn duplicate(items: &[Json]) -> Option<(usize, usize)> {
	use std::hash::Hasher as _;
	let mut seen: stencil_hash::HashMap<u64, Vec<usize>> = stencil_hash::HashMap::default();
	for (i, item) in items.iter().enumerate() {
		let mut h = stencil_hash::hasher();
		json_hash(item, &mut h);
		let bucket = seen.entry(h.finish()).or_default();
		if let Some(&first) = bucket.iter().find(|&&j| json_eq(&items[j], item)) {
			return Some((first, i));
		}
		bucket.push(i);
	}
	None
}

/// The closest enum value to `value`: a string differing in case or by at
/// most two edits.
fn closest_value(values: &[Json], value: &Json) -> Option<Fix> {
	let written = value.as_str()?;
	closest(written, values.iter().filter_map(Json::as_str)).map(|s| Fix::Value(Json::String(s)))
}

/// The candidate closest to `name`: equal ignoring case, else at most two
/// edits away (and fewer than its length).
pub(super) fn closest<'a>(
	name: &str,
	candidates: impl Iterator<Item = &'a str> + Clone,
) -> Option<String> {
	if let Some(same) = candidates
		.clone()
		.find(|c| *c != name && c.eq_ignore_ascii_case(name))
	{
		return Some(same.to_owned());
	}
	let limit = 2.min(name.chars().count().saturating_sub(1));
	candidates
		.filter(|c| *c != name)
		.map(|c| (distance(name, c, limit), c))
		.filter(|(d, _)| *d <= limit)
		.min_by_key(|(d, _)| *d)
		.map(|(_, c)| c.to_owned())
}

/// Levenshtein distance between `a` and `b`, case-insensitive; anything
/// past `limit` reports `limit + 1`.
fn distance(a: &str, b: &str, limit: usize) -> usize {
	let a: Vec<char> = a.chars().flat_map(char::to_lowercase).collect();
	let b: Vec<char> = b.chars().flat_map(char::to_lowercase).collect();
	if a.len().abs_diff(b.len()) > limit {
		return limit + 1;
	}
	let mut prev: Vec<usize> = (0..=b.len()).collect();
	let mut row = vec![0; b.len() + 1];
	for (i, ca) in a.iter().enumerate() {
		row[0] = i + 1;
		let mut best = row[0];
		for (j, cb) in b.iter().enumerate() {
			row[j + 1] = (prev[j] + usize::from(ca != cb))
				.min(prev[j + 1] + 1)
				.min(row[j] + 1);
			best = best.min(row[j + 1]);
		}
		if best > limit {
			return limit + 1;
		}
		std::mem::swap(&mut prev, &mut row);
	}
	prev[b.len()]
}
