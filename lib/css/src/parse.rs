//! Stylesheet, inline-style and value entry points on top of cssparser's rule
//! and declaration iterators, plus `var()` substitution.

use std::{borrow::Cow, fmt, ops::Range};

use cssparser::{
	AtRuleParser, BasicParseError, CowRcStr, DeclarationParser, Delimiter, ParseError as CssError,
	Parser, ParserState, QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser, SourceLocation,
	StyleSheetParser, Token,
};
use smallvec::SmallVec;

use crate::{
	CssList, CssText, DeclValue, Declaration, Deferred, FontFace, Keyframe, Keyframes, MediaQuery,
	ParseError, Scheme, StyleRule, Stylesheet,
	diagnostic::{Cause, GrammarError, ResultAt, Text, reject, unexpected},
	properties::{
		IGNORED_PROPERTIES, Property, longhand_value, shorthand_value_into,
		translate_webkit_mask_composite,
	},
	selectors::{self, Selector},
	syntax::Extensions,
	values::{self, Value},
};

#[path = "validation.rs"]
mod validation;
pub use validation::{link_sheet, validate_sheet};

/// Longest source excerpt quoted in an error message.
const SNIPPET_CHARS: usize = 80;
/// Maximum `var()` substitution nesting (guards against reference cycles).
const MAX_VAR_DEPTH: u32 = 32;
/// Maximum bytes one `var()` substitution reads, looked-up values included
/// (values that each use another one twice double at every step).
const MAX_VAR_BYTES: usize = 4 << 20;

/// Error sink shared by the nested rule parsers.
struct Ctx<'a> {
	/// Compile-time extension grammar; runtime parses use the live registry.
	link:   Option<&'a Extensions>,
	/// Source name for messages.
	file:   &'a str,
	/// Collected errors, if requested.
	errors: Option<&'a mut Vec<ParseError>>,
}

impl Ctx<'_> {
	/// 1-based line.
	const fn line(loc: SourceLocation) -> u32 {
		loc.line + 1
	}

	/// Records an error at `loc` quoting `snippet`.
	fn error(&mut self, loc: SourceLocation, error: &CssError<Cause<'_>>, snippet: &str) {
		let Some(errors) = self.errors.as_deref_mut() else {
			return;
		};
		let snippet = snippet.trim();
		let excerpt: String = snippet.chars().take(SNIPPET_CHARS).collect();
		let ellipsis = if excerpt.len() < snippet.len() {
			"…"
		} else {
			""
		};
		errors.push(ParseError {
			file:    self.file.to_owned(),
			line:    Self::line(loc),
			column:  loc.column,
			message: stencil_i18n::tr!(
				"error.source_excerpt",
				error = error.to_string(),
				excerpt = excerpt.as_str(),
				ellipsis = ellipsis
			),
		});
	}
}

/// Parses a comma-separated list into a stack-backed `SmallVec`, avoiding a
/// heap allocation for short lists.
pub(crate) fn parse_comma_small<'i, T, const N: usize>(
	input: &mut Parser<'i>,
	mut parse: impl FnMut(&mut Parser<'i>) -> ResultAt<'i, T>,
) -> ResultAt<'i, SmallVec<[T; N]>> {
	let mut values = SmallVec::new();
	loop {
		input.skip_whitespace();
		values.push(input.parse_until_before(Delimiter::Comma, &mut parse)?);
		match input.next() {
			Err(_) => return Ok(values),
			Ok(&Token::Comma) => {},
			Ok(_) => unreachable!(),
		}
	}
}

/// Parses a stylesheet. Never panics; invalid rules and declarations are
/// dropped and reported with their 1-based line and column. Nested rules
/// arrive flattened ([`StyleRule`]).
#[must_use]
pub fn parse_stylesheet(src: &str, source: &str) -> (Stylesheet, Vec<ParseError>) {
	parse_sheet(src, source, None)
}

/// [`parse_stylesheet`] without parsing the style rules' declarations.
///
/// Each rule keeps where they are in `src` ([`Deferred`]), for
/// [`Deferred::parse`] to parse once needed. Declaration values are most of
/// a sheet's parse, and most rules of a large sheet never match.
///
/// Errors in declarations surface only from [`Deferred::parse`]; a rule
/// whose declarations all turn out invalid or ignored is one that declares
/// nothing.
#[must_use]
pub fn parse_stylesheet_deferred(
	src: &str,
	source: &str,
) -> (Stylesheet<Deferred>, Vec<ParseError>) {
	parse_sheet(src, source, None)
}

/// [`parse_stylesheet`], [`parse_stylesheet_deferred`] and, linked to
/// `link`, [`validate_sheet`]'s parse.
fn parse_sheet<D: Run>(
	src: &str,
	source: &str,
	link: Option<&Extensions>,
) -> (Stylesheet<D>, Vec<ParseError>) {
	let _span = tracing::trace_span!("parse_sheet", bytes = src.len()).entered();
	let mut errors = Vec::new();
	let mut ctx = Ctx { file: source, errors: Some(&mut errors), link };
	let mut sheet = Stylesheet::default();
	let mut input = Parser::new(src);
	let failures: Vec<_> = {
		let mut top = TopLevel { ctx: &mut ctx, sheet: &mut sheet, media: None, layer: None };
		let rules = StyleSheetParser::new(&mut input, &mut top);
		rules.filter_map(Result::err).collect()
	};
	for (error, snippet, loc) in failures {
		ctx.error(loc, &error, snippet);
	}
	errors.sort_by_key(|e| (e.line, e.column));
	(sheet, errors)
}

/// Parses a `style="..."` attribute body, dropping invalid declarations and
/// appending their diagnostics to `errors` when supplied.
#[must_use]
pub fn parse_inline(src: &str, errors: Option<&mut Vec<ParseError>>) -> Vec<Declaration> {
	let mut ctx = Ctx { file: "<inline>", errors, link: None };
	declaration_block(&mut Parser::new(src), &mut ctx)
}

/// Parses a single inline property without constructing a declaration list
/// string. Preserves `!important` and defers `var()` and `light-dark()`.
///
/// # Errors
/// Invalid values, additional declarations and custom properties.
pub fn parse_inline_value(property: Property, src: &str) -> Result<Vec<Declaration>, ParseError> {
	let mut input = Parser::new(src);
	if property == Property::Custom {
		return Err(value_error(property, &input, "expected a built-in property"));
	}
	let (raw, important) = input
		.parse_until_after(Delimiter::Semicolon, raw_value)
		.map_err(|e| value_error(property, &input, &e))?;
	if !input.is_exhausted() {
		return Err(value_error(property, &input, "expected a single declaration"));
	}
	if contains_deferred_function(raw) {
		return Ok(vec![Declaration {
			property,
			value: DeclValue::Unresolved(raw.into()),
			important,
		}]);
	}
	let mut out = if property.is_shorthand() {
		Vec::new()
	} else {
		Vec::with_capacity(1)
	};
	parsed_declaration_value_into(property, raw, important, &mut out)
		.map_err(|e| value_error(property, &input, &e))?;
	Ok(out)
}

