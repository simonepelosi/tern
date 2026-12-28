//! actionlint-style checks over a workflow, with spans into its text.

use std::ops::Range;

use super::{
	Action, Job, Problem, Workflow,
	expr::{self, CONTEXTS, Expr, FUNCTIONS},
	read::{items, text as scalar},
};
use crate::{NodeId, Seg, Tree, Value, schema::Severity};

/// Each action's oldest supported major: the first whose `action.yml`
/// runs on node20 or newer (checked against `runs.using` at each major
/// tag). Older majors run on retired runtimes or services.
const FLOORS: [(&str, u32); 9] = [
	("actions/upload-artifact", 4),
	("actions/download-artifact", 4),
	("actions/cache", 4),
	("actions/checkout", 4),
	("actions/setup-node", 4),
	("actions/setup-python", 5),
	("actions/setup-go", 5),
	("actions/setup-java", 4),
	("actions/setup-dotnet", 4),
];

/// GitHub-hosted runner labels.
const RUNNERS: [&str; 24] = [
	"ubuntu-latest",
	"ubuntu-24.04",
	"ubuntu-22.04",
	"ubuntu-24.04-arm",
	"ubuntu-22.04-arm",
	"ubuntu-slim",
	"windows-latest",
	"windows-2025",
	"windows-2022",
	"windows-11-arm",
	"macos-latest",
	"macos-26",
	"macos-15",
	"macos-14",
	"macos-13",
	"macos-15-intel",
	"macos-latest-large",
	"macos-15-large",
	"macos-14-large",
	"macos-13-large",
	"macos-latest-xlarge",
	"macos-15-xlarge",
	"macos-14-xlarge",
	"macos-13-xlarge",
];

/// See [`super::deprecated`].
pub(super) fn deprecated(action: &Action) -> Option<&'static str> {
	let major: u32 = action
		.at
		.strip_prefix('v')?
		.split('.')
		.next()?
		.parse()
		.ok()?;
	const MAJORS: [&str; 6] = ["v0", "v1", "v2", "v3", "v4", "v5"];
	FLOORS
		.iter()
		.find(|(repo, floor)| action.repo.eq_ignore_ascii_case(repo) && major < *floor)
		.map(|&(_, floor)| MAJORS[floor as usize])
}

/// Edit distance between `a` and `b`, a swap of neighbours counting one.
fn distance(a: &str, b: &str) -> usize {
	let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
	let mut d = vec![vec![0; b.len() + 1]; a.len() + 1];
	for (i, row) in d.iter_mut().enumerate() {
		row[0] = i;
	}
	for (j, cell) in d[0].iter_mut().enumerate() {
		*cell = j;
	}
	for i in 1..=a.len() {
		for j in 1..=b.len() {
			let cost = usize::from(a[i - 1] != b[j - 1]);
			let mut v = (d[i - 1][j - 1] + cost)
				.min(d[i - 1][j] + 1)
				.min(d[i][j - 1] + 1);
			if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
				v = v.min(d[i - 2][j - 2] + 1);
			}
			d[i][j] = v;
		}
	}
	d[a.len()][b.len()]
}

/// The candidate closest to `name`, when it is close enough to be a typo.
fn closest<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
	let limit = (name.chars().count() / 3).clamp(1, 3);
	candidates
		.into_iter()
		.map(|c| (distance(&name.to_ascii_lowercase(), &c.to_ascii_lowercase()), c))
		.filter(|&(d, _)| d <= limit)
		.min_by_key(|&(d, _)| d)
		.map(|(_, c)| c)
}

struct Lint<'a> {
	wf:   &'a Workflow,
	tree: &'a Tree,
	text: &'a str,
	out:  Vec<Problem>,
}

