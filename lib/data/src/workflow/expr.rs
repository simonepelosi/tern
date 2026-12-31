//! `${{ }}` expressions: finding them in text, parsing them, and common
//! `if` conditions in words.

use std::ops::Range;

/// A binary operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Bin {
	Or,
	And,
	Eq,
	Ne,
	Lt,
	Le,
	Gt,
	Ge,
}

/// A parsed expression; spans are byte offsets into the parsed text.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Expr {
	Null,
	Bool(bool),
	Num(f64),
	Str(String),
	/// A context name (`github`, `matrix`).
	Ident {
		name: String,
		span: Range<usize>,
	},
	/// A function call; `name` as written.
	Call {
		name: String,
		span: Range<usize>,
		args: Vec<Self>,
	},
	/// `base.name` (`*` for an object filter).
	Prop {
		base: Box<Self>,
		name: String,
		span: Range<usize>,
	},
	/// `base[index]`.
	Index {
		base:  Box<Self>,
		index: Box<Self>,
	},
	Not(Box<Self>),
	Bin(Bin, Box<Self>, Box<Self>),
	Logic(Bin, Vec<Self>),
}

impl Expr {
	/// Visits this expression and every expression in it.
	pub(super) fn walk(&self, f: &mut impl FnMut(&Self)) {
		f(self);
		match self {
			Self::Call { args, .. } | Self::Logic(_, args) => args.iter().for_each(|a| a.walk(f)),
			Self::Prop { base, .. } => base.walk(f),
			Self::Index { base, index } => {
				base.walk(f);
				index.walk(f);
			},
			Self::Not(e) => e.walk(f),
			Self::Bin(_, l, r) => {
				l.walk(f);
				r.walk(f);
			},
			_ => {},
		}
	}

	/// A context's first member: `matrix.os` or `secrets['X']` gives the
	/// context, the member and the member's span.
	pub(super) fn member(&self) -> Option<(&str, &str, Range<usize>)> {
		match self {
			Self::Prop { base, name, span } => match &**base {
				Self::Ident { name: root, .. } => Some((root, name, span.clone())),
				_ => None,
			},
			Self::Index { base, index } => match (&**base, &**index) {
				(Self::Ident { name: root, span }, Self::Str(name)) => Some((root, name, span.clone())),
				_ => None,
			},
			_ => None,
		}
	}

	/// A property path as dotted text (`github.event.pull_request.draft`).
	fn path(&self) -> Option<String> {
		match self {
			Self::Ident { name, .. } => Some(name.to_ascii_lowercase()),
			Self::Prop { base, name, .. } => {
				Some(format!("{}.{}", base.path()?, name.to_ascii_lowercase()))
			},
			_ => None,
		}
	}
}

/// The `${{ … }}` in `s`: each one's inner range, or the offset of one
/// that does not close.
pub(super) fn spans(s: &str) -> impl Iterator<Item = Result<Range<usize>, usize>> + '_ {
	let b = s.as_bytes();
	let mut at = 0;
	std::iter::from_fn(move || {
		let open = at + s.get(at..)?.find("${{")?;
		let mut i = open + 3;
		let mut quoted = false;
		while i < b.len() {
			match b[i] {
				b'\'' => quoted = !quoted,
				b'}' if !quoted && b.get(i + 1) == Some(&b'}') => {
					at = i + 2;
					return Some(Ok(open + 3..i));
				},
				_ => {},
			}
			i += 1;
		}
		at = b.len();
		Some(Err(open))
	})
}