/// Converts an internal error for a standalone value.
fn value_error(property: Property, input: &Parser<'_>, error: impl fmt::Display) -> ParseError {
	let loc = input.current_source_location();
	ParseError {
		file:    "<value>".to_owned(),
		line:    loc.line + 1,
		column:  loc.column,
		message: format!("{}: {error}", property.name()),
	}
}

/// Parses a longhand value (after `var()` substitution), including CSS-wide
/// keywords.
///
/// # Errors
/// Shorthands, custom properties and invalid values are errors.
pub fn parse_value(property: Property, src: &str) -> Result<Value, ParseError> {
	let mut input = Parser::new(src);
	if property.is_shorthand() || property == Property::Custom {
		return Err(value_error(
			property,
			&input,
			format_args!("`{}` is not a longhand", property.name()),
		));
	}
	longhand_value(property, &mut input).map_err(|e| value_error(property, &input, &e))
}

/// Parses a value for any property, expanding shorthands to longhands.
///
/// # Errors
/// Custom properties and invalid values are errors.
pub fn parse_expanded(property: Property, src: &str) -> Result<Vec<(Property, Value)>, ParseError> {
	let mut input = Parser::new(src);
	let mut out = Vec::with_capacity(if property.is_shorthand() {
		property.longhands().len()
	} else {
		1
	});
	let result = match property {
		Property::Custom => reject!("error.custom_properties_have_no_typed_value"),
		p if p.is_shorthand() => shorthand_value_into(p, &mut input, |prop, v| out.push((prop, v))),
		p => longhand_value(p, &mut input).map(|v| out.push((p, v))),
	};
	result.map_err(|e| value_error(property, &input, &e))?;
	Ok(out)
}

/// Substitutes `var()` in an [`DeclValue::Unresolved`] value, picks its
/// `light-dark()` branches for `scheme` and parses it (expanding shorthands).
///
/// # Errors
/// A missing variable without fallback (invalid at computed-value time) or an
/// invalid result.
pub fn resolve_unresolved(
	property: Property,
	raw: &str,
	lookup: &dyn Fn(&str) -> Option<String>,
	scheme: Scheme,
) -> Result<Vec<(Property, Value)>, ParseError> {
	let substituted: Cow<'_, str> = if has_function_bytes(raw, b"var(") {
		let Some(substituted) = substitute_vars(raw, lookup) else {
			let input = Parser::new(raw);
			return Err(value_error(property, &input, format_args!("unresolvable var() in `{raw}`")));
		};
		Cow::Owned(substituted)
	} else {
		Cow::Borrowed(raw)
	};
	parse_expanded(property, &pick_light_dark(&substituted, scheme))
}

// ---------------------------------------------------------------------------
// Rule parsers
// ---------------------------------------------------------------------------

impl Deferred {
	/// Parses the declarations from `src`, the source the deferred parse
	/// read (the sheet `file`, for error messages): what
	/// [`parse_stylesheet`] gives the rule, and the errors it would have
	/// reported for them.
	///
	/// # Panics
	/// When `src` is shorter than the source the deferred parse read, or the
	/// span does not fall on character boundaries of it.
	#[must_use]
	pub fn parse(self, src: &str, file: &str) -> (CssList<Declaration>, Vec<ParseError>) {
		let mut errors = Vec::new();
		let mut ctx = Ctx { file, errors: Some(&mut errors), link: None };
		let declarations = declaration_block(&mut Parser::new(&src[self.start..self.end]), &mut ctx);
		for error in &mut errors {
			error.line += self.line;
		}
		(declarations.into(), errors)
	}
}

/// A declaration run holds values or a source range to parse separately.
trait Run: Clone + Default + 'static {
	/// Adds the declaration `name: raw` (`!important` when `important`),
	/// spanning `span` of the source from 0-based line `line`, with the
	/// extension grammar of the providers it is `link`ed to.
	fn add<'i>(
		&mut self,
		link: Option<&Extensions>,
		name: CowRcStr<'i>,
		raw: &'i str,
		important: bool,
		span: Range<usize>,
		line: u32,
	) -> ResultAt<'i, ()>;

	/// Whether it holds no declaration (its rule files nothing).
	fn is_empty(&self) -> bool;
}

impl Run for CssList<Declaration> {
	fn add<'i>(
		&mut self,
		link: Option<&Extensions>,
		name: CowRcStr<'i>,
		raw: &'i str,
		important: bool,
		_: Range<usize>,
		_: u32,
	) -> ResultAt<'i, ()> {
		let out = self.to_mut();
		match link {
			Some(providers) => validation::linked_into(providers, name, raw, important, out),
			None => declarations_into(name, raw, important, out),
		}
	}

	fn is_empty(&self) -> bool {
		Self::is_empty(self)
	}
}

impl Run for Deferred {
	/// Takes every declaration [`declarations_into`] takes, without parsing its
	/// value. Of those it refuses, refuses the ones whose value holds a `{}`
	/// block (an unknown property, or a block no `var()` or `light-dark()`
	/// keeps unparsed): a nested rule such as `a:hover { … }` is first tried
	/// as a declaration, and becomes a rule only once refused. The rest are
	/// dropped, and reported, by [`Deferred::parse`].
	fn add<'i>(
		&mut self,
		_: Option<&Extensions>,
		name: CowRcStr<'i>,
		raw: &'i str,
		_: bool,
		span: Range<usize>,
		line: u32,
	) -> ResultAt<'i, ()> {
		if raw.contains('{')
			&& has_block(raw)
			&& !name.starts_with("--")
			&& !crate::eq_ignore_ascii_case_in(&name, IGNORED_PROPERTIES)
		{
			if Property::from_name(&name).is_none() {
				return reject!("error.unknown_property", name = name);
			}
			if !contains_deferred_function(raw) {
				return reject!("error.a_block_in_the_value_of", name = name);
			}
		}
		if self.is_empty() {
			*self = Self { start: span.start, end: span.end, line };
		} else {
			self.end = span.end;
		}
		Ok(())
	}

	fn is_empty(&self) -> bool {
		self.start == self.end
	}
}

/// Whether `raw` holds a `{}` block outside any function or other block.
fn has_block(raw: &str) -> bool {
	let mut input = Parser::new(raw);
	while let Ok(token) = input.next_including_whitespace_and_comments() {
		if matches!(token, Token::CurlyBracketBlock) {
			return true;
		}
	}
	false
}

/// Top-level (and `@media` body) rule parser.
struct TopLevel<'a, 'e, D: 'static> {
	/// Error sink.
	ctx:   &'a mut Ctx<'e>,
	/// Output.
	sheet: &'a mut Stylesheet<D>,
	/// Enclosing media query.
	media: Option<MediaQuery>,
	/// Enclosing cascade layer ([`Stylesheet::layers`] index).
	layer: Option<usize>,
}

/// Parsed at-rule preludes.
enum AtPrelude {
	/// `@media <query>`.
	Media(MediaQuery),
	/// `@layer` with its (dotted) names: one or none before a block, a list
	/// in a statement.
	Layer(Vec<Vec<String>>),
	Condition(crate::RuleCondition),
	Starting,
	/// `@font-face`.
	FontFace,
	/// `@keyframes <name>`.
	Keyframes(String),
}

impl<'i, D: Run> QualifiedRuleParser<'i> for TopLevel<'_, '_, D> {
	type Error = Cause<'i>;
	type Prelude = Vec<Selector>;
	type QualifiedRule = ();

