//! Proves two stylesheets cascade identically: both parse without errors and
//! flatten to the same rules (selectors with specificity, declarations,
//! media) in the same order, plus the same `@keyframes` and `@font-face`
//! blocks. Source positions (`StyleRule::line`/`column`) are ignored, so a
//! flat sheet and its CSS Nesting rewrite compare equal when the engine sees
//! no difference.
//!
//! Values the engine keeps as text (`var()` and `light-dark()` values, custom
//! properties) compare as token streams: whitespace, number spelling
//! (`.5`/`0.5`), quote style and identifier case are a formatter's business,
//! not the cascade's.
//!
//! `tools/css/nest.ts` produces the nested sheets and `oxfmt` formats them;
//! whoever runs either (or edits a sheet by hand) runs this against the
//! previous copy:
//!
//! ```sh
//! cargo run -p stencil-css --example equiv -- before.css after.css
//! ```
//!
//! Exit 0 when equivalent; 1 with the first mismatching rule index and both
//! sides' selectors otherwise (2 for usage or read errors).

use std::{fmt::Write as _, process::ExitCode};

use stencil_css::{
	Combinator, DeclValue, Declaration, Keyframes, Parser, Selector, StyleRule, Stylesheet,
	SyntaxError, Token, parse_stylesheet,
};

fn main() -> ExitCode {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let [before, after] = args.as_slice() else {
		eprintln!("usage: equiv before.css after.css");
		return ExitCode::from(2);
	};
	let (Some(a), Some(b)) = (load(before), load(after)) else {
		return ExitCode::from(2);
	};
	if a.keyframes.len() != b.keyframes.len()
		|| !a
			.keyframes
			.iter()
			.zip(&b.keyframes)
			.all(|(x, y)| same_keyframes(x, y))
	{
		eprintln!("@keyframes differ");
		return ExitCode::FAILURE;
	}
	if a.font_faces != b.font_faces {
		eprintln!("@font-face blocks differ");
		return ExitCode::FAILURE;
	}
	for (i, (x, y)) in a.rules.iter().zip(&b.rules).enumerate() {
		if !same_rule(x, y) {
			eprintln!("rule {i} differs\n  {before}: {}\n  {after}: {}", describe(x), describe(y));
			return ExitCode::FAILURE;
		}
	}
	if a.rules.len() != b.rules.len() {
		let (longer, name, i) = if a.rules.len() > b.rules.len() {
			(&a, before, b.rules.len())
		} else {
			(&b, after, a.rules.len())
		};
		eprintln!(
			"{before} has {} rules, {after} has {}; rule {i} only in {name}: {}",
			a.rules.len(),
			b.rules.len(),
			describe(&longer.rules[i])
		);
		return ExitCode::FAILURE;
	}
	ExitCode::SUCCESS
}

/// Parses `path`, reporting every error.
fn load(path: &str) -> Option<Stylesheet> {
	let src = match std::fs::read_to_string(path) {
		Ok(src) => src,
		Err(e) => {
			eprintln!("{path}: {e}");
			return None;
		},
	};
	let (sheet, errors) = parse_stylesheet(&src, path);
	if errors.is_empty() {
		return Some(sheet);
	}
	for e in &errors {
		eprintln!("{e}");
	}
	None
}

/// Equality ignoring source positions.
fn same_rule(a: &StyleRule, b: &StyleRule) -> bool {
	a.selectors == b.selectors
		&& same_declarations(&a.declarations, &b.declarations)
		&& a.media == b.media
		&& a.conditions == b.conditions
		&& a.starting == b.starting
		&& a.layer == b.layer
}

/// Equality of two `@keyframes` blocks, their declarations as
/// [`same_declarations`].
fn same_keyframes(a: &Keyframes, b: &Keyframes) -> bool {
	a.name == b.name
		&& a.frames.len() == b.frames.len()
		&& a.frames.iter().zip(&b.frames).all(|(x, y)| {
			x.offsets == y.offsets && same_declarations(&x.declarations, &y.declarations)
		})
}

/// Equality of declaration lists, raw-kept values as token streams.
fn same_declarations(a: &[Declaration], b: &[Declaration]) -> bool {
	a.len() == b.len()
		&& a.iter().zip(b).all(|(x, y)| {
			x.property == y.property && x.important == y.important && same_value(&x.value, &y.value)
		})
}

/// Equality of two values, raw text compared as tokens.
fn same_value(a: &DeclValue, b: &DeclValue) -> bool {
	match (a, b) {
		(DeclValue::Unresolved(x), DeclValue::Unresolved(y)) => tokens(x) == tokens(y),
		(DeclValue::Custom { name: n, value: x }, DeclValue::Custom { name: m, value: y }) => {
			n == m && tokens(x) == tokens(y)
		},
		_ => a == b,
	}
}