/// A token.
#[derive(Clone, Debug, PartialEq)]
enum Tok {
	Ident(String),
	Num(f64),
	Str(String),
	Punct(&'static str),
}

/// A parse error: what and where.
pub(super) type Error = (String, Range<usize>);

fn lex(s: &str) -> Result<Vec<(Tok, Range<usize>)>, Error> {
	const PUNCT: [&str; 15] =
		["==", "!=", "<=", ">=", "&&", "||", "<", ">", "!", "(", ")", "[", "]", ".", ","];
	let b = s.as_bytes();
	let mut out = Vec::new();
	let mut i = 0;
	while i < b.len() {
		let c = b[i];
		let start = i;
		if c.is_ascii_whitespace() {
			i += 1;
			continue;
		}
		if c.is_ascii_alphabetic() || c == b'_' {
			while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'-') {
				i += 1;
			}
			out.push((Tok::Ident(s[start..i].to_owned()), start..i));
		} else if c.is_ascii_digit() || (c == b'-' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
			i += 1;
			while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'.' | b'+' | b'-')) {
				if matches!(b[i], b'+' | b'-') && !matches!(b[i - 1], b'e' | b'E') {
					break;
				}
				i += 1;
			}
			let lit = &s[start..i];
			let n = lit.strip_prefix("0x").map_or_else(
				|| lit.parse().ok(),
				|h| i64::from_str_radix(h, 16).ok().map(|n| n as f64),
			);
			let n = n.ok_or_else(|| (format!("`{lit}` isn't a number"), start..i))?;
			out.push((Tok::Num(n), start..i));
		} else if c == b'\'' {
			let mut v = String::new();
			i += 1;
			loop {
				let Some(rel) = s[i..].find('\'') else {
					return Err(("a string isn't closed".into(), start..b.len()));
				};
				v.push_str(&s[i..i + rel]);
				i += rel + 1;
				if b.get(i) == Some(&b'\'') {
					v.push('\'');
					i += 1;
				} else {
					break;
				}
			}
			out.push((Tok::Str(v), start..i));
		} else if c == b'"' {
			return Err(("strings take single quotes".into(), i..i + 1));
		} else if c == b'*' {
			i += 1;
			out.push((Tok::Punct("*"), start..i));
		} else if let Some(p) = PUNCT.iter().find(|p| s[i..].starts_with(**p)) {
			i += p.len();
			out.push((Tok::Punct(p), start..i));
		} else {
			let ch = s[i..].chars().next().unwrap_or_default();
			return Err((format!("unexpected `{ch}`"), i..i + ch.len_utf8()));
		}
	}
	Ok(out)
}

/// Parses expression `s` (without `${{ }}`); errors say what and where.
pub(super) fn parse(s: &str) -> Result<Expr, Error> {
	let toks = lex(s)?;
	let mut p = Parser { toks, at: 0, end: s.len(), depth: 0 };
	let e = p.or()?;
	match p.toks.get(p.at) {
		None => Ok(e),
		Some((_, span)) => Err(("unexpected text after the expression".into(), span.clone())),
	}
}

struct Parser {
	toks:  Vec<(Tok, Range<usize>)>,
	at:    usize,
	end:   usize,
	/// Nesting on entry, deepest branch on return. Count left-associated
	/// chains too: they parse in a loop but are walked and dropped recursively.
	depth: usize,
}

impl Parser {
	fn nest(&mut self) -> Result<(), Error> {
		const MAX_DEPTH: usize = 64;
		if self.depth >= MAX_DEPTH {
			return Err(("expression nested too deeply".into(), self.toks[self.at - 1].1.clone()));
		}
		self.depth += 1;
		Ok(())
	}

	/// Wrap the left operand and give its sibling the same nesting budget.
	fn rhs(
		&mut self,
		start: usize,
		parse: fn(&mut Self) -> Result<Expr, Error>,
	) -> Result<Expr, Error> {
		self.nest()?;
		let left = self.depth;
		self.depth = start + 1;
		let right = parse(self)?;
		self.depth = self.depth.max(left);
		Ok(right)
	}

	fn peek(&self) -> Option<&Tok> {
		self.toks.get(self.at).map(|(t, _)| t)
	}

	fn eat(&mut self, p: &str) -> bool {
		let hit = matches!(self.peek(), Some(Tok::Punct(q)) if *q == p);
		if hit {
			self.at += 1;
		}
		hit
	}

	fn here(&self) -> Range<usize> {
		self
			.toks
			.get(self.at)
			.map_or(self.end..self.end, |(_, s)| s.clone())
	}

	fn expect(&mut self, p: &str) -> Result<(), Error> {
		if self.eat(p) {
			Ok(())
		} else {
			Err((format!("expected `{p}`"), self.here()))
		}
	}

	fn or(&mut self) -> Result<Expr, Error> {
		self.logic("||", Bin::Or, Self::and)
	}

	fn and(&mut self) -> Result<Expr, Error> {
		self.logic("&&", Bin::And, Self::cmp)
	}

