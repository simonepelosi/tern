//! Tokens into the syntax tree.

use std::rc::Rc;

use super::{
	ast::{
		Arg, Binary, ClassDef, Comp, Compare, Def, Do, Expr, Handler, Kind, Loop, Make, Params, Part,
		Stmt, Unary,
	},
	lex::{Piece, Syntax, Tok, Token, tokens},
	value::{Sym, Value},
};

type P<T> = Result<T, Syntax>;

/// How deep expressions and blocks may nest.
const MAX_DEPTH: usize = 90;

/// Reads statements out of tokens.
struct Parser<'a> {
	source: &'a str,
	tokens: Vec<Token>,
	at:     usize,
	depth:  usize,
	/// Names made up for patterns so far.
	hidden: usize,
}

/// The statements of `source`.
pub(super) fn parse(source: &str) -> P<Vec<Stmt>> {
	let mut parser = Parser { source, tokens: tokens(source, 1)?, at: 0, depth: 0, hidden: 0 };
	let mut out = Vec::new();
	while !matches!(parser.tok(), Tok::End) {
		parser.statement(&mut out)?;
	}
	Ok(out)
}

/// The names in `source` that start tokens after a dot or alone, for
/// completion: `None` when it does not lex.
pub(super) fn field(source: &str, line: u32) -> P<Expr> {
	let wrapped = format!("({source})");
	let mut parser =
		Parser { source: &wrapped, tokens: tokens(&wrapped, line)?, at: 1, depth: 0, hidden: 0 };
	let value = parser.star_exprs()?;
	parser.expect(")")?;
	Ok(value)
}

const fn expr(line: u32, kind: Kind) -> Expr {
	Expr { line, kind }
}

