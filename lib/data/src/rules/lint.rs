//! Static problems of rules files.

use std::fmt::Write as _;

use stencil_hash::HashMap;

use super::{Attr, Flavor, Lint, Rule, Rules, State, edit::key};
use crate::schema::Severity;

/// Attribute names git and GitHub act on (macros defined in the file
/// aside).
const KNOWN: &[&str] = &[
	"text",
	"eol",
	"binary",
	"diff",
	"merge",
	"filter",
	"whitespace",
	"export-ignore",
	"export-subst",
	"delta",
	"encoding",
	"working-tree-encoding",
	"ident",
	"crlf",
	"lockable",
	"conflict-marker-size",
	"linguist-generated",
	"linguist-vendored",
	"linguist-documentation",
	"linguist-detectable",
	"linguist-language",
];

/// How deep macro expansion goes (macros naming macros).
const MAX_MACRO_DEPTH: usize = 8;

pub(super) fn lint(rules: &Rules) -> Vec<Lint> {
	let mut out = Vec::new();
	let mut macros = MacroText {
		definitions: rules
			.macros
			.iter()
			.map(|m| (m.name.as_str(), m.attrs.as_slice()))
			.collect(),
		cache:       HashMap::default(),
	};
	for (i, r) in rules.rules.iter().enumerate() {
		if star_misuse(&r.pattern) {
			out.push(warn(
				i,
				r.pattern_span.clone(),
				"** spans folders only as a whole path part (a/**/b); here it works like *",
			));
		}
		match rules.flavor {
			Flavor::Ignore => {
				if r.span.end > r.pattern_span.end {
					out.push(Lint {
						fix: Some((String::new(), "remove the trailing spaces".to_owned())),
						..warn(
							i,
							r.pattern_span.end..r.span.end,
							"Git drops trailing spaces; escape the last one as \"\\ \" to keep them",
						)
					});
				}
				if r.negated {
					reinclude(rules, i, &mut out);
				}
			},
			Flavor::Attributes => attributes(r, i, &mut macros, &mut out),
		}
		repeats(rules, i, &mut out);
	}
	out.sort_by_key(|l| (l.rule, l.span.start));
	out
}

fn warn(rule: usize, span: std::ops::Range<usize>, message: &str) -> Lint {
	Lint { rule, span, message: message.to_owned(), severity: Severity::Warning, fix: None }
}

/// The bytes of a rule worth underlining: its pattern through its last
/// attribute.
fn body(r: &Rule) -> std::ops::Range<usize> {
	r.pattern_span.start..r.attrs.last().map_or(r.pattern_span.end, |a| a.span.end)
}

/// Whether `pattern` holds a run of `*` longer than one that is not a whole
/// `**` path part.
const fn star_misuse(pattern: &str) -> bool {
	let b = pattern.as_bytes();
	let mut i = 0;
	while i < b.len() {
		match b[i] {
			b'\\' => i += 2,
			b'*' => {
				let start = i;
				while i < b.len() && b[i] == b'*' {
					i += 1;
				}
				let whole = (start == 0 || b[start - 1] == b'/') && (i == b.len() || b[i] == b'/');
				if i - start >= 2 && !(whole && i - start == 2) {
					return true;
				}
			},
			_ => i += 1,
		}
	}
	false
}