	// Adjacent && or || operands are siblings, not a left-deep binary tree.
	fn logic(
		&mut self,
		token: &'static str,
		op: Bin,
		parse: fn(&mut Self) -> Result<Expr, Error>,
	) -> Result<Expr, Error> {
		let start = self.depth;
		let first = parse(self)?;
		if !self.eat(token) {
			return Ok(first);
		}
		self.nest()?;
		let mut deepest = self.depth;
		let mut terms = vec![first];
		loop {
			self.depth = start + 1;
			terms.push(parse(self)?);
			deepest = deepest.max(self.depth);
			if !self.eat(token) {
				self.depth = deepest;
				return Ok(Expr::Logic(op, terms));
			}
		}
	}

	fn cmp(&mut self) -> Result<Expr, Error> {
		let start = self.depth;
		let mut l = self.unary()?;
		loop {
			let op = match self.peek() {
				Some(Tok::Punct("==")) => Bin::Eq,
				Some(Tok::Punct("!=")) => Bin::Ne,
				Some(Tok::Punct("<")) => Bin::Lt,
				Some(Tok::Punct("<=")) => Bin::Le,
				Some(Tok::Punct(">")) => Bin::Gt,
				Some(Tok::Punct(">=")) => Bin::Ge,
				_ => return Ok(l),
			};
			self.at += 1;
			l = Expr::Bin(op, Box::new(l), Box::new(self.rhs(start, Self::unary)?));
		}
	}

	fn unary(&mut self) -> Result<Expr, Error> {
		if self.eat("!") {
			self.nest()?;
			return Ok(Expr::Not(Box::new(self.unary()?)));
		}
		let start = self.depth;
		let mut e = self.primary()?;
		loop {
			if self.eat(".") {
				self.nest()?;
				let span = self.here();
				let name = match self.peek() {
					Some(Tok::Ident(n)) => n.clone(),
					Some(Tok::Punct("*")) => "*".into(),
					_ => return Err(("expected a property name after `.`".into(), span)),
				};
				self.at += 1;
				e = Expr::Prop { base: Box::new(e), name, span };
			} else if self.eat("[") {
				let index = if self.eat("*") {
					self.nest()?;
					Expr::Str("*".into())
				} else {
					self.rhs(start, Self::or)?
				};
				self.expect("]")?;
				e = Expr::Index { base: Box::new(e), index: Box::new(index) };
			} else {
				return Ok(e);
			}
		}
	}

	fn primary(&mut self) -> Result<Expr, Error> {
		let span = self.here();
		let Some(tok) = self.peek().cloned() else {
			return Err(("expected a value".into(), span));
		};
		self.at += 1;
		Ok(match tok {
			Tok::Num(n) => Expr::Num(n),
			Tok::Str(s) => Expr::Str(s),
			Tok::Punct("(") => {
				self.nest()?;
				let e = self.or()?;
				self.expect(")")?;
				e
			},
			Tok::Punct(p) => return Err((format!("unexpected `{p}`"), span)),
			Tok::Ident(name) => match name.as_str() {
				"null" => Expr::Null,
				"true" => Expr::Bool(true),
				"false" => Expr::Bool(false),
				_ if self.eat("(") => {
					self.nest()?;
					let start = self.depth;
					let mut deepest = start;
					let mut args = Vec::new();
					if !self.eat(")") {
						loop {
							self.depth = start;
							args.push(self.or()?);
							deepest = deepest.max(self.depth);
							if self.eat(")") {
								self.depth = deepest;
								break;
							}
							self.expect(",")?;
						}
					}
					Expr::Call { name, span, args }
				},
				_ => Expr::Ident { name, span },
			},
		})
	}
}

/// The functions expressions may call, lowercase.
pub(super) const FUNCTIONS: [&str; 13] = [
	"contains",
	"startswith",
	"endswith",
	"format",
	"join",
	"tojson",
	"fromjson",
	"hashfiles",
	"success",
	"always",
	"cancelled",
	"failure",
	"case",
];

/// The contexts expressions may name.
pub(super) const CONTEXTS: [&str; 12] = [
	"github", "env", "vars", "job", "jobs", "steps", "runner", "secrets", "strategy", "matrix",
	"needs", "inputs",
];