	fn parse_prelude(
		&mut self,
		input: &mut Parser<'i>,
	) -> Result<Vec<Selector>, CssError<Cause<'i>>> {
		selectors::selector_list(input)
	}

	fn parse_block(
		&mut self,
		prelude: Vec<Selector>,
		start: &ParserState,
		input: &mut Parser<'i>,
	) -> Result<(), CssError<Cause<'i>>> {
		let at = Some(start.source_location());
		let selectors = Cow::Owned(prelude);
		style_body(self.ctx, self.sheet, selectors, self.media, self.layer, at, input);
		Ok(())
	}
}

impl<D: Run> TopLevel<'_, '_, D> {
	/// Parses `input` as the rules of a nested block (`@media`, `@layer`)
	/// under `media` and `layer`, reporting what is invalid.
	fn nested(&mut self, media: Option<MediaQuery>, layer: Option<usize>, input: &mut Parser<'_>) {
		let failures: Vec<_> = {
			let mut nested = TopLevel { ctx: &mut *self.ctx, sheet: &mut *self.sheet, media, layer };
			let rules = StyleSheetParser::new(input, &mut nested);
			rules.filter_map(Result::err).collect()
		};
		for (error, snippet, loc) in failures {
			self.ctx.error(loc, &error, snippet);
		}
	}
}

impl<'i, D: Run> AtRuleParser<'i> for TopLevel<'_, '_, D> {
	type AtRule = ();
	type Error = Cause<'i>;
	type Prelude = AtPrelude;

	fn parse_prelude(
		&mut self,
		name: CowRcStr<'i>,
		input: &mut Parser<'i>,
	) -> Result<AtPrelude, CssError<Cause<'i>>> {
		let mut buf = [0u8; 64];
		match crate::ascii_lower(&name, &mut buf) {
			Some("media") => media_query(input).map(AtPrelude::Media),
			Some("layer") => layer_names(input).map(AtPrelude::Layer),
			Some("scope") => scope_query(input).map(AtPrelude::Condition),
			Some("container") => container_query(input).map(AtPrelude::Condition),
			Some("starting-style") => {
				input.expect_exhausted()?;
				Ok(AtPrelude::Starting)
			},
			Some("font-face") => Ok(AtPrelude::FontFace),
			Some("keyframes" | "-webkit-keyframes") => {
				let token = input.next()?.clone();
				match token {
					Token::Ident(n) | Token::QuotedString(n) => Ok(AtPrelude::Keyframes(n.to_string())),
					t => unexpected(t),
				}
			},
			_ => reject!("error.unsupported_at_rule", other = Text::Lowercase(name)),
		}
	}

	fn parse_block(
		&mut self,
		prelude: AtPrelude,
		_start: &ParserState,
		input: &mut Parser<'i>,
	) -> Result<(), CssError<Cause<'i>>> {
		match prelude {
			AtPrelude::Media(query) => {
				let media = Some(self.media.map_or(query, |outer| outer.and(query)));
				self.nested(media, self.layer, input);
			},
			AtPrelude::Layer(names) => {
				let layer = match names.as_slice() {
					[] => self.sheet.anonymous_layer(self.layer),
					[name] => self.sheet.declare_layer(self.layer, name),
					_ => return reject!("error.an_layer_block_names_one_layer"),
				};
				self.nested(self.media, Some(layer), input);
			},
			condition @ (AtPrelude::Condition(_) | AtPrelude::Starting) => {
				let first = self.sheet.rules.len();
				self.nested(self.media, self.layer, input);
				condition.apply(&mut self.sheet.rules[first..]);
			},
			AtPrelude::FontFace => {
				let mut body = FontFaceBody::default();
				let failures: Vec<_> = {
					let iter: RuleBodyParser<'_, '_, FontFaceBody, (), Cause<'i>> =
						RuleBodyParser::new(input, &mut body);
					iter.filter_map(Result::err).collect()
				};
				for (error, snippet, loc) in failures {
					self.ctx.error(loc, &error, snippet);
				}
				let (Some(family), Some(src)) = (body.family, body.src) else {
					return reject!("error.font_face_needs_font_family_and_src");
				};
				self.sheet.font_faces.push(FontFace {
					family,
					src,
					weight: body.weight.unwrap_or((400.0, 400.0)),
				});
			},
			AtPrelude::Keyframes(name) => {
				let mut body = KeyframesBody { ctx: &mut *self.ctx };
				let results: Vec<_> = {
					let iter: RuleBodyParser<'_, '_, KeyframesBody<'_, '_>, Keyframe, Cause<'i>> =
						RuleBodyParser::new(input, &mut body);
					iter.collect()
				};
				let mut frames = Vec::with_capacity(results.len());
				for result in results {
					match result {
						Ok(frame) => frames.push(frame),
						Err((error, snippet, loc)) => self.ctx.error(loc, &error, snippet),
					}
				}
				self
					.sheet
					.keyframes
					.push(Keyframes { name: name.into(), frames: frames.into() });
			},
		}
		Ok(())
	}

	fn rule_without_block(&mut self, prelude: AtPrelude, _start: &ParserState) -> Result<(), ()> {
		match prelude {
			AtPrelude::Layer(names) if !names.is_empty() => {
				for name in &names {
					self.sheet.declare_layer(self.layer, name);
				}
				Ok(())
			},
			_ => Err(()),
		}
	}
}

impl AtPrelude {
	fn apply<D>(self, rules: &mut [StyleRule<D>]) {
		match self {
			Self::Condition(c) => {
				for rule in rules {
					rule.conditions.insert(0, c.clone());
				}
			},
			Self::Starting => {
				for rule in rules {
					rule.starting = true;
				}
			},
			_ => {},
		}
	}
}

fn scope_query<'i>(input: &mut Parser<'i>) -> ResultAt<'i, crate::RuleCondition> {
	let roots = if input.try_parse(|p| p.expect_parenthesis_block()).is_ok() {
		input.parse_nested_block(selectors::selector_list)?
	} else {
		Vec::new()
	};
	let limits = if input.is_exhausted() {
		Vec::new()
	} else {
		input.expect_ident_matching("to")?;
		input.expect_parenthesis_block()?;
		input.parse_nested_block(selectors::selector_list)?
	};
	input.expect_exhausted()?;
	Ok(crate::RuleCondition::Scope { roots: roots.into(), limits: limits.into() })
}

/// Unlike a declaration accepting unitless numbers, a query needs a length
/// after folding the math tree. A number may multiply a length, not replace it.
fn container_px<'i>(input: &mut Parser<'i>) -> ResultAt<'i, f32> {
	let px = if let Ok(name) = input.try_parse(|i| i.expect_function().cloned()) {
		let math = input.parse_nested_block(|i| values::math_fn_token(name, i))?;
		match math.simplify() {
			crate::Calc::Leaf(length) => length.as_px(),
			_ => None,
		}
	} else {
		values::length(input, false)?.as_px()
	};
	px.filter(|v| v.is_finite()).ok_or_else(|| {
		CssError::custom(Cause::Literal("container size must be an absolute CSS length"))
	})
}

fn resolved_container_px(text: &str) -> Option<f32> {
	let mut input = Parser::new(text);
	let px = container_px(&mut input).ok()?;
	input.expect_exhausted().ok()?;
	Some(px)
}