impl Lint<'_> {
	fn push(
		&mut self,
		span: Range<usize>,
		severity: Severity,
		message: String,
		fix: Option<(String, String)>,
	) {
		self.out.push(Problem { span, message, severity, fix });
	}

	fn error(&mut self, span: Range<usize>, message: String) {
		self.push(span, Severity::Error, message, None);
	}

	/// An error at `span` with a "did you mean" fix when `close` is there.
	fn typo(&mut self, span: Range<usize>, message: String, close: Option<&str>) {
		let fix = close.map(|c| (self.requote(&span, c), format!("Change to `{c}`")));
		let message = match close {
			Some(c) => format!("{message}; did you mean `{c}`?"),
			None => message,
		};
		self.push(span, Severity::Error, message, fix);
	}

	/// `new` in the quotes the scalar at `span` has.
	fn requote(&self, span: &Range<usize>, new: &str) -> String {
		match self.text.as_bytes().get(span.start) {
			Some(&q @ (b'"' | b'\'')) if span.len() > 1 => format!("{q}{new}{q}", q = char::from(q)),
			_ => new.to_owned(),
		}
	}

	fn job_index(&self, id: &str) -> Option<usize> {
		self.wf.jobs.iter().position(|j| j.id == id)
	}

	fn needs(&mut self) {
		for job in &self.wf.jobs {
			let Some(needs) = self.tree.child(job.node, "needs") else {
				continue;
			};
			for item in items(self.tree, needs) {
				let Some(name) = scalar(self.tree, item) else {
					continue;
				};
				if self.job_index(&name).is_none() {
					let close = closest(
						&name,
						self
							.wf
							.jobs
							.iter()
							.map(|j| j.id.as_str())
							.filter(|&j| j != job.id),
					);
					let span = self.tree.node(item).span.clone();
					self.typo(span, format!("`{}` needs `{name}`, which isn't a job", job.id), close);
				}
			}
		}
		// Cycles: a depth-first walk, reporting each edge back into the path.
		let n = self.wf.jobs.len();
		let mut state = vec![0u8; n];
		let mut path = Vec::new();
		for start in 0..n {
			self.cycle(start, &mut state, &mut path);
		}
	}

	fn cycle(&mut self, i: usize, state: &mut [u8], path: &mut Vec<usize>) {
		if state[i] != 0 {
			return;
		}
		state[i] = 1;
		path.push(i);
		let job = &self.wf.jobs[i];
		let needs = self
			.tree
			.child(job.node, "needs")
			.map_or_else(Vec::new, |n| items(self.tree, n));
		for item in needs {
			let Some(j) = scalar(self.tree, item).and_then(|name| self.job_index(&name)) else {
				continue;
			};
			if state[j] == 1 {
				let from = path.iter().position(|&p| p == j).unwrap_or_default();
				let mut names: Vec<&str> = path[from..]
					.iter()
					.map(|&p| self.wf.jobs[p].id.as_str())
					.collect();
				names.push(&self.wf.jobs[j].id);
				let span = self.tree.node(item).span.clone();
				self.error(span, format!("needs go round in a cycle: {}", names.join(" → ")));
			} else {
				self.cycle(j, state, path);
			}
		}
		path.pop();
		state[i] = 2;
	}

	fn step_ids(&mut self) {
		for job in &self.wf.jobs {
			let mut seen = Vec::new();
			for step in &job.steps {
				let Some(id) = &step.id else { continue };
				if seen.contains(&id) {
					let span = self
						.tree
						.child(step.node, "id")
						.map_or(0..0, |n| self.tree.node(n).span.clone());
					self.error(span, format!("step id `{id}` is already used in `{}`", job.id));
				}
				seen.push(id);
			}
		}
	}

	/// The bytes of `action`'s ref in the text.
	fn ref_span(&self, action: &Action) -> Range<usize> {
		let span = self.tree.node(action.node).span.clone();
		match self.text[span.clone()].rfind('@') {
			Some(at) => {
				let start = span.start + at + 1;
				start..(start + action.at.len()).min(span.end)
			},
			None => span,
		}
	}

	fn actions(&mut self) {
		let wf = self.wf;
		let all = wf.jobs.iter().flat_map(|j| {
			j.uses
				.iter()
				.chain(j.steps.iter().filter_map(|s| s.uses.as_ref()))
		});
		for a in all {
			if a.local || a.docker {
				continue;
			}
			let owner = a.repo.split('/').next().unwrap_or_default();
			let first_party =
				owner.eq_ignore_ascii_case("actions") || owner.eq_ignore_ascii_case("github");
			if !first_party && matches!(a.at.as_str(), "main" | "master") {
				let span = self.ref_span(a);
				self.push(
					span,
					Severity::Warning,
					format!("`{}` follows the `{}` branch; pin a release or a commit", a.repo, a.at),
					None,
				);
			}
			if let Some(to) = deprecated(a) {
				let span = self.ref_span(a);
				self.push(
					span,
					Severity::Warning,
					format!("`{}@{}` is deprecated: use {to} or newer", a.repo, a.at),
					Some((to.to_owned(), format!("Update to {to}"))),
				);
			}
		}
	}

	fn commands(&mut self) {
		for job in &self.wf.jobs {
			for step in &job.steps {
				let Some(run) = self.tree.child(step.node, "run") else {
					continue;
				};
				let span = self.tree.node(run).span.clone();
				let src = &self.text[span.clone()];
				for (cmd, file) in [("::set-output", "GITHUB_OUTPUT"), ("::save-state", "GITHUB_STATE")]
				{
					for (at, _) in src.match_indices(cmd) {
						let at = span.start + at;
						let (range, fix) = match command_fix(self.text, at, cmd, file) {
							Some((range, new)) => (range, Some((new, format!("Write to ${file}")))),
							None => (at..at + cmd.len(), None),
						};
						let message = format!("`{cmd}` is deprecated; append to ${file} instead");
						self.push(range, Severity::Warning, message, fix);
					}
				}
			}
		}
	}

	fn runners(&mut self) {
		for job in &self.wf.jobs {
			let Some(r) = self.tree.child(job.node, "runs-on") else {
				continue;
			};
			if self.tree.node(r).value == Value::Map {
				continue;
			}
			let labels = items(self.tree, r);
			let texts: Vec<String> = labels
				.iter()
				.filter_map(|&l| scalar(self.tree, l))
				.collect();
			if texts
				.iter()
				.any(|t| t.contains("${{") || t.eq_ignore_ascii_case("self-hosted"))
			{
				continue;
			}
			for (&node, label) in labels.iter().zip(&texts) {
				if RUNNERS.iter().any(|r| r.eq_ignore_ascii_case(label)) {
					continue;
				}
				let span = self.tree.node(node).span.clone();
				let close = closest(label, RUNNERS);
				let fix = close.map(|c| (self.requote(&span, c), format!("Change to `{c}`")));
				let message = match close {
					Some(c) => {
						format!("`{label}` isn't a GitHub-hosted runner label; did you mean `{c}`?")
					},
					None => format!("`{label}` isn't a GitHub-hosted runner label"),
				};
				self.push(span, Severity::Warning, message, fix);
			}
		}
	}

	fn expressions(&mut self) {
		for id in self.tree.ids() {
			let node = self.tree.node(id);
			let Value::Str(value) = &node.value else {
				continue;
			};
			let src = &self.text[node.span.clone()];
			if node.name() == Some("if") && !value.contains("${{") {
				let (base, body) = match src.as_bytes().first() {
					Some(&quote @ (b'"' | b'\'')) => {
						let body = &src[1..];
						// An escaped final quote is part of the expression.
						let escape = if quote == b'"' { b'\\' } else { quote };
						let body = body
							.strip_suffix(char::from(quote))
							.filter(|s| {
								let escapes = s.bytes().rev().take_while(|&b| b == escape).count();
								escapes.is_multiple_of(2)
							})
							.unwrap_or(body);
						(node.span.start + 1, body)
					},
					Some(b'|' | b'>') => (node.span.start, value.as_str()),
					_ => (node.span.start, src),
				};
				self.expression(id, body, base);
				continue;
			}
			for found in expr::spans(src) {
				match found {
					Ok(inner) => self.expression(id, &src[inner.clone()], node.span.start + inner.start),
					Err(open) => {
						let at = node.span.start + open;
						self.error(at..at + 3, "`${{` isn't closed with `}}`".into());
					},
				}
			}
		}
	}

	/// Checks expression `body`, at byte `base` of the text, in node `id`.
	fn expression(&mut self, id: NodeId, body: &str, base: usize) {
		let clamp = |r: Range<usize>| {
			(base + r.start).min(self.text.len())..(base + r.end).min(self.text.len())
		};
		let e = match expr::parse(body) {
			Ok(e) => e,
			Err((message, span)) => {
				self.error(clamp(span), format!("this expression doesn't parse: {message}"));
				return;
			},
		};
		let path = self.tree.path(id);
		let job = match path.as_slice() {
			[Seg::Key(jobs), Seg::Key(job), ..] if jobs == "jobs" => {
				self.job_index(job).map(|i| &self.wf.jobs[i])
			},
			_ => None,
		};
		let step = match path.as_slice() {
			[_, _, Seg::Key(steps), Seg::Index(i), ..] if steps == "steps" => Some(*i),
			_ => None,
		};
		let in_strategy = matches!(path.get(2), Some(Seg::Key(k)) if k == "strategy");
		let mut found = Vec::new();
		e.walk(&mut |e| match e {
			Expr::Ident { name, span } if !CONTEXTS.contains(&name.to_ascii_lowercase().as_str()) => {
				found.push(Found::Context(name.clone(), clamp(span.clone())));
			},
			Expr::Call { name, span, .. }
				if !FUNCTIONS.contains(&name.to_ascii_lowercase().as_str()) =>
			{
				found.push(Found::Function(name.clone(), clamp(span.clone())));
			},
			_ => {
				if let Some((root, name, span)) = e.member() {
					found.push(Found::Member(root.to_ascii_lowercase(), name.to_owned(), clamp(span)));
				}
			},
		});
		for f in found {
			match f {
				Found::Context(name, span) => {
					let close = closest(&name, CONTEXTS);
					self.typo(span, format!("`{name}` isn't a context"), close);
				},
				Found::Function(name, span) => {
					self.error(span, format!("`{name}` isn't a function expressions have"));
				},
				Found::Member(root, name, span) => {
					if let Some(job) = job {
						self.member(job, step, in_strategy, &root, &name, span);
					}
				},
			}
		}
	}

	fn member(
		&mut self,
		job: &Job,
		step: Option<usize>,
		in_strategy: bool,
		root: &str,
		name: &str,
		span: Range<usize>,
	) {
		if name == "*" {
			return;
		}
		match root {
			"matrix" if !in_strategy => match &job.matrix {
				None => self.error(span, format!("`{}` has no matrix", job.id)),
				Some(m) if !m.dynamic && !m.keys.iter().any(|k| k == name) => {
					let close = closest(name, m.keys.iter().map(String::as_str));
					self.typo(span, format!("matrix.{name} isn't in `{}`'s matrix", job.id), close);
				},
				Some(_) => {},
			},
			"steps" => {
				let before = &job.steps[..step.unwrap_or(job.steps.len()).min(job.steps.len())];
				if before.iter().any(|s| s.id.as_deref() == Some(name)) {
					return;
				}
				if step
					.and_then(|i| job.steps.get(i))
					.is_some_and(|s| s.id.as_deref() == Some(name))
				{
					self.error(span, format!("step `{name}` can't read its own outputs"));
				} else if job.steps.iter().any(|s| s.id.as_deref() == Some(name)) {
					self.error(span, format!("step `{name}` runs after this one"));
				} else {
					let close = closest(name, before.iter().filter_map(|s| s.id.as_deref()));
					self.typo(
						span,
						format!("`{}` has no step with id `{name}` before this", job.id),
						close,
					);
				}
			},
			"needs" if !job.needs.iter().any(|n| n == name) => {
				let close = closest(name, job.needs.iter().map(String::as_str));
				self.typo(span, format!("needs.{name} isn't in `{}`'s needs", job.id), close);
			},
			_ => {},
		}
	}
}