/// A token of raw value text in the form a formatter cannot change.
#[derive(Debug, PartialEq)]
enum Tok {
	/// An identifier, function name or hash, lowercased; the kind in the text.
	Word(String),
	/// A number, percentage or dimension (unit lowercased), by value.
	Num(f32, String),
	/// A string's contents, whichever quotes it had.
	Str(String),
	/// A block's start, by its opening kind.
	Open(char),
	/// A block's end.
	Close,
	/// Anything else, as written.
	Other(String),
}

/// `raw` as [`Tok`]s, whitespace and comments dropped, blocks recursed into.
fn tokens(raw: &str) -> Vec<Tok> {
	let mut parser = Parser::new(raw);
	let mut out = Vec::new();
	push_tokens(&mut parser, &mut out);
	out
}

/// The worker for [`tokens`].
fn push_tokens(input: &mut Parser<'_>, out: &mut Vec<Tok>) {
	while let Ok(token) = input.next_including_whitespace().cloned() {
		let nested = match &token {
			Token::WhiteSpace(_) | Token::Comment(_) => continue,
			Token::Ident(s) => Tok::Word(format!("i:{}", s.to_ascii_lowercase())),
			Token::Function(s) => Tok::Word(format!("f:{}", s.to_ascii_lowercase())),
			Token::Hash(s) | Token::IDHash(s) => Tok::Word(format!("#{}", s.to_ascii_lowercase())),
			Token::Number { value, .. } => Tok::Num(*value, String::new()),
			Token::Percentage { unit_value, .. } => Tok::Num(*unit_value, "%".to_owned()),
			Token::Dimension { value, unit, .. } => Tok::Num(*value, unit.to_ascii_lowercase()),
			Token::QuotedString(s) | Token::UnquotedUrl(s) => Tok::Str(s.to_string()),
			Token::ParenthesisBlock => Tok::Open('('),
			Token::SquareBracketBlock => Tok::Open('['),
			Token::CurlyBracketBlock => Tok::Open('{'),
			other => Tok::Other(format!("{other:?}")),
		};
		let block = matches!(
			token,
			Token::Function(_)
				| Token::ParenthesisBlock
				| Token::SquareBracketBlock
				| Token::CurlyBracketBlock
		);
		out.push(nested);
		if block {
			if matches!(token, Token::Function(_)) {
				out.push(Tok::Open('('));
			}
			let _ = input.parse_nested_block(|i| -> Result<(), SyntaxError<()>> {
				push_tokens(i, out);
				Ok(())
			});
			out.push(Tok::Close);
		}
	}
}

/// A rule's selectors with specificities and its property names, for the
/// mismatch report.
fn describe(rule: &StyleRule) -> String {
	let selectors: Vec<String> = rule.selectors.iter().map(selector_text).collect();
	let properties: Vec<String> = rule
		.declarations
		.iter()
		.map(|d| format!("{:?}", d.property))
		.collect();
	let mut out = format!("{} {{{}}}", selectors.join(", "), properties.join(";"));
	if let Some(media) = rule.media {
		let _ = write!(out, " @media {media:?}");
	}
	out
}

/// A selector as text, with its packed specificity.
fn selector_text(selector: &Selector) -> String {
	let mut out = String::new();
	for (i, (combinator, compound)) in selector.parts.iter().enumerate() {
		if i > 0 {
			out.push_str(match combinator {
				Combinator::Descendant => " ",
				Combinator::Part => "::part",
				Combinator::Child => " > ",
				Combinator::NextSibling => " + ",
				Combinator::SubsequentSibling => " ~ ",
			});
		}
		if let Some(tag) = &compound.tag {
			out.push_str(tag);
		}
		if let Some(id) = &compound.id {
			let _ = write!(out, "#{id}");
		}
		for class in &compound.classes {
			let _ = write!(out, ".{class}");
		}
		for attr in &compound.attrs {
			let _ = write!(out, "[{}{:?}{:?}]", attr.name, attr.op, attr.value);
		}
		for pseudo in &compound.pseudo {
			let _ = write!(out, ":{pseudo:?}");
		}
		if compound.is_universal() {
			out.push('*');
		}
	}
	if let Some(pseudo) = &selector.pseudo_element {
		let _ = write!(out, "::{pseudo:?}");
	}
	let _ = write!(out, " ({:#x})", selector.specificity);
	out
}