impl crate::SizeThreshold {
	/// Resolves a bound in the container's local CSS pixels. Missing variables,
	/// cycles and substitutions that aren't absolute lengths fail the query.
	#[must_use]
	pub fn resolve<S: AsRef<str>>(
		&self,
		lookup: &dyn Fn(&str) -> Option<S>,
		scheme: Scheme,
	) -> Option<f32> {
		match self {
			Self::Px(px) => Some(*px),
			Self::Deferred(raw) => {
				let text = substitute_vars(raw, lookup)?;
				resolved_container_px(&pick_light_dark(&text, scheme))
			},
		}
	}
}

fn container_query<'i>(input: &mut Parser<'i>) -> ResultAt<'i, crate::RuleCondition> {
	use crate::{SizeAxis::*, SizeComparison as C};
	fn op<'i>(i: &mut Parser<'i>) -> ResultAt<'i, C> {
		let strict = match i.next()?.clone() {
			Token::Delim('<') => C::Less,
			Token::Delim('>') => C::Greater,
			Token::Delim('=') => return Ok(C::Equal),
			t => return unexpected(t),
		};
		Ok(if i.try_parse(|i| i.expect_delim('=')).is_ok() {
			if strict == C::Less {
				C::AtMost
			} else {
				C::AtLeast
			}
		} else {
			strict
		})
	}
	fn threshold<'i>(i: &mut Parser<'i>) -> ResultAt<'i, crate::SizeThreshold> {
		use crate::SizeThreshold;
		let error = match i.try_parse(container_px) {
			Ok(px) => return Ok(SizeThreshold::Px(px)),
			Err(error) => error,
		};
		// Consume just one function so a reversed or chained comparison can
		// continue after it. Validate the arithmetic after substitution.
		i.skip_whitespace();
		let start = i.position();
		let Ok(name) = i.expect_function() else {
			return Err(error);
		};
		let direct = name.eq_ignore_ascii_case("var");
		if !direct
			&& !["calc", "min", "max", "clamp"]
				.iter()
				.any(|f| name.eq_ignore_ascii_case(f))
		{
			return Err(error);
		}
		let nested = i.parse_nested_block(|p| Ok(tokens_contain(p, "var")))?;
		if !direct && !nested {
			return Err(error);
		}
		let raw = i.slice_from(start);
		validation::variable_syntax(&mut Parser::new(raw))?;
		Ok(SizeThreshold::Deferred(raw.into()))
	}
	let name = input
		.try_parse(|i| i.expect_ident_cloned())
		.ok()
		.map(|n| n.to_string());
	let mut bounds = Vec::new();
	loop {
		input.expect_parenthesis_block()?;
		input.parse_nested_block(|i| {
			let left = i
				.try_parse(threshold)
				.ok()
				.map(|v| op(i).map(|op| (v, op)))
				.transpose()?;
			let raw_feature = i.expect_ident_cloned()?;
			let mut buf = [0u8; 64];
			let Some(feature) = crate::ascii_lower(&raw_feature, &mut buf) else {
				return reject!("error.unsupported_media_feature", name = Text::Lowercase(raw_feature));
			};
			let (prefix, axis) = if let Some(axis) = feature.strip_prefix("min-") {
				(Some(C::AtLeast), axis)
			} else if let Some(axis) = feature.strip_prefix("max-") {
				(Some(C::AtMost), axis)
			} else {
				(None, feature)
			};
			let axis = match axis {
				"width" => Width,
				"height" => Height,
				"inline-size" => Inline,
				"block-size" => Block,
				_ => {
					return reject!(
						"error.unsupported_media_feature",
						name = Text::Lowercase(raw_feature),
					);
				},
			};
			if let Some((v, first)) = left {
				if prefix.is_some() {
					return reject!(
						"error.unsupported_media_feature",
						name = Text::Lowercase(raw_feature),
					);
				}
				bounds.push((axis, first.reversed(), v));
				if !i.is_exhausted() {
					let second = op(i)?;
					let ascending = |op| matches!(op, C::Less | C::AtMost);
					if first == C::Equal || second == C::Equal || ascending(first) != ascending(second) {
						return reject!(
							"error.unsupported_media_feature",
							name = Text::Lowercase(raw_feature),
						);
					}
					bounds.push((axis, second, threshold(i)?));
				}
			} else if i.try_parse(|p| p.expect_colon()).is_ok() {
				bounds.push((axis, prefix.unwrap_or(C::Equal), threshold(i)?));
			} else {
				if prefix.is_some() {
					return reject!(
						"error.unsupported_media_feature",
						name = Text::Lowercase(raw_feature),
					);
				}
				bounds.push((axis, op(i)?, threshold(i)?));
			}
			i.expect_exhausted()?;
			Ok(())
		})?;
		if input.is_exhausted() {
			break;
		}
		input.expect_ident_matching("and")?;
	}
	Ok(crate::RuleCondition::Container(crate::ContainerQuery {
		name:   name.map(CssText::from),
		bounds: bounds.into(),
	}))
}

/// Parses an `@layer` prelude: comma-separated dotted names (`base`,
/// `theme.dark`), or none.
fn layer_names<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Vec<Vec<String>>> {
	if input.is_exhausted() {
		return Ok(Vec::new());
	}
	input.parse_comma_separated(|input| {
		let mut name = vec![input.expect_ident()?.to_string()];
		loop {
			let state = input.state();
			if !matches!(input.next_including_whitespace(), Ok(&Token::Delim('.'))) {
				input.reset(&state);
				break;
			}
			match input.next_including_whitespace()?.clone() {
				Token::Ident(part) => name.push(part.to_string()),
				t => return unexpected(t),
			}
		}
		Ok(name)
	})
}

/// A style rule's body: declarations, nested style rules and nested `@media`
/// blocks, flattened into [`Stylesheet::rules`] in source order.
///
/// Declarations after a nested rule form a rule of their own at their place
/// (CSS Nesting's nested declarations rules), so they still beat that nested
/// rule at equal specificity.
struct StyleBody<'a, 'e, D: 'static> {
	/// Error sink.
	ctx:       &'a mut Ctx<'e>,
	/// Output.
	sheet:     &'a mut Stylesheet<D>,
	/// The rule's selectors: what its declarations style and `&` stands for
	/// (its own, or a nested `@media`'s parent's).
	selectors: Cow<'a, [Selector]>,
	/// Enclosing `@media` conditions, combined.
	media:     Option<MediaQuery>,
	/// Enclosing cascade layer ([`Stylesheet::layers`] index).
	layer:     Option<usize>,
	/// Declarations since the body began or since the last nested rule.
	run:       D,
	/// Where `run` sits in the cascade: the rule's start for its leading
	/// declarations, else the first declaration after a nested rule.
	at:        Option<SourceLocation>,
}