impl Parser<'_> {
	fn tok(&self) -> &Tok {
		self
			.tokens
			.get(self.at)
			.map_or(&Tok::End, |token| &token.tok)
	}

	fn line(&self) -> u32 {
		self
			.tokens
			.get(self.at)
			.or(self.tokens.last())
			.map_or(1, |token| token.line)
	}

	fn is(&self, op: &str) -> bool {
		matches!(self.tok(), Tok::Op(o) if *o == op)
	}

	fn is_word(&self, word: &str) -> bool {
		matches!(self.tok(), Tok::Keyword(w) if *w == word)
	}

	fn is_name(&self, name: &str) -> bool {
		matches!(self.tok(), Tok::Name(n) if &*n.text() == name)
	}

	fn take(&mut self, op: &str) -> bool {
		let is = self.is(op);
		self.at += usize::from(is);
		is
	}

	fn take_word(&mut self, word: &str) -> bool {
		let is = self.is_word(word);
		self.at += usize::from(is);
		is
	}

	fn error<T>(&self, message: impl Into<String>) -> P<T> {
		self.error_of("SyntaxError", message)
	}

	fn error_of<T>(&self, kind: &'static str, message: impl Into<String>) -> P<T> {
		let token = self.tokens.get(self.at).or(self.tokens.last());
		Err(Syntax {
			kind,
			message: message.into(),
			line: token.map_or(1, |t| t.line),
			col: token.map_or(0, |t| t.col),
			open: matches!(self.tok(), Tok::End),
		})
	}

	fn invalid<T>(&self) -> P<T> {
		if let (Some(Token { tok: Tok::Name(name), line, .. }), true) = (
			self.at.checked_sub(1).and_then(|at| self.tokens.get(at)),
			matches!(self.tok(), Tok::Str(_) | Tok::Format(_) | Tok::Number(_) | Tok::Name(_)),
		) && &*name.text() == "print"
			&& *line == self.line()
		{
			return self.error("Missing parentheses in call to 'print'. Did you mean print(...)?");
		}
		self.error("invalid syntax")
	}

	fn expect(&mut self, op: &str) -> P<()> {
		if self.take(op) {
			return Ok(());
		}
		match (op, self.tok()) {
			(":", Tok::Op("=")) => {
				self.error("invalid syntax. Maybe you meant '==' or ':=' instead of '='?")
			},
			(":", _) => self.error("expected ':'"),
			(")" | "]" | "}", Tok::Name(_) | Tok::Number(_) | Tok::Str(_) | Tok::Format(_)) => {
				self.error("invalid syntax. Perhaps you forgot a comma?")
			},
			_ => self.invalid(),
		}
	}

	fn expect_word(&mut self, word: &str) -> P<()> {
		if self.take_word(word) {
			Ok(())
		} else {
			self.error(format!("expected '{word}'"))
		}
	}

	fn name(&mut self) -> P<Sym> {
		if let Tok::Name(name) = self.tok() {
			let name = *name;
			self.at += 1;
			Ok(name)
		} else {
			self.invalid()
		}
	}

	fn deeper<T>(&mut self, f: impl FnOnce(&mut Self) -> P<T>) -> P<T> {
		if self.depth >= MAX_DEPTH {
			return self.error("too many nested parentheses");
		}
		self.depth += 1;
		let out = f(self);
		self.depth -= 1;
		out
	}

	// Statements.

	fn statement(&mut self, out: &mut Vec<Stmt>) -> P<()> {
		let line = self.line();
		if matches!(self.tok(), Tok::Indent) {
			return self.error_of("IndentationError", "unexpected indent");
		}
		if self.is("@") {
			return self.decorated(out);
		}
		let kind = match self.tok() {
			Tok::Keyword("if") => {
				self.at += 1;
				self.if_rest(line)?
			},
			Tok::Keyword("while") => {
				self.at += 1;
				let test = self.named()?;
				let body = self.block("'while' statement", line)?;
				Do::While(test, body, self.or_else()?)
			},
			Tok::Keyword("for") => {
				self.at += 1;
				let target = self.targets()?;
				self.expect_word("in")?;
				let items = self.star_exprs()?;
				let body = self.block("'for' statement", line)?;
				Do::For(target, items, body, self.or_else()?)
			},
			Tok::Keyword("def") => self.def(Vec::new())?,
			Tok::Keyword("class") => self.class(Vec::new())?,
			Tok::Keyword("try") => self.try_statement(line)?,
			Tok::Keyword("with") => {
				self.at += 1;
				let items = self.with_items()?;
				Do::With(items, self.block("'with' statement", line)?)
			},
			Tok::Keyword("async" | "await") => {
				return self.error("async code does not run on the demo computer");
			},
			Tok::Name(_) if self.is_name("match") => {
				let before = self.at;
				if let Some(kind) = self.match_statement(line, out)? {
					kind
				} else {
					self.at = before;
					return self.simple_line(out);
				}
			},
			_ => return self.simple_line(out),
		};
		out.push(Stmt { line, kind });
		Ok(())
	}

	fn decorated(&mut self, out: &mut Vec<Stmt>) -> P<()> {
		let mut decorators = Vec::new();
		while self.take("@") {
			decorators.push(self.named()?);
			if !matches!(self.tok(), Tok::Newline) {
				return self.invalid();
			}
			self.at += 1;
		}
		let line = self.line();
		let kind = match self.tok() {
			Tok::Keyword("def") => self.def(decorators)?,
			Tok::Keyword("class") => self.class(decorators)?,
			Tok::Keyword("async") => {
				return self.error("async code does not run on the demo computer");
			},
			_ => return self.invalid(),
		};
		out.push(Stmt { line, kind });
		Ok(())
	}

	/// A line of simple statements separated by `;`.
	fn simple_line(&mut self, out: &mut Vec<Stmt>) -> P<()> {
		loop {
			let line = self.line();
			let kind = self.simple()?;
			out.push(Stmt { line, kind });
			if self.take(";") {
				if matches!(self.tok(), Tok::Newline) {
					self.at += 1;
					return Ok(());
				}
				continue;
			}
			return match self.tok() {
				Tok::Newline => {
					self.at += 1;
					Ok(())
				},
				Tok::End => Ok(()),
				_ => self.invalid(),
			};
		}
	}

	/// The indented block, or the statements on the same line, after a `:`.
	fn block(&mut self, of: &str, line: u32) -> P<Vec<Stmt>> {
		self.expect(":")?;
		self.deeper(|p| {
			let mut out = Vec::new();
			if !matches!(p.tok(), Tok::Newline) {
				p.simple_line(&mut out)?;
				return Ok(out);
			}
			p.at += 1;
			if !matches!(p.tok(), Tok::Indent) {
				return p.error_of(
					"IndentationError",
					format!("expected an indented block after {of} on line {line}"),
				);
			}
			p.at += 1;
			while !matches!(p.tok(), Tok::Dedent | Tok::End) {
				p.statement(&mut out)?;
			}
			p.at += 1;
			Ok(out)
		})
	}

	fn or_else(&mut self) -> P<Vec<Stmt>> {
		let line = self.line();
		if self.take_word("else") {
			self.block("'else' statement", line)
		} else {
			Ok(Vec::new())
		}
	}

	fn if_rest(&mut self, line: u32) -> P<Do> {
		let test = self.named()?;
		let body = self.block("'if' statement", line)?;
		let line = self.line();
		if self.take_word("elif") {
			let kind = self.deeper(|p| p.if_rest(line))?;
			return Ok(Do::If(test, body, vec![Stmt { line, kind }]));
		}
		Ok(Do::If(test, body, self.or_else()?))
	}

	fn try_statement(&mut self, line: u32) -> P<Do> {
		self.at += 1;
		let body = self.block("'try' statement", line)?;
		let mut handlers = Vec::new();
		while self.is_word("except") {
			let line = self.line();
			self.at += 1;
			if self.is("*") {
				return self.error("except* does not run on the demo computer");
			}
			let mut of = None;
			let mut name = None;
			if !self.is(":") {
				let first = self.expr()?;
				of = Some(if self.is(",") {
					let mut all = vec![first];
					while self.take(",") {
						all.push(self.expr()?);
					}
					expr(line, Kind::Tuple(all))
				} else {
					first
				});
				if self.take_word("as") {
					name = Some(self.name()?);
				}
			}
			let body = self.block("'except' statement", line)?;
			handlers.push(Handler { line, of, name, body });
		}
		let or_else = if handlers.is_empty() {
			Vec::new()
		} else {
			self.or_else()?
		};
		let line = self.line();
		let finally = if self.take_word("finally") {
			self.block("'finally' statement", line)?
		} else {
			Vec::new()
		};
		if handlers.is_empty() && finally.is_empty() {
			return self.error("expected 'except' or 'finally' block");
		}
		Ok(Do::Try { body, handlers, or_else, finally })
	}

	fn with_items(&mut self) -> P<Vec<(Expr, Option<Expr>)>> {
		let before = self.at;
		if self.take("(")
			&& let Ok(items) = self.with_list(true)
			&& self.take(")")
			&& self.is(":")
		{
			return Ok(items);
		}
		self.at = before;
		self.with_list(false)
	}

	fn with_list(&mut self, closed: bool) -> P<Vec<(Expr, Option<Expr>)>> {
		let mut items = Vec::new();
		loop {
			let value = self.expr()?;
			let target = if self.take_word("as") {
				let target = self.star_target()?;
				self.check_target(&target)?;
				Some(target)
			} else {
				None
			};
			items.push((value, target));
			if !self.take(",") || (closed && self.is(")")) {
				return Ok(items);
			}
		}
	}

	fn def(&mut self, decorators: Vec<Expr>) -> P<Do> {
		let line = self.line();
		self.at += 1;
		let name = self.name()?;
		if !self.take("(") {
			return self.error("expected '('");
		}
		let params = self.params(")", true)?;
		self.expect(")")?;
		if self.take("->") {
			self.star_exprs()?;
		}
		let body = self.block("function definition", line)?;
		Ok(Do::Def(decorators, Rc::new(Def { name, params, body, line })))
	}

	fn params(&mut self, end: &str, typed: bool) -> P<Params> {
		let mut params = Params::default();
		let mut starred = false;
		while !self.is(end) {
			if self.take("/") {
				params.only_pos = params.plain.len();
			} else if self.take("**") {
				params.stars = Some(self.param(typed)?);
			} else if self.take("*") {
				starred = true;
				if !self.is(",") {
					params.star = Some(self.param(typed)?);
				}
			} else {
				let name = self.param(typed)?;
				let default = if self.take("=") {
					Some(self.expr()?)
				} else {
					None
				};
				let mut all = params.plain.iter().chain(&params.named);
				if all.any(|(other, _)| *other == name) {
					return self.error(format!("duplicate parameter '{name}' in function definition"));
				}
				if starred {
					params.named.push((name, default));
				} else {
					if default.is_none() && params.plain.last().is_some_and(|(_, d)| d.is_some()) {
						return self
							.error("parameter without a default follows parameter with a default");
					}
					params.plain.push((name, default));
				}
			}
			if !self.take(",") {
				break;
			}
		}
		Ok(params)
	}

	fn param(&mut self, typed: bool) -> P<Sym> {
		let name = self.name()?;
		if typed && self.take(":") {
			self.expr()?;
		}
		Ok(name)
	}

	fn class(&mut self, decorators: Vec<Expr>) -> P<Do> {
		let line = self.line();
		self.at += 1;
		let name = self.name()?;
		let args = if self.take("(") {
			self.args()?
		} else {
			Vec::new()
		};
		let body = self.block("class definition", line)?;
		Ok(Do::Class(Rc::new(ClassDef { name, decorators, args, body, line })))
	}

	fn dotted(&mut self) -> P<String> {
		let mut name = self.name()?.to_string();
		while self.take(".") {
			name.push('.');
			name.push_str(&self.name()?.text());
		}
		Ok(name)
	}

	fn simple(&mut self) -> P<Do> {
		let word = match self.tok() {
			Tok::Keyword(word) => *word,
			_ => "",
		};
		let ends = |p: &Self| matches!(p.tok(), Tok::Newline | Tok::End) || p.is(";");
		match word {
			"pass" | "break" | "continue" => {
				self.at += 1;
				Ok(match word {
					"pass" => Do::Pass,
					"break" => Do::Break,
					_ => Do::Continue,
				})
			},
			"return" => {
				self.at += 1;
				Ok(Do::Return(if ends(self) {
					None
				} else {
					Some(self.star_exprs()?)
				}))
			},
			"raise" => {
				self.at += 1;
				if ends(self) {
					return Ok(Do::Raise(None, None));
				}
				let what = self.expr()?;
				let from = if self.take_word("from") {
					Some(self.expr()?)
				} else {
					None
				};
				Ok(Do::Raise(Some(what), from))
			},
			"global" | "nonlocal" => {
				self.at += 1;
				let mut names = vec![self.name()?];
				while self.take(",") {
					names.push(self.name()?);
				}
				Ok(if word == "global" {
					Do::Global(names)
				} else {
					Do::Nonlocal(names)
				})
			},
			"assert" => {
				self.at += 1;
				let test = self.expr()?;
				let message = if self.take(",") {
					Some(self.expr()?)
				} else {
					None
				};
				Ok(Do::Assert(test, message))
			},
			"del" => {
				self.at += 1;
				let mut targets = Vec::new();
				loop {
					let target = self.primary()?;
					match target.kind {
						Kind::Tuple(all) | Kind::List(all) => targets.extend(all),
						_ => targets.push(target),
					}
					if !self.take(",") || ends(self) {
						return Ok(Do::Del(targets));
					}
				}
			},
			"import" => {
				self.at += 1;
				let mut names = Vec::new();
				loop {
					let module = self.dotted()?;
					let name = if self.take_word("as") {
						Some(self.name()?)
					} else {
						None
					};
					names.push((module, name));
					if !self.take(",") {
						return Ok(Do::Import(names));
					}
				}
			},
			"from" => self.from_import(),
			_ => self.expression_statement(),
		}
	}

	fn from_import(&mut self) -> P<Do> {
		self.at += 1;
		let mut level = 0;
		loop {
			if self.take("...") {
				level += 3;
			} else if self.take(".") {
				level += 1;
			} else {
				break;
			}
		}
		let module = if self.is_word("import") {
			String::new()
		} else {
			self.dotted()?
		};
		self.expect_word("import")?;
		if self.take("*") {
			return Ok(Do::From { module, level, names: Vec::new() });
		}
		let closed = self.take("(");
		let mut names = Vec::new();
		loop {
			let name = self.name()?;
			let here = if self.take_word("as") {
				self.name()?
			} else {
				name
			};
			names.push((name, here));
			if !self.take(",") || (closed && self.is(")")) {
				break;
			}
		}
		if closed {
			self.expect(")")?;
		}
		Ok(Do::From { module, level, names })
	}

	fn expression_statement(&mut self) -> P<Do> {
		let first = self.star_exprs()?;
		if self.is(":") && matches!(first.kind, Kind::Name(_) | Kind::Attr(..) | Kind::Index(..)) {
			self.at += 1;
			let from = self.tokens[self.at].at.0;
			self.expr()?;
			let to = self.tokens[self.at - 1].at.1;
			let annotation = self.source[from..to].to_owned();
			let value = if self.take("=") {
				Some(self.star_exprs()?)
			} else {
				None
			};
			return Ok(Do::Annotate(first, annotation, value));
		}
		if let Tok::Op(op) = self.tok()
			&& op.len() > 1
			&& op.ends_with('=')
			&& let Some(binary) = binary(&op[..op.len() - 1])
		{
			if !matches!(first.kind, Kind::Name(_) | Kind::Attr(..) | Kind::Index(..)) {
				return self.error(format!(
					"'{}' is an illegal expression for augmented assignment",
					described(&first)
				));
			}
			self.at += 1;
			let value = self.star_exprs()?;
			return Ok(Do::Augment(first, binary, value));
		}
		if !self.is("=") {
			return Ok(Do::Expr(first));
		}
		let mut all = vec![first];
		while self.take("=") {
			all.push(self.star_exprs()?);
		}
		let value = all.pop().unwrap_or(expr(0, Kind::Const(Value::None)));
		for target in &all {
			self.check_target(target)?;
		}
		Ok(Do::Assign(all, value))
	}

	fn check_target(&self, target: &Expr) -> P<()> {
		match &target.kind {
			Kind::Name(_) | Kind::Attr(..) | Kind::Index(..) => Ok(()),
			Kind::Star(inner) => self.check_target(inner),
			Kind::Tuple(all) | Kind::List(all) => {
				if all
					.iter()
					.filter(|item| matches!(item.kind, Kind::Star(_)))
					.count()
					> 1
				{
					return self.error("multiple starred expressions in assignment");
				}
				all.iter().try_for_each(|item| self.check_target(item))
			},
			_ => {
				let what = described(target);
				let hint = if matches!(
					target.kind,
					Kind::Const(_)
						| Kind::Compare(..)
						| Kind::Binary(..)
						| Kind::Call(..)
						| Kind::Logic { .. }
				) {
					" here. Maybe you meant '==' instead of '='?"
				} else {
					""
				};
				self.error(format!("cannot assign to {what}{hint}"))
			},
		}
	}

	// Pattern matching, turned into tests and assignments.

	fn match_statement(&mut self, line: u32, out: &mut Vec<Stmt>) -> P<Option<Do>> {
		self.at += 1;
		let Ok(subject) = self.star_exprs() else {
			return Ok(None);
		};
		if !(self.take(":") && matches!(self.tok(), Tok::Newline)) {
			return Ok(None);
		}
		self.at += 1;
		if !matches!(self.tok(), Tok::Indent) {
			return self.error_of(
				"IndentationError",
				format!("expected an indented block after 'match' statement on line {line}"),
			);
		}
		self.at += 1;
		let name = self.hide();
		out.push(Stmt { line, kind: Do::Assign(vec![expr(line, Kind::Name(name))], subject) });
		let mut cases = Vec::new();
		while !matches!(self.tok(), Tok::Dedent | Tok::End) {
			let line = self.line();
			if !self.is_name("case") {
				return self.error("expected 'case'");
			}
			self.at += 1;
			let mut tests = vec![self.patterns(name)?];
			if self.take_word("if") {
				tests.push(self.named()?);
			}
			let body = self.block("'case' statement", line)?;
			cases.push((line, expr(line, Kind::Logic { and: true, of: tests }), body));
		}
		self.at += 1;
		let mut rest = Vec::new();
		for (line, test, body) in cases.into_iter().rev() {
			rest = vec![Stmt { line, kind: Do::If(test, body, rest) }];
		}
		Ok(Some(rest.pop().map_or(Do::Pass, |stmt| stmt.kind)))
	}

	/// A name no source can spell.
	fn hide(&mut self) -> Sym {
		self.hidden += 1;
		Sym::new(&format!("#{}", self.hidden))
	}

	/// The test that `subject` matches the pattern here, open sequences
	/// allowed.
	fn patterns(&mut self, subject: Sym) -> P<Expr> {
		let before = self.at;
		let first = self.pattern(subject)?;
		if !self.is(",") {
			return Ok(first);
		}
		self.at = before;
		self.sequence(subject, "")
	}

	/// The test for the sequence pattern up to `end` (a case's `:` or `if`
	/// when empty).
	fn sequence(&mut self, subject: Sym, end: &str) -> P<Expr> {
		let line = self.line();
		let items = self.hide();
		let mut tests = Vec::new();
		let (mut before, mut after, mut star) = (0i64, 0i64, false);
		let mut at = 0;
		loop {
			if (!end.is_empty() && self.is(end))
				|| (end.is_empty() && (self.is(":") || self.is_word("if")))
			{
				break;
			}
			let item = self.hide();
			let value = expr(
				line,
				Kind::Index(
					Box::new(expr(line, Kind::Name(items))),
					Box::new(expr(line, Kind::Const(Value::Int(at)))),
				),
			);
			at += 1;
			if self.take("*") {
				star = true;
				let name = self.name()?;
				if &*name.text() != "_" {
					tests.push(expr(line, Kind::Capture(name, Box::new(value))));
				}
			} else {
				*(if star { &mut after } else { &mut before }) += 1;
				tests.push(expr(line, Kind::Capture(item, Box::new(value))));
				tests.push(self.pattern(item)?);
			}
			if !self.take(",") {
				break;
			}
		}
		let call = helper(line, "#sequence", vec![
			expr(line, Kind::Name(subject)),
			expr(line, Kind::Const(Value::Int(before))),
			expr(line, Kind::Const(Value::Int(after))),
			expr(line, Kind::Const(Value::Bool(star))),
		]);
		tests.insert(0, found(line, items, call));
		Ok(expr(line, Kind::Logic { and: true, of: tests }))
	}

	/// The test that `subject` matches the one pattern here.
	fn pattern(&mut self, subject: Sym) -> P<Expr> {
		let line = self.line();
		let mut any = vec![self.deeper(|p| p.closed_pattern(subject))?];
		while self.take("|") {
			any.push(self.closed_pattern(subject)?);
		}
		let test = if any.len() == 1 {
			any.remove(0)
		} else {
			expr(line, Kind::Logic { and: false, of: any })
		};
		if self.take_word("as") {
			let name = self.name()?;
			let set = Kind::Capture(name, Box::new(expr(line, Kind::Name(subject))));
			return Ok(expr(line, Kind::Logic { and: true, of: vec![test, expr(line, set)] }));
		}
		Ok(test)
	}

	fn closed_pattern(&mut self, subject: Sym) -> P<Expr> {
		let line = self.line();
		let this = expr(line, Kind::Name(subject));
		let equal = |compare, value| {
			Ok(expr(line, Kind::Compare(Box::new(this.clone()), vec![(compare, value)])))
		};
		match self.tok().clone() {
			Tok::Keyword("None" | "True" | "False") => equal(Compare::Is, self.atom()?),
			Tok::Number(_) | Tok::Str(_) | Tok::Bytes(_) | Tok::Op("-") => {
				equal(Compare::Eq, self.arithmetic()?)
			},
			Tok::Op("(") => {
				self.at += 1;
				let before = self.at;
				let test = if self.is(")") {
					None
				} else {
					Some(self.pattern(subject)?)
				};
				if let Some(test) = test
					&& self.take(")")
				{
					return Ok(test);
				}
				self.at = before;
				let test = self.sequence(subject, ")")?;
				self.expect(")")?;
				Ok(test)
			},
			Tok::Op("[") => {
				self.at += 1;
				let test = self.sequence(subject, "]")?;
				self.expect("]")?;
				Ok(test)
			},
			Tok::Op("{") => {
				self.at += 1;
				self.mapping_pattern(subject, line)
			},
			Tok::Name(name) => {
				self.at += 1;
				let mut value = expr(line, Kind::Name(name));
				let mut dotted = false;
				while self.take(".") {
					dotted = true;
					value = expr(line, Kind::Attr(Box::new(value), self.name()?));
				}
				if self.take("(") {
					return self.class_pattern(subject, value, line);
				}
				if dotted {
					return equal(Compare::Eq, value);
				}
				if &*name.text() == "_" {
					return Ok(expr(line, Kind::Const(Value::Bool(true))));
				}
				Ok(expr(line, Kind::Capture(name, Box::new(this))))
			},
			_ => self.invalid(),
		}
	}

	fn mapping_pattern(&mut self, subject: Sym, line: u32) -> P<Expr> {
		let values = self.hide();
		let mut keys = Vec::new();
		let mut tests = Vec::new();
		let mut rest = false;
		while !self.is("}") {
			let item = |at: usize| {
				expr(
					line,
					Kind::Index(
						Box::new(expr(line, Kind::Name(values))),
						Box::new(expr(line, Kind::Const(Value::from(at)))),
					),
				)
			};
			if self.take("**") {
				rest = true;
				let name = self.name()?;
				tests.push(expr(line, Kind::Capture(name, Box::new(item(keys.len())))));
			} else {
				let value = item(keys.len());
				keys.push(self.arithmetic()?);
				self.expect(":")?;
				let name = self.hide();
				tests.push(expr(line, Kind::Capture(name, Box::new(value))));
				tests.push(self.pattern(name)?);
			}
			if !self.take(",") {
				break;
			}
		}
		self.expect("}")?;
		let call = helper(line, "#mapping", vec![
			expr(line, Kind::Name(subject)),
			expr(line, Kind::Tuple(keys)),
			expr(line, Kind::Const(Value::Bool(rest))),
		]);
		tests.insert(0, found(line, values, call));
		Ok(expr(line, Kind::Logic { and: true, of: tests }))
	}

	fn class_pattern(&mut self, subject: Sym, class: Expr, line: u32) -> P<Expr> {
		let values = self.hide();
		let mut names = Vec::new();
		let mut tests = Vec::new();
		let mut plain = 0;
		while !self.is(")") {
			if let (Tok::Name(name), Some(Token { tok: Tok::Op("="), .. })) =
				(self.tok().clone(), self.tokens.get(self.at + 1))
			{
				self.at += 2;
				names.push(expr(line, Kind::Const(Value::from(&*name.text()))));
			} else {
				plain += 1;
			}
			let at = names.len() + plain - 1;
			let item = self.hide();
			let value = Kind::Index(
				Box::new(expr(line, Kind::Name(values))),
				Box::new(expr(line, Kind::Const(Value::from(at)))),
			);
			tests.push(expr(line, Kind::Capture(item, Box::new(expr(line, value)))));
			tests.push(self.pattern(item)?);
			if !self.take(",") {
				break;
			}
		}
		self.expect(")")?;
		let call = helper(line, "#class", vec![
			expr(line, Kind::Name(subject)),
			class,
			expr(line, Kind::Const(Value::from(plain))),
			expr(line, Kind::Tuple(names)),
		]);
		tests.insert(0, found(line, values, call));
		Ok(expr(line, Kind::Logic { and: true, of: tests }))
	}

	// Expressions.

	/// Expressions separated by commas: a tuple when there is a comma.
	fn star_exprs(&mut self) -> P<Expr> {
		let line = self.line();
		if self.is_word("yield") {
			return self.yield_expr();
		}
		let first = self.star_expr()?;
		if !self.is(",") {
			return Ok(first);
		}
		let mut all = vec![first];
		while self.take(",") {
			if matches!(self.tok(), Tok::Newline | Tok::End)
				|| ["=", ")", ":", ";", "]", "}"].iter().any(|op| self.is(op))
				|| matches!(self.tok(), Tok::Op(op) if op.ends_with('=') && !matches!(*op, "==" | "<=" | ">=" | "!="))
			{
				break;
			}
			all.push(self.star_expr()?);
		}
		Ok(expr(line, Kind::Tuple(all)))
	}

	fn yield_expr(&mut self) -> P<Expr> {
		let line = self.line();
		self.at += 1;
		if self.take_word("from") {
			let of = self.expr()?;
			return Ok(expr(line, Kind::YieldFrom(Box::new(of))));
		}
		let ends = matches!(self.tok(), Tok::Newline | Tok::End)
			|| [")", "]", "}", ";", "="].iter().any(|op| self.is(op));
		let value = if ends {
			None
		} else {
			Some(Box::new(self.star_exprs()?))
		};
		Ok(expr(line, Kind::Yield(value)))
	}

	fn star_expr(&mut self) -> P<Expr> {
		let line = self.line();
		if self.take("*") {
			let inner = self.bit_or()?;
			return Ok(expr(line, Kind::Star(Box::new(inner))));
		}
		self.named()
	}

	/// The target of a `for` or a comprehension: no comparison, so `in` ends
	/// it.
	fn targets(&mut self) -> P<Expr> {
		let line = self.line();
		let first = self.star_target()?;
		let target = if self.is(",") {
			let mut all = vec![first];
			while self.take(",") {
				if self.is_word("in") {
					break;
				}
				all.push(self.star_target()?);
			}
			expr(line, Kind::Tuple(all))
		} else {
			first
		};
		self.check_target(&target)?;
		Ok(target)
	}

	fn star_target(&mut self) -> P<Expr> {
		let line = self.line();
		if self.take("*") {
			let inner = self.primary()?;
			return Ok(expr(line, Kind::Star(Box::new(inner))));
		}
		self.primary()
	}

	/// An expression that may be `name := value`.
	fn named(&mut self) -> P<Expr> {
		let line = self.line();
		if let (Tok::Name(name), Some(Token { tok: Tok::Op(":="), .. })) =
			(self.tok().clone(), self.tokens.get(self.at + 1))
		{
			self.at += 2;
			let value = self.expr()?;
			return Ok(expr(line, Kind::Walrus(name, Box::new(value))));
		}
		self.expr()
	}

	fn expr(&mut self) -> P<Expr> {
		self.deeper(Self::ternary)
	}

	fn ternary(&mut self) -> P<Expr> {
		let line = self.line();
		if self.take_word("lambda") {
			let params = self.params(":", false)?;
			self.expect(":")?;
			let value = self.expr()?;
			let body = vec![Stmt { line, kind: Do::Return(Some(value)) }];
			let def = Def { name: Sym::new("<lambda>"), params, body, line };
			return Ok(expr(line, Kind::Lambda(Rc::new(def))));
		}
		let value = self.or()?;
		if self.take_word("if") {
			let test = self.or()?;
			if !self.take_word("else") {
				return self.error("expected 'else' after 'if' expression");
			}
			let other = self.expr()?;
			return Ok(expr(line, Kind::If(Box::new([test, value, other]))));
		}
		Ok(value)
	}

	fn or(&mut self) -> P<Expr> {
		let line = self.line();
		let first = self.and()?;
		if !self.is_word("or") {
			return Ok(first);
		}
		let mut of = vec![first];
		while self.take_word("or") {
			of.push(self.and()?);
		}
		Ok(expr(line, Kind::Logic { and: false, of }))
	}

	fn and(&mut self) -> P<Expr> {
		let line = self.line();
		let first = self.not()?;
		if !self.is_word("and") {
			return Ok(first);
		}
		let mut of = vec![first];
		while self.take_word("and") {
			of.push(self.not()?);
		}
		Ok(expr(line, Kind::Logic { and: true, of }))
	}

	fn not(&mut self) -> P<Expr> {
		let line = self.line();
		if self.take_word("not") {
			let inner = self.deeper(Self::not)?;
			return Ok(expr(line, Kind::Unary(Unary::Not, Box::new(inner))));
		}
		self.comparison()
	}

	fn comparison(&mut self) -> P<Expr> {
		let line = self.line();
		let first = self.bit_or()?;
		let mut rest = Vec::new();
		loop {
			let compare = match self.tok() {
				Tok::Op("==") => Compare::Eq,
				Tok::Op("!=") => Compare::Ne,
				Tok::Op("<") => Compare::Lt,
				Tok::Op("<=") => Compare::Le,
				Tok::Op(">") => Compare::Gt,
				Tok::Op(">=") => Compare::Ge,
				Tok::Keyword("in") => Compare::In,
				Tok::Keyword("is") => {
					if matches!(
						self.tokens.get(self.at + 1),
						Some(Token { tok: Tok::Keyword("not"), .. })
					) {
						self.at += 1;
						Compare::IsNot
					} else {
						Compare::Is
					}
				},
				Tok::Keyword("not")
					if matches!(
						self.tokens.get(self.at + 1),
						Some(Token { tok: Tok::Keyword("in"), .. })
					) =>
				{
					self.at += 1;
					Compare::NotIn
				},
				_ => break,
			};
			self.at += 1;
			rest.push((compare, self.bit_or()?));
		}
		Ok(if rest.is_empty() {
			first
		} else {
			expr(line, Kind::Compare(Box::new(first), rest))
		})
	}

	fn bit_or(&mut self) -> P<Expr> {
		self.binary(0)
	}

	fn arithmetic(&mut self) -> P<Expr> {
		self.binary(4)
	}

	/// Left-associative operators from precedence `level` up.
	fn binary(&mut self, level: usize) -> P<Expr> {
		const LEVELS: [&[&str]; 6] =
			[&["|"], &["^"], &["&"], &["<<", ">>"], &["+", "-"], &["*", "/", "//", "%", "@"]];
		let Some(ops) = LEVELS.get(level) else {
			return self.factor();
		};
		let line = self.line();
		let mut left = self.binary(level + 1)?;
		while let Tok::Op(op) = self.tok()
			&& ops.contains(op)
			&& let Some(op) = binary(op)
		{
			self.at += 1;
			let right = self.binary(level + 1)?;
			left = expr(line, Kind::Binary(op, Box::new(left), Box::new(right)));
		}
		Ok(left)
	}

	fn factor(&mut self) -> P<Expr> {
		let line = self.line();
		let unary = match self.tok() {
			Tok::Op("-") => Unary::Neg,
			Tok::Op("+") => Unary::Pos,
			Tok::Op("~") => Unary::Invert,
			_ => return self.power(),
		};
		self.at += 1;
		let inner = self.deeper(Self::factor)?;
		// `-1` is a constant, so a pattern or a default shows it whole.
		if unary == Unary::Neg {
			match inner.kind {
				Kind::Const(Value::Int(n)) if n != i64::MIN => {
					return Ok(expr(line, Kind::Const(Value::Int(-n))));
				},
				Kind::Const(Value::Float(n)) => return Ok(expr(line, Kind::Const(Value::Float(-n)))),
				_ => {},
			}
		}
		Ok(expr(line, Kind::Unary(unary, Box::new(inner))))
	}

	fn power(&mut self) -> P<Expr> {
		let line = self.line();
		let base = self.primary()?;
		if self.take("**") {
			let exponent = self.deeper(Self::factor)?;
			return Ok(expr(line, Kind::Binary(Binary::Pow, Box::new(base), Box::new(exponent))));
		}
		Ok(base)
	}

	fn primary(&mut self) -> P<Expr> {
		let mut value = self.atom()?;
		loop {
			let line = self.line();
			if self.take(".") {
				value = expr(line, Kind::Attr(Box::new(value), self.name()?));
			} else if self.take("(") {
				let args = self.deeper(Self::args)?;
				value = expr(line, Kind::Call(Box::new(value), args));
			} else if self.take("[") {
				let index = self.deeper(Self::subscript)?;
				self.expect("]")?;
				value = expr(line, Kind::Index(Box::new(value), Box::new(index)));
			} else {
				return Ok(value);
			}
		}
	}

	fn subscript(&mut self) -> P<Expr> {
		let line = self.line();
		let first = self.slice()?;
		if !self.is(",") {
			return Ok(first);
		}
		let mut all = vec![first];
		while self.take(",") {
			if self.is("]") {
				break;
			}
			all.push(self.slice()?);
		}
		Ok(expr(line, Kind::Tuple(all)))
	}

	fn slice(&mut self) -> P<Expr> {
		let line = self.line();
		let mut parts = [None, None, None];
		let mut at = 0;
		loop {
			if self.is(":") {
				self.at += 1;
				at += 1;
				if at > 2 {
					return self.invalid();
				}
			} else if self.is("]") || self.is(",") {
				if at == 0 {
					return self.invalid();
				}
				return Ok(expr(line, Kind::Slice(Box::new(parts))));
			} else {
				let value = self.star_expr()?;
				if at == 0 && !self.is(":") {
					return Ok(value);
				}
				parts[at] = Some(value);
				if !self.is(":") {
					return Ok(expr(line, Kind::Slice(Box::new(parts))));
				}
			}
		}
	}

	/// A call's arguments, its `(` behind; takes the `)`.
	fn args(&mut self) -> P<Vec<Arg>> {
		let mut args = Vec::new();
		let mut named = false;
		while !self.is(")") {
			if self.take("**") {
				args.push(Arg::Names(self.expr()?));
				named = true;
			} else if self.take("*") {
				args.push(Arg::Star(self.expr()?));
			} else if let (Tok::Name(name), Some(Token { tok: Tok::Op("="), .. })) =
				(self.tok().clone(), self.tokens.get(self.at + 1))
			{
				self.at += 2;
				args.push(Arg::Named(name, self.expr()?));
				named = true;
			} else {
				let line = self.line();
				let value = self.named()?;
				if self.is_word("for") {
					let loops = self.loops()?;
					let comp = Comp { make: Make::Generator, item: value, value: None, loops };
					args.push(Arg::One(expr(line, Kind::Comp(Box::new(comp)))));
				} else {
					if named {
						return self.error("positional argument follows keyword argument");
					}
					if self.is("=") {
						return self
							.error("expression cannot contain assignment, perhaps you meant \"==\"?");
					}
					args.push(Arg::One(value));
				}
			}
			if !self.take(",") {
				break;
			}
		}
		self.expect(")")?;
		Ok(args)
	}

	fn loops(&mut self) -> P<Vec<Loop>> {
		let mut loops = Vec::new();
		while self.take_word("for") {
			let target = self.targets()?;
			self.expect_word("in")?;
			let items = self.or()?;
			let mut tests = Vec::new();
			while self.take_word("if") {
				let line = self.line();
				let test = if let (Tok::Name(name), Some(Token { tok: Tok::Op(":="), .. })) =
					(self.tok().clone(), self.tokens.get(self.at + 1))
				{
					self.at += 2;
					expr(line, Kind::Walrus(name, Box::new(self.or()?)))
				} else {
					self.or()?
				};
				tests.push(test);
			}
			loops.push(Loop { target, items, tests });
		}
		if self.is_word("async") {
			return self.error("async code does not run on the demo computer");
		}
		Ok(loops)
	}

	fn atom(&mut self) -> P<Expr> {
		let line = self.line();
		let tok = self.tok().clone();
		self.at += 1;
		let kind = match tok {
			Tok::Name(name) => Kind::Name(name),
			Tok::Number(value) => Kind::Const(value),
			Tok::Keyword("None") => Kind::Const(Value::None),
			Tok::Keyword("True") => Kind::Const(Value::Bool(true)),
			Tok::Keyword("False") => Kind::Const(Value::Bool(false)),
			Tok::Op("...") => Kind::Const(Value::Ellipsis),
			Tok::Bytes(mut bytes) => {
				while let Tok::Bytes(more) = self.tok() {
					bytes.extend(more);
					self.at += 1;
				}
				Kind::Const(Value::Bytes(Rc::new(bytes)))
			},
			Tok::Str(_) | Tok::Format(_) => {
				self.at -= 1;
				self.strings()?
			},
			Tok::Op("(") => self.deeper(|p| p.parenthesized(line))?,
			Tok::Op("[") => self.deeper(|p| {
				if p.take("]") {
					return Ok(Kind::List(Vec::new()));
				}
				let first = p.star_expr()?;
				let kind = if p.is_word("for") {
					let loops = p.loops()?;
					let comp = Comp { make: Make::List, item: first, value: None, loops };
					Kind::Comp(Box::new(comp))
				} else {
					Kind::List(p.items(first, "]")?)
				};
				p.expect("]")?;
				Ok(kind)
			})?,
			Tok::Op("{") => self.deeper(Self::braces)?,
			_ => {
				self.at -= 1;
				return self.invalid();
			},
		};
		Ok(expr(line, kind))
	}

	/// The rest of a bracket's items after `first`.
	fn items(&mut self, first: Expr, end: &str) -> P<Vec<Expr>> {
		let mut all = vec![first];
		while self.take(",") {
			if self.is(end) {
				break;
			}
			all.push(self.star_expr()?);
		}
		Ok(all)
	}

	fn parenthesized(&mut self, line: u32) -> P<Kind> {
		if self.take(")") {
			return Ok(Kind::Tuple(Vec::new()));
		}
		if self.is_word("yield") {
			let value = self.yield_expr()?;
			self.expect(")")?;
			return Ok(value.kind);
		}
		let first = self.star_expr()?;
		let kind = if self.is_word("for") {
			let loops = self.loops()?;
			Kind::Comp(Box::new(Comp { make: Make::Generator, item: first, value: None, loops }))
		} else if self.is(",") {
			Kind::Tuple(self.items(first, ")")?)
		} else {
			if matches!(first.kind, Kind::Star(_)) {
				return self.error("cannot use starred expression here");
			}
			first.kind
		};
		if self.is("=") {
			return self.error("invalid syntax. Maybe you meant '==' or ':=' instead of '='?");
		}
		let open = self.tokens.last().map_or(line, |t| t.line);
		debug_assert!(open >= line);
		self.expect(")")?;
		Ok(kind)
	}

	fn braces(&mut self) -> P<Kind> {
		if self.take("}") {
			return Ok(Kind::Dict(Vec::new()));
		}
		let mut pairs = Vec::new();
		if self.take("**") {
			pairs.push((None, self.bit_or()?));
		} else {
			let first = self.star_expr()?;
			if !self.take(":") {
				let kind = if self.is_word("for") {
					let loops = self.loops()?;
					let comp = Comp { make: Make::Set, item: first, value: None, loops };
					Kind::Comp(Box::new(comp))
				} else {
					Kind::Set(self.items(first, "}")?)
				};
				self.expect("}")?;
				return Ok(kind);
			}
			let value = self.expr()?;
			if self.is_word("for") {
				let loops = self.loops()?;
				self.expect("}")?;
				let comp = Comp { make: Make::Dict, item: first, value: Some(value), loops };
				return Ok(Kind::Comp(Box::new(comp)));
			}
			pairs.push((Some(first), value));
		}
		while self.take(",") {
			if self.is("}") {
				break;
			}
			if self.take("**") {
				pairs.push((None, self.bit_or()?));
				continue;
			}
			let key = self.expr()?;
			self.expect(":")?;
			pairs.push((Some(key), self.expr()?));
		}
		self.expect("}")?;
		Ok(Kind::Dict(pairs))
	}

	/// String literals beside each other, as one.
	fn strings(&mut self) -> P<Kind> {
		let mut parts: Vec<Part> = Vec::new();
		let mut plain = true;
		loop {
			match self.tok().clone() {
				Tok::Str(text) => add_text(&mut parts, text),
				Tok::Format(pieces) => {
					plain = false;
					for part in self.pieces(pieces)? {
						match part {
							Part::Text(text) => add_text(&mut parts, text),
							field @ Part::Field { .. } => parts.push(field),
						}
					}
				},
				_ => break,
			}
			self.at += 1;
		}
		if plain {
			let text = match parts.pop() {
				Some(Part::Text(text)) => text,
				_ => String::new(),
			};
			return Ok(Kind::Const(Value::from(text)));
		}
		Ok(Kind::Format(parts))
	}

	fn pieces(&self, pieces: Vec<Piece>) -> P<Vec<Part>> {
		pieces
			.into_iter()
			.map(|piece| {
				Ok(match piece {
					Piece::Text(text) => Part::Text(text),
					Piece::Field { source, line, conversion, spec } => Part::Field {
						value: field(&source, line).map_err(|error| Syntax {
							message: format!("f-string: {}", error.message),
							line,
							col: self.tokens.get(self.at).map_or(0, |token| token.col),
							..error
						})?,
						conversion,
						spec: self.pieces(spec)?,
					},
				})
			})
			.collect()
	}
}