/// See [`super::if_words`].
pub(super) fn if_words(expr: &str) -> Option<String> {
	let s = expr.trim();
	let s = s
		.strip_prefix("${{")
		.and_then(|r| r.strip_suffix("}}"))
		.unwrap_or(s);
	words(&parse(s).ok()?)
}

fn call<'a>(e: &'a Expr, f: &str) -> Option<&'a [Expr]> {
	match e {
		Expr::Call { name, args, .. } if name.eq_ignore_ascii_case(f) => Some(args),
		_ => None,
	}
}

/// A property path compared with a string, either way round.
fn compare(e: &Expr) -> Option<(Bin, String, &str)> {
	let Expr::Bin(op @ (Bin::Eq | Bin::Ne), l, r) = e else {
		return None;
	};
	match (&**l, &**r) {
		(Expr::Str(s), p) | (p, Expr::Str(s)) => Some((*op, p.path()?, s.as_str())),
		_ => None,
	}
}

fn words(e: &Expr) -> Option<String> {
	match e {
		Expr::Logic(op, terms) => {
			let (first, rest) = terms.split_first()?;
			let mut text = words(first)?;
			let joint = if *op == Bin::And { " and " } else { " or " };
			for term in rest {
				let tail = words(term)?;
				text.push_str(joint);
				text.push_str(tail.strip_prefix("only ").unwrap_or(&tail));
			}
			return Some(text);
		},
		Expr::Bool(false) => return Some("never".into()),
		Expr::Bool(true) => return Some("always".into()),
		Expr::Not(inner) => {
			if call(inner, "cancelled").is_some_and(<[Expr]>::is_empty) {
				return Some("unless the run is cancelled".into());
			}
			if let Some(w) = contains_words(inner) {
				return Some(format!("unless {w}"));
			}
			if inner.path().as_deref() == Some("github.event.pull_request.draft") {
				return Some("unless the pull request is a draft".into());
			}
			return None;
		},
		_ => {},
	}
	for (f, w) in [
		("failure", "when a previous job failed"),
		("success", "when everything before succeeded"),
		("always", "always, even after a failure"),
		("cancelled", "when the run is cancelled"),
	] {
		if call(e, f).is_some_and(<[Expr]>::is_empty) {
			return Some(w.into());
		}
	}
	if let Some([target, Expr::Str(prefix)]) = call(e, "startsWith")
		&& target.path().as_deref() == Some("github.ref")
	{
		if prefix.starts_with("refs/tags/") {
			return Some("only on tags".into());
		}
		if let Some(branch) = prefix.strip_prefix("refs/heads/") {
			return Some(format!("only on {branch}* branches"));
		}
	}
	if let Some(w) = contains_words(e) {
		return Some(format!("when {w}"));
	}
	let (op, path, value) = compare(e)?;
	let eq = op == Bin::Eq;
	Some(match (path.as_str(), eq) {
		("github.event_name", true) => format!("only on {value}"),
		("github.event_name", false) => format!("except on {value}"),
		("github.ref", true) => match value.strip_prefix("refs/heads/") {
			Some(b) => format!("only on {b}"),
			None => format!("only on {}", value.strip_prefix("refs/tags/").map_or(value, |t| t)),
		},
		("github.ref", false) => {
			format!("except on {}", value.strip_prefix("refs/heads/").map_or(value, |b| b))
		},
		("github.ref_name" | "github.head_ref" | "github.base_ref", true) => {
			format!("only on {value}")
		},
		("github.ref_name", false) => format!("except on {value}"),
		("github.ref_type", true) if value == "tag" => "only on tags".into(),
		("github.ref_type", true) if value == "branch" => "only on branches".into(),
		("github.repository", true) => format!("only in {value}"),
		("github.repository_owner", true) => format!("only in {value}'s repositories"),
		("github.actor", true) => format!("only when {value} runs it"),
		("github.actor", false) => format!("unless {value} runs it"),
		_ => return None,
	})
}

fn contains_words(e: &Expr) -> Option<String> {
	let Some([hay, Expr::Str(needle)]) = call(e, "contains") else {
		return None;
	};
	Some(match hay.path()?.as_str() {
		"github.event.head_commit.message" => format!("the commit message has {needle}"),
		"github.event.pull_request.title" => format!("the pull request title has {needle}"),
		"github.event.pull_request.labels.*.name" => format!("the pull request is labelled {needle}"),
		_ => return None,
	})
}