/// Parses a block's contents as the body of a rule on `selectors`, reporting
/// what is invalid.
fn style_body<D: Run>(
	ctx: &mut Ctx<'_>,
	sheet: &mut Stylesheet<D>,
	selectors: Cow<'_, [Selector]>,
	media: Option<MediaQuery>,
	layer: Option<usize>,
	at: Option<SourceLocation>,
	input: &mut Parser<'_>,
) {
	let mut body = StyleBody { ctx, sheet, selectors, media, layer, run: D::default(), at };
	let failures: Vec<_> = {
		let iter: RuleBodyParser<'_, '_, StyleBody<'_, '_, D>, (), Cause<'_>> =
			RuleBodyParser::new(input, &mut body);
		iter.filter_map(Result::err).collect()
	};
	for (error, snippet, loc) in failures {
		body.ctx.error(loc, &error, snippet);
	}
	body.finish();
}

impl<D: Run> StyleBody<'_, '_, D> {
	/// Emits the pending declarations as a rule on a copy of the selectors
	/// (a nested rule follows); the next run starts at its first declaration.
	fn flush(&mut self) {
		if self.run.is_empty() {
			self.at = None;
		} else {
			let selectors = self.selectors.to_vec();
			self.push(selectors);
		}
	}

	/// Emits the body's last run as a rule, taking the selectors.
	fn finish(mut self) {
		if !self.run.is_empty() {
			let selectors = std::mem::take(&mut self.selectors).into_owned();
			self.push(selectors);
		}
	}

	/// Emits the pending declarations as a rule on `selectors`.
	fn push(&mut self, selectors: Vec<Selector>) {
		let at = self
			.at
			.take()
			.expect("a run of declarations has a position");
		self.sheet.rules.push(StyleRule {
			selectors:    selectors.into(),
			declarations: std::mem::take(&mut self.run),
			media:        self.media,
			layer:        self.layer,
			conditions:   CssList::new(),
			starting:     false,
			line:         Ctx::line(at),
			column:       at.column,
		});
	}
}

impl<'i, D: Run> DeclarationParser<'i> for StyleBody<'_, '_, D> {
	type Declaration = ();
	type Error = Cause<'i>;

	fn parse_value(
		&mut self,
		name: CowRcStr<'i>,
		input: &mut Parser<'i>,
		start: &ParserState,
	) -> Result<(), CssError<Cause<'i>>> {
		let (raw, important) = raw_value(input)?;
		let span = start.position().byte_index()..input.position().byte_index();
		let at = start.source_location();
		self
			.run
			.add(self.ctx.link, name, raw, important, span, at.line)?;
		self.at.get_or_insert(at);
		Ok(())
	}
}

impl<'i, D: Run> QualifiedRuleParser<'i> for StyleBody<'_, '_, D> {
	type Error = Cause<'i>;
	type Prelude = Vec<Selector>;
	type QualifiedRule = ();

	fn parse_prelude(
		&mut self,
		input: &mut Parser<'i>,
	) -> Result<Vec<Selector>, CssError<Cause<'i>>> {
		selectors::nested_selector_list(input, &self.selectors)
	}

	fn parse_block(
		&mut self,
		prelude: Vec<Selector>,
		start: &ParserState,
		input: &mut Parser<'i>,
	) -> Result<(), CssError<Cause<'i>>> {
		self.flush();
		let at = Some(start.source_location());
		let selectors = Cow::Owned(prelude);
		style_body(self.ctx, self.sheet, selectors, self.media, self.layer, at, input);
		Ok(())
	}
}

impl<'i, D: Run> AtRuleParser<'i> for StyleBody<'_, '_, D> {
	type AtRule = ();
	type Error = Cause<'i>;
	type Prelude = AtPrelude;

	fn parse_prelude(
		&mut self,
		name: CowRcStr<'i>,
		input: &mut Parser<'i>,
	) -> Result<AtPrelude, CssError<Cause<'i>>> {
		let mut buf = [0u8; 64];
		match crate::ascii_lower(&name, &mut buf) {
			Some("media") => media_query(input).map(AtPrelude::Media),
			Some("layer") => layer_names(input).map(AtPrelude::Layer),
			Some("scope") => scope_query(input).map(AtPrelude::Condition),
			Some("container") => container_query(input).map(AtPrelude::Condition),
			Some("starting-style") => {
				input.expect_exhausted()?;
				Ok(AtPrelude::Starting)
			},
			_ => {
				reject!("error.cannot_nest_inside_a_style_rule", other = Text::Lowercase(name))
			},
		}
	}

	fn parse_block(
		&mut self,
		query: AtPrelude,
		_start: &ParserState,
		input: &mut Parser<'i>,
	) -> Result<(), CssError<Cause<'i>>> {
		self.flush();
		let mut media = self.media;
		let mut layer = self.layer;
		match &query {
			AtPrelude::Media(q) => media = Some(media.map_or(*q, |outer| outer.and(*q))),
			AtPrelude::Layer(names) => {
				layer = Some(match names.as_slice() {
					[] => self.sheet.anonymous_layer(layer),
					[name] => self.sheet.declare_layer(layer, name),
					_ => return reject!("error.an_layer_block_names_one_layer"),
				})
			},
			_ => {},
		}
		let first = self.sheet.rules.len();
		let selectors = Cow::Borrowed(&*self.selectors);
		style_body(self.ctx, self.sheet, selectors, media, layer, None, input);
		query.apply(&mut self.sheet.rules[first..]);
		Ok(())
	}
}

impl<'i, D: Run> RuleBodyItemParser<'i, (), Cause<'i>> for StyleBody<'_, '_, D> {
	fn parse_declarations(&self) -> bool {
		true
	}

	fn parse_qualified(&self) -> bool {
		true
	}
}

/// Parses an `@media` prelude.
fn media_query<'i>(input: &mut Parser<'i>) -> ResultAt<'i, MediaQuery> {
	let mut query = MediaQuery::default();
	while !input.is_exhausted() {
		let token = input.next()?.clone();
		match token {
			Token::Ident(word)
				if ["and", "screen", "all", "only"]
					.iter()
					.any(|k| word.eq_ignore_ascii_case(k)) => {},
			Token::ParenthesisBlock => {
				let mut feature = MediaQuery::default();
				input.parse_nested_block(|i| media_feature(i, &mut feature))?;
				query = query.and(feature);
			},
			t => return unexpected(t),
		}
	}
	Ok(query)
}

/// Parses one `(feature: value)`.
fn media_feature<'i>(input: &mut Parser<'i>, query: &mut MediaQuery) -> ResultAt<'i, ()> {
	let raw_name = input.expect_ident_cloned()?;
	let mut buf = [0u8; 64];
	let lower = crate::ascii_lower(&raw_name, &mut buf);
	input.expect_colon()?;
	let px = |i: &mut Parser<'i>| -> ResultAt<'i, f32> {
		match values::length(i, false)?.as_px() {
			Some(v) => Ok(v),
			None => reject!("error.media_query_lengths_must_be_in_px"),
		}
	};
	match lower {
		Some("max-width") => query.max_width = Some(px(input)?),
		Some("max-height") => query.max_height = Some(px(input)?),
		Some("prefers-reduced-motion") => {
			let value = input.expect_ident_cloned()?;
			if !value.eq_ignore_ascii_case("reduce") {
				return reject!(
					"error.unsupported_prefers_reduced_motion_value",
					other = Text::Lowercase(value),
				);
			}
			query.reduced_motion = true;
		},
		Some("prefers-reduced-transparency") => {
			let value = input.expect_ident_cloned()?;
			let reduce = if value.eq_ignore_ascii_case("reduce") {
				true
			} else if value.eq_ignore_ascii_case("no-preference") {
				false
			} else {
				return reject!(
					"error.unsupported_prefers_reduced_transparency_value",
					other = Text::Lowercase(value),
				);
			};
			query.reduced_transparency = Some(reduce);
		},
		Some("prefers-contrast") => {
			let value = input.expect_ident_cloned()?;
			query.increased_contrast = Some(if value.eq_ignore_ascii_case("more") {
				true
			} else if value.eq_ignore_ascii_case("no-preference") {
				false
			} else {
				return reject!(
					"error.unsupported_prefers_contrast_value",
					other = Text::Lowercase(value),
				);
			});
		},
		Some("prefers-color-scheme") => {
			let value = input.expect_ident_cloned()?;
			query.color_scheme = Some(if value.eq_ignore_ascii_case("light") {
				Scheme::Light
			} else if value.eq_ignore_ascii_case("dark") {
				Scheme::Dark
			} else {
				return reject!(
					"error.unsupported_prefers_color_scheme_value",
					other = Text::Lowercase(value),
				);
			});
		},
		_ => return reject!("error.unsupported_media_feature", name = Text::Lowercase(raw_name)),
	}
	Ok(())
}