/// Duplicates (reported on the later copy) and rules a later one undoes
/// (reported on the earlier).
fn repeats(rules: &Rules, i: usize, out: &mut Vec<Lint>) {
	let r = &rules.rules[i];
	let same_paths =
		|o: &Rule| o.pattern == r.pattern && o.dir_only == r.dir_only && o.negated == r.negated;
	let flips =
		|o: &Rule| o.pattern == r.pattern && o.dir_only == r.dir_only && o.negated != r.negated;
	let ignore = rules.flavor == Flavor::Ignore;
	// The nearest earlier copy, unless (ignore files) a negation between
	// them makes this one needed again.
	let earlier = rules.rules[..i]
		.iter()
		.rposition(|o| key(o) == key(r) || (ignore && flips(o)));
	if let Some(j) = earlier.filter(|&j| key(&rules.rules[j]) == key(r)) {
		out.push(warn(i, body(r), &format!("Repeats line {}", rules.rules[j].line)));
		return;
	}
	let later = &rules.rules[i + 1..];
	match rules.flavor {
		Flavor::Ignore => {
			let next = later.iter().find(|o| same_paths(o) || flips(o));
			if let Some(o) = next.filter(|o| flips(o)) {
				let message = if r.negated {
					format!("Line {} ignores these paths again, so this rule has no effect", o.line)
				} else {
					format!("Line {} re-includes everything this rule ignores", o.line)
				};
				out.push(warn(i, body(r), &message));
			}
		},
		Flavor::Attributes => {
			if r.attrs.is_empty() {
				return;
			}
			let covers = |o: &&Rule| {
				same_paths(o)
					&& key(o) != key(r)
					&& r
						.attrs
						.iter()
						.all(|a| o.attrs.iter().any(|b| b.name == a.name))
			};
			if let Some(o) = later.iter().find(covers) {
				out.push(warn(
					i,
					body(r),
					&format!(
						"Line {} sets these attributes for the same paths, so this rule has no effect",
						o.line
					),
				));
			}
		},
	}
}

/// A `!` rule under a folder an earlier rule excludes: git never looks
/// inside an excluded folder, so nothing in it comes back.
fn reinclude(rules: &Rules, n: usize, out: &mut Vec<Lint>) {
	let neg = &rules.rules[n];
	let root = neg.pattern.starts_with('/');
	let comps: Vec<&str> = neg.pattern.trim_start_matches('/').split('/').collect();
	for k in 1..comps.len() {
		if comps[..k].iter().any(|c| has_glob(c)) {
			return;
		}
		let dir = comps[..k].join("/");
		let decider = rules.rules[..n].iter().rposition(|r| matches_dir(r, &dir));
		let Some(ri) = decider.filter(|&ri| !rules.rules[ri].negated) else {
			continue;
		};
		let r = &rules.rules[ri];
		let lead = if root { "/" } else { "" };
		let mut lint = Lint {
			span: r.pattern_span.clone(),
			message: format!("{dir}/ is excluded by line {}, so nothing inside comes back", r.line),
			severity: Severity::Error,
			..warn(n, 0..0, "")
		};
		let literal =
			!has_glob(&r.pattern) && !r.pattern.starts_with(['#', '!']) && !r.pattern.ends_with(' ');
		if literal {
			let nl = line_break(rules);
			let mut fix = format!("{}/*", r.pattern);
			let mut again = Vec::new();
			for j in k + 1..comps.len() {
				let sub = comps[..j].join("/");
				let _ = write!(fix, "{nl}!{lead}{sub}/{nl}{lead}{sub}/*");
				again.push(format!("{lead}{sub}/"));
			}
			let label = if again.is_empty() {
				format!("use {}/*", r.pattern)
			} else {
				format!("use {}/* and re-include {}", r.pattern, again.join(", "))
			};
			lint.fix = Some((fix, label));
		}
		out.push(lint);
		return;
	}
}

/// Whether ignore rule `r` matches folder `dir` (relative, no leading `/`).
fn matches_dir(r: &Rule, dir: &str) -> bool {
	if r.anchored {
		super::glob::matches(r.pattern.trim_start_matches('/').as_bytes(), dir.as_bytes())
	} else {
		let base = dir.rsplit('/').next().unwrap_or(dir);
		super::glob::matches(r.pattern.as_bytes(), base.as_bytes())
	}
}

fn has_glob(s: &str) -> bool {
	s.contains(['*', '?', '[', '\\'])
}

/// The file's line break, as far as rules on consecutive lines tell.
fn line_break(rules: &Rules) -> &'static str {
	rules
		.rules
		.windows(2)
		.find(|w| w[1].line == w[0].line + 1)
		.map_or("\n", |w| {
			if w[1].span.start - w[0].span.end == 2 {
				"\r\n"
			} else {
				"\n"
			}
		})
}