/// What an expression names that may be wrong.
enum Found {
	Context(String, Range<usize>),
	Function(String, Range<usize>),
	Member(String, String, Range<usize>),
}

/// The replacement of `echo "::set-output name=N::V"` (from its quote to
/// the line's end) by an append to `$file`, when the command at `at` is
/// written that way.
fn command_fix(text: &str, at: usize, cmd: &str, file: &str) -> Option<(Range<usize>, String)> {
	let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
	let line_end = text[at..].find(['\n', '\r']).map_or(text.len(), |i| at + i);
	let before = &text[line_start..at];
	let (start, quote) = match before.as_bytes().last() {
		Some(&q @ (b'"' | b'\'')) => (at - 1, Some(char::from(q))),
		_ => (at, None),
	};
	if !text[line_start..start].trim_end().ends_with("echo") {
		return None;
	}
	let rest = text[at + cmd.len()..line_end].strip_prefix(" name=")?;
	let (name, value) = rest.split_once("::")?;
	let (value, end) = match quote {
		Some(q) => {
			let close = value.rfind(q)?;
			(&value[..close], line_end - (value.len() - close) + 1)
		},
		None => (value.trim_end(), line_end - (value.len() - value.trim_end().len())),
	};
	if name.is_empty() || name.contains(char::is_whitespace) {
		return None;
	}
	let q = quote.unwrap_or('"');
	Some((start..end, format!("{q}{name}={value}{q} >> \"${file}\"")))
}

/// See [`super::lint`].
pub(super) fn lint(wf: &Workflow, tree: &Tree, text: &str) -> Vec<Problem> {
	let mut l = Lint { wf, tree, text, out: Vec::new() };
	l.needs();
	l.step_ids();
	l.actions();
	l.commands();
	l.runners();
	l.expressions();
	let mut out = l.out;
	out.sort_by_key(|p| (p.span.start, p.span.end));
	out
}