/// `@keyframes` body parser (keyframe rules only).
struct KeyframesBody<'a, 'e> {
	/// Error sink for keyframe declarations.
	ctx: &'a mut Ctx<'e>,
}

impl<'i> QualifiedRuleParser<'i> for KeyframesBody<'_, '_> {
	type Error = Cause<'i>;
	type Prelude = Vec<f32>;
	type QualifiedRule = Keyframe;

	fn parse_prelude(&mut self, input: &mut Parser<'i>) -> Result<Vec<f32>, CssError<Cause<'i>>> {
		input.parse_comma_separated(|i| {
			let token = i.next()?.clone();
			match token {
				Token::Ident(n) if n.eq_ignore_ascii_case("from") => Ok(0.0),
				Token::Ident(n) if n.eq_ignore_ascii_case("to") => Ok(1.0),
				Token::Percentage { unit_value, .. } if (0.0..=1.0).contains(&unit_value) => {
					Ok(unit_value)
				},
				t => unexpected(t),
			}
		})
	}

	fn parse_block(
		&mut self,
		offsets: Vec<f32>,
		_start: &ParserState,
		input: &mut Parser<'i>,
	) -> Result<Keyframe, CssError<Cause<'i>>> {
		Ok(Keyframe {
			offsets:      offsets.into(),
			declarations: declaration_block(input, self.ctx).into(),
		})
	}
}

impl<'i> AtRuleParser<'i> for KeyframesBody<'_, '_> {
	type AtRule = Keyframe;
	type Error = Cause<'i>;
	type Prelude = ();
}

impl<'i> DeclarationParser<'i> for KeyframesBody<'_, '_> {
	type Declaration = Keyframe;
	type Error = Cause<'i>;
}

impl<'i> RuleBodyItemParser<'i, Keyframe, Cause<'i>> for KeyframesBody<'_, '_> {
	fn parse_declarations(&self) -> bool {
		false
	}

	fn parse_qualified(&self) -> bool {
		true
	}
}

/// `@font-face` descriptor parser.
#[derive(Default)]
struct FontFaceBody {
	/// `font-family`.
	family: Option<CssText>,
	/// First `url()` of `src`.
	src:    Option<CssText>,
	/// `font-weight` range.
	weight: Option<(f32, f32)>,
}

/// Consumes the rest of a value.
fn skip_rest(input: &mut Parser<'_>) {
	while input.next().is_ok() {}
}

/// Parses a `font-weight` descriptor (`normal`, `bold`, `<n>`, `<n> <n>`).
fn font_face_weight<'i>(input: &mut Parser<'i>) -> ResultAt<'i, (f32, f32)> {
	let one = |i: &mut Parser<'i>| -> ResultAt<'i, f32> {
		let token = i.next()?.clone();
		match token {
			Token::Number { value, .. } => Ok(value),
			Token::Ident(n) if n.eq_ignore_ascii_case("normal") => Ok(400.0),
			Token::Ident(n) if n.eq_ignore_ascii_case("bold") => Ok(700.0),
			t => unexpected(t),
		}
	};
	let lo = one(input)?;
	let hi = input.try_parse(one).unwrap_or(lo);
	Ok((lo.min(hi), lo.max(hi)))
}

impl<'i> DeclarationParser<'i> for FontFaceBody {
	type Declaration = ();
	type Error = Cause<'i>;

	fn parse_value(
		&mut self,
		name: CowRcStr<'i>,
		input: &mut Parser<'i>,
		_start: &ParserState,
	) -> Result<(), CssError<Cause<'i>>> {
		let mut buf = [0u8; 64];
		match crate::ascii_lower(&name, &mut buf) {
			Some("font-family") => {
				let Some(values::FontFamily::Named(family)) =
					values::font_families(input)?.into_iter().next()
				else {
					return reject!("error.font_face_font_family_must_be_a_family");
				};
				self.family = Some(family);
			},
			Some("src") => {
				self.src = Some(values::url(input)?.into());
				skip_rest(input);
			},
			Some("font-weight") => self.weight = Some(font_face_weight(input)?),
			Some(
				"font-display"
				| "font-style"
				| "font-stretch"
				| "unicode-range"
				| "font-feature-settings",
			) => {
				skip_rest(input);
			},
			_ => {
				return reject!("error.unknown_font_face_descriptor", other = Text::Lowercase(name));
			},
		}
		Ok(())
	}
}

impl<'i> AtRuleParser<'i> for FontFaceBody {
	type AtRule = ();
	type Error = Cause<'i>;
	type Prelude = ();
}

impl<'i> QualifiedRuleParser<'i> for FontFaceBody {
	type Error = Cause<'i>;
	type Prelude = ();
	type QualifiedRule = ();
}

impl<'i> RuleBodyItemParser<'i, (), Cause<'i>> for FontFaceBody {
	fn parse_declarations(&self) -> bool {
		true
	}

	fn parse_qualified(&self) -> bool {
		false
	}
}

// ---------------------------------------------------------------------------
// Declarations
// ---------------------------------------------------------------------------

/// Declaration-list parser (style rules, keyframes, inline styles).
struct DeclParser<'a, 'out> {
	link: Option<&'a Extensions>,
	out:  &'out mut Vec<Declaration>,
}

impl<'i> DeclarationParser<'i> for DeclParser<'_, '_> {
	type Declaration = ();
	type Error = Cause<'i>;

	fn parse_value(
		&mut self,
		name: CowRcStr<'i>,
		input: &mut Parser<'i>,
		_start: &ParserState,
	) -> Result<(), CssError<Cause<'i>>> {
		let (raw, important) = raw_value(input)?;
		match self.link {
			Some(providers) => validation::linked_into(providers, name, raw, important, self.out),
			None => declarations_into(name, raw, important, self.out),
		}
	}
}

impl<'i> AtRuleParser<'i> for DeclParser<'_, '_> {
	type AtRule = ();
	type Error = Cause<'i>;
	type Prelude = ();
}

impl<'i> QualifiedRuleParser<'i> for DeclParser<'_, '_> {
	type Error = Cause<'i>;
	type Prelude = ();
	type QualifiedRule = ();
}