/// Appends `text` to the last text of `parts`.
fn add_text(parts: &mut Vec<Part>, text: String) {
	if let Some(Part::Text(last)) = parts.last_mut() {
		last.push_str(&text);
	} else {
		parts.push(Part::Text(text));
	}
}

/// A call of the interpreter's own function `name`.
fn helper(line: u32, name: &str, args: Vec<Expr>) -> Expr {
	let function = Box::new(expr(line, Kind::Name(Sym::new(name))));
	expr(line, Kind::Call(function, args.into_iter().map(Arg::One).collect()))
}

/// The test that `value`, kept in `name`, is not `None`.
fn found(line: u32, name: Sym, value: Expr) -> Expr {
	let set = expr(line, Kind::Walrus(name, Box::new(value)));
	let none = expr(line, Kind::Const(Value::None));
	expr(line, Kind::Compare(Box::new(set), vec![(Compare::IsNot, none)]))
}

/// The binary operator `sign` spells.
fn binary(sign: &str) -> Option<Binary> {
	Some(match sign {
		"+" => Binary::Add,
		"-" => Binary::Sub,
		"*" => Binary::Mul,
		"/" => Binary::Div,
		"//" => Binary::Floor,
		"%" => Binary::Mod,
		"**" => Binary::Pow,
		"@" => Binary::MatMul,
		"<<" => Binary::Shl,
		">>" => Binary::Shr,
		"&" => Binary::And,
		"|" => Binary::Or,
		"^" => Binary::Xor,
		_ => return None,
	})
}