/// Attributes-file problems of rule `i`.
fn attributes<'a>(r: &'a Rule, i: usize, macros: &mut MacroText<'a>, out: &mut Vec<Lint>) {
	if r.negated {
		out.push(Lint {
			severity: Severity::Error,
			..warn(
				i,
				r.pattern_span.clone(),
				"Attributes files cannot negate patterns: git skips this line",
			)
		});
	}
	for a in &r.attrs {
		if a.name.is_empty() {
			continue;
		}
		let name = name_span(a);
		if a.name == "crlf" {
			let fix = match &a.state {
				State::Set => Some("text"),
				State::Unset => Some("-text"),
				State::Value(v) if v == "input" => Some("eol=lf"),
				_ => None,
			};
			out.push(Lint {
				fix: fix.map(|f| (f.to_owned(), format!("use {f}"))),
				..warn(i, a.span.clone(), "crlf is deprecated; use text and eol")
			});
		} else if !KNOWN.contains(&a.name.as_str())
			&& !macros.definitions.contains_key(a.name.as_str())
		{
			out.push(match closest(&a.name) {
				Some(known) => Lint {
					severity: Severity::Error,
					fix: Some((known.to_owned(), format!("use {known}"))),
					..warn(i, name, &format!("Git does not know {}; did you mean {known}?", a.name))
				},
				None => warn(i, name, &format!("Git does not know the attribute {}", a.name)),
			});
		}
	}
	let mut eols = r
		.attrs
		.iter()
		.filter(|a| a.name == "eol" && matches!(a.state, State::Value(_)))
		.peekable();
	if eols.peek().is_some() && macros.unsets_text(&r.attrs, MAX_MACRO_DEPTH) == Some(true) {
		for a in eols {
			out.push(warn(i, a.span.clone(), "eol has no effect: text is unset"));
		}
	}
}

/// The bytes of `a`'s name (its `-` or `!` and `=value` excluded).
fn name_span(a: &Attr) -> std::ops::Range<usize> {
	let start = a.span.start + usize::from(matches!(a.state, State::Unset | State::Unspecified));
	start..start + a.name.len()
}

/// The last definition of each macro and its `text` effect at each remaining
/// depth.
struct MacroText<'a> {
	definitions: HashMap<&'a str, &'a [Attr]>,
	cache:       HashMap<(&'a str, usize), Option<bool>>,
}

impl<'a> MacroText<'a> {
	/// Whether the last `text` assignment unsets it; `None` means no assignment.
	fn unsets_text(&mut self, attrs: &'a [Attr], remaining: usize) -> Option<bool> {
		attrs.iter().rev().find_map(|attr| {
			let name = attr.name.as_str();
			if remaining > 0 && attr.state == State::Set {
				if let Some(&definition) = self.definitions.get(name) {
					// Remaining depth decreases even on a cycle; each summary is
					// computed once.
					let key = (name, remaining);
					let unset = if let Some(&cached) = self.cache.get(&key) {
						cached
					} else {
						let unset = self.unsets_text(definition, remaining - 1);
						self.cache.insert(key, unset);
						unset
					};
					if unset.is_some() {
						return unset;
					}
				} else if name == "binary" {
					return Some(true);
				}
			}
			(name == "text").then_some(attr.state == State::Unset)
		})
	}
}

/// The known attribute closest to `name`, at most two edits away.
fn closest(name: &str) -> Option<&'static str> {
	KNOWN
		.iter()
		.map(|k| (distance(name, k), *k))
		.filter(|&(d, _)| d <= 2)
		.min_by_key(|&(d, _)| d)
		.map(|(_, k)| k)
}

/// Levenshtein distance.
fn distance(a: &str, b: &str) -> usize {
	let b: Vec<char> = b.chars().collect();
	let mut row: Vec<usize> = (0..=b.len()).collect();
	for (i, ca) in a.chars().enumerate() {
		let mut diag = row[0];
		row[0] = i + 1;
		for (j, &cb) in b.iter().enumerate() {
			let next = (diag + usize::from(ca != cb))
				.min(row[j] + 1)
				.min(row[j + 1] + 1);
			diag = row[j + 1];
			row[j + 1] = next;
		}
	}
	row[b.len()]
}