impl<'i> RuleBodyItemParser<'i, (), Cause<'i>> for DeclParser<'_, '_> {
	fn parse_declarations(&self) -> bool {
		true
	}

	fn parse_qualified(&self) -> bool {
		false
	}
}

/// Parses a `{ ... }` declaration list, reporting invalid declarations.
fn declaration_block(input: &mut Parser<'_>, ctx: &mut Ctx<'_>) -> Vec<Declaration> {
	let mut out = Vec::new();
	{
		let mut parser = DeclParser { link: ctx.link, out: &mut out };
		let iter: RuleBodyParser<'_, '_, DeclParser<'_, '_>, (), Cause<'_>> =
			RuleBodyParser::new(input, &mut parser);
		for item in iter {
			if let Err((error, snippet, loc)) = item {
				ctx.error(loc, &error, snippet);
			}
		}
	}
	out
}

/// Takes the raw value text and strips a trailing `!important`.
fn raw_value<'i>(input: &mut Parser<'i>) -> ResultAt<'i, (&'i str, bool)> {
	input.skip_whitespace();
	let start = input.position();
	loop {
		let token = match input.next_including_whitespace_and_comments() {
			Ok(t) => t.clone(),
			Err(_) => return Ok((input.slice_from(start).trim(), false)),
		};
		if matches!(token, Token::Delim('!')) {
			let text = input.slice_from(start);
			let important = input
				.try_parse(|i| -> Result<(), BasicParseError> {
					i.expect_ident_matching("important")?;
					i.expect_exhausted()
				})
				.is_ok();
			if important {
				return Ok((text.strip_suffix('!').unwrap_or(text).trim(), true));
			}
			return reject!("error.unexpected_in_value");
		}
	}
}

/// Appends the declarations for `name: raw` onto `out` (expanding shorthands
/// unless they contain `var()`).
fn declarations_into<'i>(
	name: CowRcStr<'i>,
	raw: &'i str,
	important: bool,
	out: &mut Vec<Declaration>,
) -> ResultAt<'i, ()> {
	if name.starts_with("--") {
		out.push(Declaration {
			property: Property::Custom,
			value: DeclValue::Custom { name: name.to_string().into(), value: raw.into() },
			important,
		});
		return Ok(());
	}
	if crate::eq_ignore_ascii_case_in(&name, IGNORED_PROPERTIES) {
		return Ok(());
	}
	let Some(property) = Property::from_name(&name) else {
		return reject!("error.unknown_property", name = name);
	};
	if name.eq_ignore_ascii_case("-webkit-mask-composite") {
		let translated = translate_webkit_mask_composite(raw);
		return declaration_value_into(property, &translated, important, out)
			.map_err(|error| error.into::<GrammarError>().into());
	}
	declaration_value_into(property, raw, important, out)
}

fn declaration_value_into<'i>(
	property: Property,
	raw: &'i str,
	important: bool,
	out: &mut Vec<Declaration>,
) -> ResultAt<'i, ()> {
	if contains_deferred_function(raw) {
		out.push(Declaration { property, value: DeclValue::Unresolved(raw.into()), important });
		return Ok(());
	}
	parsed_declaration_value_into(property, raw, important, out)
}

fn parsed_declaration_value_into<'i>(
	property: Property,
	raw: &'i str,
	important: bool,
	out: &mut Vec<Declaration>,
) -> ResultAt<'i, ()> {
	let mut input = Parser::new(raw);
	if property.is_shorthand() {
		let mark = out.len();
		out.reserve(property.longhands().len());
		let res = shorthand_value_into(property, &mut input, |p, v| {
			out.push(Declaration { property: p, value: DeclValue::Value(v), important });
		});
		if res.is_err() {
			out.truncate(mark);
		}
		res
	} else {
		let value = longhand_value(property, &mut input)?;
		out.push(Declaration { property, value: DeclValue::Value(value), important });
		Ok(())
	}
}

/// Whether a value contains a `var()` reference at any nesting depth.
#[must_use]
pub fn contains_var(raw: &str) -> bool {
	has_function_bytes(raw, b"var(") && contains_function(raw, "var")
}

/// Whether a value contains a `light-dark()` at any nesting depth (resolved
/// per element, like `var()`).
#[must_use]
pub fn contains_light_dark(raw: &str) -> bool {
	(has_function_bytes(raw, b"light-dark(") || raw.as_bytes().contains(&b'\\'))
		&& contains_function(raw, "light-dark")
}

fn has_function_bytes(raw: &str, spelling: &[u8]) -> bool {
	raw.as_bytes()
		.windows(spelling.len())
		.any(|bytes| bytes.eq_ignore_ascii_case(spelling))
}

fn contains_deferred_function(raw: &str) -> bool {
	contains_var(raw)
		|| contains_light_dark(raw)
		// Declarations historically defer even escaped function names, which
		// the tokenizer decodes but the substitution scanner cannot expand.
		|| raw.as_bytes().contains(&b'\\') && contains_function(raw, "var")
}

/// Whether a value calls function `name` at any nesting depth.
fn contains_function(raw: &str, name: &str) -> bool {
	let mut input = Parser::new(raw);
	tokens_contain(&mut input, name)
}

/// Token walk for [`contains_function`]. Consumes the whole input so nested
/// blocks parse to exhaustion.
fn tokens_contain(input: &mut Parser<'_>, name: &str) -> bool {
	let mut found = false;
	while let Ok(token) = input.next_including_whitespace_and_comments() {
		match token {
			Token::Function(called) if called.eq_ignore_ascii_case(name) => found = true,
			Token::Function(_)
			| Token::ParenthesisBlock
			| Token::SquareBracketBlock
			| Token::CurlyBracketBlock => {
				found |= input
					.parse_nested_block(|i| Ok::<bool, CssError<()>>(tokens_contain(i, name)))
					.unwrap_or(false);
			},
			_ => {},
		}
	}
	found
}

// ---------------------------------------------------------------------------
// light-dark() resolution
// ---------------------------------------------------------------------------

/// Replaces every `light-dark(<light>, <dark>)` in `text` by the branch for
/// `scheme`.
///
/// Nested calls resolve innermost first. Borrows from `text` when nothing is
/// picked or the whole value is one call (a token's `light-dark(#a,#b)`), so
/// painters re-reading tokens each frame allocate nothing. A call without
/// exactly two arguments stays as written (the value then fails to parse).
#[must_use]
pub fn pick_light_dark(text: &str, scheme: Scheme) -> Cow<'_, str> {
	let bytes = text.as_bytes();
	let mut out: Option<String> = None;
	let mut copied = 0;
	let mut i = 0;
	while i < bytes.len() {
		match bytes[i] {
			b'"' | b'\'' => i = skip_string(bytes, i),
			b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_comment(bytes, i),
			_ if function_at(bytes, i, b"light-dark(") => {
				let open = i + "light-dark(".len();
				let Some(close) = closing_paren(bytes, open) else {
					break;
				};
				let (light, dark) = split_fallback(&text[open..close]);
				let dark = dark.map(split_fallback);
				let branch = match (scheme, dark) {
					(_, None | Some((_, Some(_)))) => {
						i = open;
						continue;
					},
					(Scheme::Light, Some(_)) => light,
					(Scheme::Dark, Some((dark, None))) => dark,
				};
				let branch = branch.trim();
				let picked = pick_light_dark(branch, scheme);
				if out.is_none() && text[..i].trim().is_empty() && text[close + 1..].trim().is_empty() {
					// The whole value is this one call: its branch, still borrowed.
					return picked;
				}
				let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
				out.push_str(&text[copied..i]);
				out.push_str(&picked);
				i = close + 1;
				copied = i;
			},
			_ => i += 1,
		}
	}
	match out {
		Some(mut out) => {
			out.push_str(&text[copied..]);
			Cow::Owned(out)
		},
		None => Cow::Borrowed(text),
	}
}