/// What an expression that cannot be assigned to is called.
const fn described(expr: &Expr) -> &'static str {
	match &expr.kind {
		Kind::Const(Value::None) => "None",
		Kind::Const(Value::Bool(true)) => "True",
		Kind::Const(Value::Bool(false)) => "False",
		Kind::Const(Value::Ellipsis) => "ellipsis",
		Kind::Const(_) => "literal",
		Kind::Name(_) => "name",
		Kind::Tuple(_) => "tuple",
		Kind::List(_) => "list",
		Kind::Set(_) => "set display",
		Kind::Dict(_) => "dict literal",
		Kind::Unary(..) | Kind::Binary(..) | Kind::Logic { .. } => "expression",
		Kind::Compare(..) => "comparison",
		Kind::If(_) => "conditional expression",
		Kind::Lambda(_) => "lambda",
		Kind::Comp(_) => "comprehension",
		Kind::Attr(..) => "attribute",
		Kind::Index(..) | Kind::Slice(_) => "subscript",
		Kind::Call(..) => "function call",
		Kind::Star(_) => "starred",
		Kind::Format(_) => "f-string expression",
		Kind::Walrus(..) | Kind::Capture(..) => "named expression",
		Kind::Yield(_) | Kind::YieldFrom(_) => "yield expression",
	}
}