/// Whether the function call `name` (including its `(`) starts at byte `i`.
fn function_at(bytes: &[u8], i: usize, name: &[u8]) -> bool {
	bytes.len() >= i + name.len()
		&& bytes[i..i + name.len()].eq_ignore_ascii_case(name)
		&& (i == 0 || !is_ident_byte(bytes[i - 1]))
}

// ---------------------------------------------------------------------------
// var() substitution
// ---------------------------------------------------------------------------

/// Replaces every `var(--name[, fallback])` in `raw`.
///
/// Nested references inside fallbacks and inside looked-up values are
/// substituted too. Returns `None` when a variable is missing or cannot be
/// substituted itself and has no fallback, on reference cycles, or when the
/// result grows out of all proportion ([`MAX_VAR_BYTES`]). `lookup` may lend
/// its values (`Option<&str>`): they are copied into the one result string.
#[must_use]
pub fn substitute_vars<S: AsRef<str>>(
	raw: &str,
	lookup: &dyn Fn(&str) -> Option<S>,
) -> Option<String> {
	let mut out = String::with_capacity(raw.len());
	substitute_depth(raw, lookup, 0, &mut { MAX_VAR_BYTES }, &mut out)?;
	Some(out)
}

/// Calls `f` with the name (`--x`) of every `var()` reference in `raw`,
/// references in fallbacks included; strings and comments are skipped. Names
/// are those [`substitute_vars`] looks up, escapes as written.
pub fn for_each_var(raw: &str, mut f: impl FnMut(&str)) {
	let bytes = raw.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		match bytes[i] {
			b'"' | b'\'' => i = skip_string(bytes, i),
			b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_comment(bytes, i),
			_ if var_at(bytes, i) => {
				let start = i + 4;
				let mut j = start;
				while j < bytes.len() {
					match bytes[j] {
						b'/' if bytes.get(j + 1) == Some(&b'*') => j = skip_comment(bytes, j),
						b',' | b'(' | b')' | b'"' | b'\'' => break,
						_ => j += 1,
					}
				}
				f(raw[start..j].trim());
				i = j;
			},
			_ => i += 1,
		}
	}
}

/// Whether a byte can continue an identifier.
pub const fn is_ident_byte(b: u8) -> bool {
	b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b >= 0x80
}

/// Whether `var(` starts at byte `i`.
fn var_at(bytes: &[u8], i: usize) -> bool {
	function_at(bytes, i, b"var(")
}

/// Index just past the end of the quoted string starting at `i`.
pub const fn skip_string(bytes: &[u8], i: usize) -> usize {
	let quote = bytes[i];
	let mut j = i + 1;
	while j < bytes.len() {
		match bytes[j] {
			b'\\' => j += 2,
			b if b == quote => return j + 1,
			_ => j += 1,
		}
	}
	bytes.len()
}

/// Index just past the end of the comment starting at `i`.
pub const fn skip_comment(bytes: &[u8], i: usize) -> usize {
	let mut j = i + 2;
	while j + 1 < bytes.len() {
		if bytes[j] == b'*' && bytes[j + 1] == b'/' {
			return j + 2;
		}
		j += 1;
	}
	bytes.len()
}

/// Finds the `)` closing the block whose contents start at `from`.
fn closing_paren(bytes: &[u8], from: usize) -> Option<usize> {
	let mut depth = 1_u32;
	let mut j = from;
	while j < bytes.len() {
		match bytes[j] {
			b'"' | b'\'' => {
				j = skip_string(bytes, j);
				continue;
			},
			b'/' if bytes.get(j + 1) == Some(&b'*') => {
				j = skip_comment(bytes, j);
				continue;
			},
			b'(' => depth += 1,
			b')' => {
				depth -= 1;
				if depth == 0 {
					return Some(j);
				}
			},
			_ => {},
		}
		j += 1;
	}
	None
}

/// Splits `var()` arguments at the first top-level comma.
fn split_fallback(args: &str) -> (&str, Option<&str>) {
	let bytes = args.as_bytes();
	let mut depth = 0_u32;
	let mut j = 0;
	while j < bytes.len() {
		match bytes[j] {
			b'"' | b'\'' => {
				j = skip_string(bytes, j);
				continue;
			},
			b'/' if bytes.get(j + 1) == Some(&b'*') => {
				j = skip_comment(bytes, j);
				continue;
			},
			b'(' | b'[' | b'{' => depth += 1,
			b')' | b']' | b'}' => depth = depth.saturating_sub(1),
			b',' if depth == 0 => return (&args[..j], Some(&args[j + 1..])),
			_ => {},
		}
		j += 1;
	}
	(args, None)
}

/// Recursive worker for [`substitute_vars`]: appends `raw` substituted to
/// `out`, taking the bytes it reads from `budget`. Going past either limit
/// uses the budget up, so no fallback is tried after it.
fn substitute_depth<S: AsRef<str>>(
	raw: &str,
	lookup: &dyn Fn(&str) -> Option<S>,
	depth: u32,
	budget: &mut usize,
	out: &mut String,
) -> Option<()> {
	// An empty value costs a byte too: reading it takes time all the same.
	let cost = raw.len() + 1;
	if depth > MAX_VAR_DEPTH || cost > *budget {
		*budget = 0;
		return None;
	}
	*budget -= cost;
	let bytes = raw.as_bytes();
	let mut copied = 0;
	let mut i = 0;
	while i < bytes.len() {
		match bytes[i] {
			b'"' | b'\'' => i = skip_string(bytes, i),
			b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_comment(bytes, i),
			_ if var_at(bytes, i) => {
				out.push_str(&raw[copied..i]);
				let close = closing_paren(bytes, i + 4)?;
				let (name, fallback) = split_fallback(&raw[i + 4..close]);
				let len = out.len();
				let value = lookup(name.trim())
					.and_then(|value| substitute_depth(value.as_ref(), lookup, depth + 1, budget, out));
				if value.is_none() {
					out.truncate(len);
					substitute_depth(fallback?.trim(), lookup, depth + 1, budget, out)?;
				}
				i = close + 1;
				copied = i;
			},
			_ => i += 1,
		}
	}
	out.push_str(&raw[copied..]);
	Some(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn variable_detection_distinguishes_functions_from_lookalikes() {
		assert!(contains_var("calc(2 * VaR(--scale))"));
		assert!(!contains_var("calc(/* var(--scale) */ 2 * 3)"));
		assert!(!contains_var(r#"url("VaR(--file)")"#));
		assert!(!contains_var("not-VaR(--scale)"));
	}
}
