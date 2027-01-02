//! Stylesheet, inline-style and value entry points on top of our CSS Syntax
//! Level 3 rule and declaration parsers, plus `var()` substitution.

use std::{borrow::Cow, fmt, ops::Range};

use smallvec::SmallVec;

use crate::{
	CssList, CssText, DeclValue, Declaration, Deferred, FontFace, Keyframe, Keyframes, MediaQuery,
	ParseError, Scheme, StyleRule, Stylesheet,
	diagnostic::{Cause, GrammarError, ResultAt, Text, reject, unexpected},
	parser::{
		BasicParseError, CowStr, Delimiter, ParseError as CssError, Parser, RawDeclValue,
		SourceLocation, Token,
		token::{STOP_CURLY_CLOSE, STOP_SEMICOLON},
	},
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
pub fn parse_comma_small<'i, T, const N: usize>(
	input: &mut Parser<'i>,
	mut parse: impl FnMut(&mut Parser<'i>) -> ResultAt<'i, T>,
) -> ResultAt<'i, SmallVec<[T; N]>> {
	let mut values = SmallVec::new();
	loop {
		input.skip_whitespace();
		values.push(input.parse_until_before(Delimiter::COMMA, &mut parse)?);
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
	parse_sheet_iterative(&mut input, &mut ctx, &mut sheet);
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
		.parse_until_after(Delimiter::SEMICOLON, raw_value)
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
	/// Adds the declaration `name: val` spanning `span` of the source from
	/// 0-based line `line`, with the extension grammar of the providers it is
	/// `link`ed to.
	fn add<'i>(
		&mut self,
		link: Option<&Extensions>,
		name: CowStr<'i>,
		val: RawDeclValue<'i>,
		span: Range<usize>,
		line: u32,
	) -> ResultAt<'i, ()>;

	/// Whether [`Self::add`] needs the caller to compute `line`.
	fn needs_line(&self) -> bool;

	/// Whether it holds no declaration (its rule files nothing).
	fn is_empty(&self) -> bool;
}

impl Run for CssList<Declaration> {
	fn add<'i>(
		&mut self,
		link: Option<&Extensions>,
		name: CowStr<'i>,
		val: RawDeclValue<'i>,
		_: Range<usize>,
		_: u32,
	) -> ResultAt<'i, ()> {
		let out = self.to_mut();
		match link {
			Some(providers) => validation::linked_into(providers, name, val.raw, val.important, out),
			None => {
				declarations_into_hinted(name, val.raw, val.important, val.has_paren_or_escape, out)
			},
		}
	}

	#[inline]
	fn needs_line(&self) -> bool {
		false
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
		name: CowStr<'i>,
		val: RawDeclValue<'i>,
		span: Range<usize>,
		line: u32,
	) -> ResultAt<'i, ()> {
		if val.has_curly_block
			&& !name.starts_with("--")
			&& !crate::eq_ignore_ascii_case_in(&name, IGNORED_PROPERTIES)
		{
			if Property::from_name(&name).is_none() {
				return reject!("error.unknown_property", name = name);
			}
			if !val.has_paren_or_escape || !contains_deferred_function(val.raw) {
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

	#[inline]
	fn needs_line(&self) -> bool {
		self.is_empty()
	}

	fn is_empty(&self) -> bool {
		self.start == self.end
	}
}

/// Parsed at-rule preludes.
enum AtPrelude {
	/// `@media <query>`.
	Media(MediaQuery),
	/// `@layer` with its (dotted) names: one or none before a block, a list
	/// in a statement.
	Layer(Vec<Vec<String>>),
	/// `@scope` / `@container`.
	Condition(crate::RuleCondition),
	/// `@starting-style`.
	Starting,
	/// `@font-face`.
	FontFace,
	/// `@keyframes <name>`.
	Keyframes(String),
}

/// Active `{ … }` scope on the iterative stylesheet stack.
enum Frame<D: 'static> {
	/// Root stylesheet or an `@media` / `@layer` / `@scope` / `@container` /
	/// `@starting-style` block outside any style rule.
	Top {
		media:          Option<MediaQuery>,
		layer:          Option<usize>,
		apply:          Option<(usize, AtPrelude)>,
		close_at_curly: bool,
	},
	/// Style rule body (or an at-rule block nested inside a style rule).
	Style {
		selectors: Vec<Selector>,
		media:     Option<MediaQuery>,
		layer:     Option<usize>,
		run:       D,
		at:        Option<SourceLocation>,
		apply:     Option<(usize, AtPrelude)>,
	},
}

/// Emits a non-empty declaration run onto `sheet.rules`.
fn emit_rule<D: Run>(
	sheet: &mut Stylesheet<D>,
	selectors: Vec<Selector>,
	media: Option<MediaQuery>,
	layer: Option<usize>,
	run: D,
	at: Option<SourceLocation>,
) {
	if !run.is_empty() {
		let at = at.expect("a run of declarations has a position");
		sheet.rules.push(StyleRule {
			selectors: selectors.into(),
			declarations: run,
			media,
			layer,
			conditions: CssList::new(),
			starting: false,
			line: Ctx::line(at),
			column: at.column,
		});
	}
}

/// Parses a top-level or nested `@`-rule prelude.
fn parse_at_prelude<'i>(
	in_style: bool,
	name: CowStr<'i>,
	input: &mut Parser<'i>,
) -> ResultAt<'i, AtPrelude> {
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
		Some("font-face") if !in_style => Ok(AtPrelude::FontFace),
		Some("keyframes" | "-webkit-keyframes") if !in_style => match input.next_owned()? {
			Token::Ident(n) | Token::QuotedString(n) => Ok(AtPrelude::Keyframes(n.into_owned())),
			t => unexpected(t),
		},
		_ if in_style => {
			reject!("error.cannot_nest_inside_a_style_rule", other = Text::Lowercase(name))
		},
		_ => reject!("error.unsupported_at_rule", other = Text::Lowercase(name)),
	}
}

/// Iterative stylesheet parser using an explicit inline frame stack (zero Rust
/// call-stack recursion across arbitrarily nested rules and `@`-blocks).
fn parse_sheet_iterative<D: Run>(
	input: &mut Parser<'_>,
	ctx: &mut Ctx<'_>,
	sheet: &mut Stylesheet<D>,
) {
	let mut stack: SmallVec<[Frame<D>; 8]> = SmallVec::new();
	stack.push(Frame::Top {
		media:          None,
		layer:          None,
		apply:          None,
		close_at_curly: false,
	});

	while let Some(frame) = stack.last_mut() {
		let (in_style, close_at_curly) = match frame {
			Frame::Top { close_at_curly, .. } => (false, *close_at_curly),
			Frame::Style { .. } => (true, true),
		};

		// 1. Skip leading separators and handle block close / EOF.
		let first_byte = if in_style {
			loop {
				input.skip_whitespace();
				match input.bytes().get(input.position().byte_index()).copied() {
					Some(b';') => input.advance_one(),
					Some(b'}') => {
						input.advance_one();
						if let Some(Frame::Style { selectors, media, layer, run, at, apply }) =
							stack.pop()
						{
							emit_rule(sheet, selectors, media, layer, run, at);
							if let Some((first, prelude)) = apply {
								prelude.apply(&mut sheet.rules[first..]);
							}
						}
						break None;
					},
					Some(b) => break Some(b),
					None => {
						if let Some(Frame::Style { selectors, media, layer, run, at, apply }) =
							stack.pop()
						{
							emit_rule(sheet, selectors, media, layer, run, at);
							if let Some((first, prelude)) = apply {
								prelude.apply(&mut sheet.rules[first..]);
							}
						}
						break None;
					},
				}
			}
		} else {
			loop {
				input.skip_whitespace();
				let pos = input.position().byte_index();
				match input.bytes().get(pos).copied() {
					Some(b'<') if input.bytes().get(pos..pos + 4) == Some(b"<!--") => {
						input.advance_by(4);
					},
					Some(b'-') if input.bytes().get(pos..pos + 3) == Some(b"-->") => {
						input.advance_by(3);
					},
					Some(b'}') if close_at_curly => {
						input.advance_one();
						if let Some(Frame::Top { apply: Some((first, prelude)), .. }) = stack.pop() {
							prelude.apply(&mut sheet.rules[first..]);
						}
						break None;
					},
					Some(b) => break Some(b),
					None => {
						if let Some(Frame::Top { apply: Some((first, prelude)), .. }) = stack.pop() {
							prelude.apply(&mut sheet.rules[first..]);
						}
						break None;
					},
				}
			}
		};

		let Some(first_byte) = first_byte else {
			continue;
		};

		let close_delim = if close_at_curly {
			Delimiter::CLOSE_CURLY_BRACKET
		} else {
			Delimiter::NONE
		};
		let start = input.state();
		let start_pos = start.position();

		// 2. `@`-rule.
		if first_byte == b'@'
			&& let Some(name) = input.try_take_at_keyword()
		{
			let prelude = input.parse_until_before(
				Delimiter::CURLY_BRACKET_BLOCK | Delimiter::SEMICOLON | close_delim,
				|sub| parse_at_prelude(in_style, name, sub),
			);
			match input.bytes().get(input.position().byte_index()).copied() {
				Some(b'{') => match prelude {
					Err(err) => {
						input.open_curly_block();
						input.skip_open_block();
						let loc = input.source_location_at(start_pos);
						ctx.error(loc, &err, input.slice_from(start_pos));
					},
					Ok(AtPrelude::FontFace) => {
						input.open_curly_block();
						let res = input.parse_nested_block(|sub| parse_font_face_block(sub, ctx, sheet));
						if let Err(err) = res {
							let loc = input.source_location_at(start_pos);
							ctx.error(loc, &err, input.slice_from(start_pos));
						}
					},
					Ok(AtPrelude::Keyframes(kf_name)) => {
						input.open_curly_block();
						let res = input.parse_nested_block(|sub| {
							parse_keyframes_block(sub, kf_name, ctx, sheet);
							Ok::<(), CssError<Cause<'_>>>(())
						});
						if let Err(err) = res {
							let loc = input.source_location_at(start_pos);
							ctx.error(loc, &err, input.slice_from(start_pos));
						}
					},
					Ok(prelude) => {
						let (cur_media, cur_layer) = match stack.last().unwrap() {
							Frame::Top { media, layer, .. } | Frame::Style { media, layer, .. } => {
								(*media, *layer)
							},
						};
						let mut new_media = cur_media;
						let mut new_layer = cur_layer;
						let mut apply = None;
						let valid = match prelude {
							AtPrelude::Media(q) => {
								new_media = Some(cur_media.map_or(q, |outer| outer.and(q)));
								Ok(())
							},
							AtPrelude::Layer(names) => match names.as_slice() {
								[] => {
									new_layer = Some(sheet.anonymous_layer(cur_layer));
									Ok(())
								},
								[single] => {
									new_layer = Some(sheet.declare_layer(cur_layer, single));
									Ok(())
								},
								_ => reject!("error.an_layer_block_names_one_layer"),
							},
							cond @ (AtPrelude::Condition(_) | AtPrelude::Starting) => {
								apply = Some((sheet.rules.len(), cond));
								Ok(())
							},
							AtPrelude::FontFace | AtPrelude::Keyframes(_) => unreachable!(),
						};
						if let Err(err) = valid {
							input.open_curly_block();
							input.skip_open_block();
							let loc = input.source_location_at(start_pos);
							ctx.error(loc, &err, input.slice_from(start_pos));
							continue;
						}
						input.advance_one(); // enter `{`
						if in_style {
							let Some(Frame::Style { selectors, media, layer, run, at, .. }) =
								stack.last_mut()
							else {
								unreachable!()
							};
							let flushed_run = std::mem::take(run);
							let flushed_at = at.take();
							if !flushed_run.is_empty() {
								emit_rule(
									sheet,
									selectors.clone(),
									*media,
									*layer,
									flushed_run,
									flushed_at,
								);
							}
							let child_selectors = selectors.clone();
							if let Some((first, _)) = &mut apply {
								*first = sheet.rules.len();
							}
							stack.push(Frame::Style {
								selectors: child_selectors,
								media: new_media,
								layer: new_layer,
								run: D::default(),
								at: None,
								apply,
							});
						} else {
							stack.push(Frame::Top {
								media: new_media,
								layer: new_layer,
								apply,
								close_at_curly: true,
							});
						}
					},
				},
				next => {
					if next == Some(b';') {
						input.advance_one();
					}
					match prelude {
						Err(err) => {
							let loc = input.source_location_at(start_pos);
							ctx.error(loc, &err, input.slice_from(start_pos));
						},
						Ok(AtPrelude::Layer(names)) if !in_style && !names.is_empty() => {
							let cur_layer = match stack.last().unwrap() {
								Frame::Top { layer, .. } => *layer,
								Frame::Style { .. } => unreachable!(),
							};
							for layer_name in &names {
								sheet.declare_layer(cur_layer, layer_name);
							}
						},
						Ok(_) => {
							let loc = input.source_location_at(start_pos);
							ctx.error(
								loc,
								&CssError::<Cause<'_>>::Basic(BasicParseError::AtRuleInvalid),
								input.slice_from(start_pos),
							);
						},
					}
				},
			}
			continue;
		}

		// 3. Inside a style rule: try `property: value` declaration first.
		if in_style && let Some(name) = input.try_take_ident_before_colon() {
			let abort_on_bare_curly = name.as_bytes().first() != Some(&b'-')
				|| (!name.starts_with("--")
					&& !crate::eq_ignore_ascii_case_in(&name, IGNORED_PROPERTIES));
			match input
				.scan_raw_declaration_value(STOP_SEMICOLON | STOP_CURLY_CLOSE, abort_on_bare_curly)
			{
				Ok(val) if val.aborted_at_curly => {
					input.reset(&start);
					// Fall through to nested qualified rule below.
				},
				Ok(val) => {
					let span = start_pos.byte_index()..input.position().byte_index();
					let has_curly = val.has_curly_block;
					let Some(Frame::Style { run, at, .. }) = stack.last_mut() else {
						unreachable!()
					};
					let line = if at.is_none() || run.needs_line() {
						let loc = input.source_location_at(start_pos);
						at.get_or_insert(loc);
						loc.line
					} else {
						0
					};
					match run.add(ctx.link, name, val, span, line) {
						Ok(()) => {
							if input.bytes().get(input.position().byte_index()) == Some(&b';') {
								input.advance_one();
							}
							continue;
						},
						Err(_err) if has_curly => {
							input.reset(&start);
							// Fall through to nested qualified rule below.
						},
						Err(err) => {
							if input.bytes().get(input.position().byte_index()) == Some(&b';') {
								input.advance_one();
							}
							let loc = input.source_location_at(start_pos);
							ctx.error(loc, &err, input.slice_from(start_pos));
							continue;
						},
					}
				},
				Err(cause) => {
					if input.bytes().get(input.position().byte_index()) == Some(&b';') {
						input.advance_one();
					}
					let loc = input.source_location_at(start_pos);
					ctx.error(loc, &CssError::custom(cause), input.slice_from(start_pos));
					continue;
				},
			}
		}

		// 4. Qualified rule (`selector { … }`).
		let prelude =
			input.parse_until_before(Delimiter::CURLY_BRACKET_BLOCK | close_delim, |sub| match stack
				.last()
				.unwrap()
			{
				Frame::Top { .. } => selectors::selector_list(sub),
				Frame::Style { selectors, .. } => selectors::nested_selector_list(sub, selectors),
			});
		if input.bytes().get(input.position().byte_index()) == Some(&b'{') {
			match prelude {
				Err(err) => {
					input.open_curly_block();
					input.skip_open_block();
					let loc = input.source_location_at(start_pos);
					ctx.error(loc, &err, input.slice_from(start_pos));
				},
				Ok(child_selectors) => {
					let (media, layer) = match stack.last_mut().unwrap() {
						Frame::Top { media, layer, .. } => (*media, *layer),
						Frame::Style { selectors, media, layer, run, at, .. } => {
							let flushed_run = std::mem::take(run);
							let flushed_at = at.take();
							if !flushed_run.is_empty() {
								emit_rule(
									sheet,
									selectors.clone(),
									*media,
									*layer,
									flushed_run,
									flushed_at,
								);
							}
							(*media, *layer)
						},
					};
					let loc = input.source_location_at(start_pos);
					input.advance_one(); // enter `{`
					stack.push(Frame::Style {
						selectors: child_selectors,
						media,
						layer,
						run: D::default(),
						at: Some(loc),
						apply: None,
					});
				},
			}
		} else {
			let err = match prelude {
				Err(err) => err,
				Ok(_) => BasicParseError::EndOfInput.into(),
			};
			let loc = input.source_location_at(start_pos);
			ctx.error(loc, &err, input.slice_from(start_pos));
		}
	}
}

impl AtPrelude {
	fn apply<D>(self, rules: &mut [StyleRule<D>]) {
		match self {
			Self::Condition(c) => {
				for rule in rules {
					if rule.conditions.is_empty() {
						rule.conditions = CssList::from(vec![c.clone()]);
					} else {
						rule.conditions.insert(0, c.clone());
					}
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

/// Skips whitespace, comments, and empty `;` separators inside a declaration or
/// keyframe block, returning the next in-scope byte if any.
#[inline]
fn next_body_byte(input: &mut Parser<'_>) -> Option<u8> {
	loop {
		input.skip_whitespace();
		match input.peek_current_in_scope() {
			Some(b';') => input.advance_one(),
			other => return other,
		}
	}
}

/// Skips an invalid `@`-rule body (`;`, `{ … }`, or block end) after `@name`.
fn skip_invalid_at_rule(input: &mut Parser<'_>) {
	let _ = input.parse_until_before(
		Delimiter::CURLY_BRACKET_BLOCK | Delimiter::SEMICOLON,
		|sub| -> Result<(), CssError<()>> {
			while sub.next_owned().is_ok() {}
			Ok(())
		},
	);
	match input.peek_byte_in_scope() {
		Some(b'{') => {
			input.open_curly_block();
			input.skip_open_block();
		},
		Some(b';') => input.advance_one(),
		_ => {},
	}
}

/// Parses a `@keyframes` block body iteratively.
fn parse_keyframes_block<D>(
	input: &mut Parser<'_>,
	name: String,
	ctx: &mut Ctx<'_>,
	sheet: &mut Stylesheet<D>,
) {
	let mut frames = Vec::new();
	while let Some(first) = next_body_byte(input) {
		let start_pos = input.position();
		if first == b'@' && input.try_take_at_keyword().is_some() {
			skip_invalid_at_rule(input);
			let loc = input.source_location_at(start_pos);
			ctx.error(
				loc,
				&CssError::<Cause<'_>>::Basic(BasicParseError::AtRuleInvalid),
				input.slice_from(start_pos),
			);
			continue;
		}
		let offsets = input.parse_until_before(Delimiter::CURLY_BRACKET_BLOCK, |sub| {
			sub.parse_comma_separated(|i| match i.next_owned()? {
				Token::Ident(n) if n.eq_ignore_ascii_case("from") => Ok(0.0),
				Token::Ident(n) if n.eq_ignore_ascii_case("to") => Ok(1.0),
				Token::Percentage { unit_value, .. } if (0.0..=1.0).contains(&unit_value) => {
					Ok(unit_value)
				},
				t => unexpected(t),
			})
		});
		if input.peek_byte_in_scope() == Some(b'{') {
			input.open_curly_block();
			match offsets {
				Ok(offsets) => {
					let decls = input
						.parse_nested_block(|sub| Ok::<_, CssError<()>>(declaration_block(sub, ctx)))
						.unwrap_or_default();
					frames.push(Keyframe { offsets: offsets.into(), declarations: decls.into() });
				},
				Err(err) => {
					input.skip_open_block();
					let loc = input.source_location_at(start_pos);
					ctx.error(loc, &err, input.slice_from(start_pos));
				},
			}
		} else {
			let err = match offsets {
				Err(err) => err,
				Ok(_) => BasicParseError::EndOfInput.into(),
			};
			let loc = input.source_location_at(start_pos);
			ctx.error(loc, &err, input.slice_from(start_pos));
		}
	}
	sheet
		.keyframes
		.push(Keyframes { name: name.into(), frames: frames.into() });
}

/// Consumes the rest of a value.
fn skip_rest(input: &mut Parser<'_>) {
	while input.next_owned().is_ok() {}
}

/// Parses a `font-weight` descriptor (`normal`, `bold`, `<n>`, `<n> <n>`).
fn font_face_weight<'i>(input: &mut Parser<'i>) -> ResultAt<'i, (f32, f32)> {
	let one = |i: &mut Parser<'i>| -> ResultAt<'i, f32> {
		match i.next_owned()? {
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

/// Parses a `@font-face` block body iteratively.
fn parse_font_face_block<'i, D>(
	input: &mut Parser<'i>,
	ctx: &mut Ctx<'_>,
	sheet: &mut Stylesheet<D>,
) -> ResultAt<'i, ()> {
	let mut family: Option<CssText> = None;
	let mut src: Option<CssText> = None;
	let mut weight: Option<(f32, f32)> = None;

	while let Some(first) = next_body_byte(input) {
		let start_pos = input.position();
		if first == b'@' && input.try_take_at_keyword().is_some() {
			skip_invalid_at_rule(input);
			let loc = input.source_location_at(start_pos);
			ctx.error(
				loc,
				&CssError::<Cause<'_>>::Basic(BasicParseError::AtRuleInvalid),
				input.slice_from(start_pos),
			);
			continue;
		}
		if let Some(name) = input.try_take_ident_before_colon() {
			let res = input.parse_until_after(Delimiter::SEMICOLON, |sub| {
				let mut buf = [0u8; 64];
				match crate::ascii_lower(&name, &mut buf) {
					Some("font-family") => {
						let Some(values::FontFamily::Named(f)) =
							values::font_families(sub)?.into_iter().next()
						else {
							return reject!("error.font_face_font_family_must_be_a_family");
						};
						family = Some(f);
					},
					Some("src") => {
						src = Some(values::url(sub)?.into());
						skip_rest(sub);
					},
					Some("font-weight") => weight = Some(font_face_weight(sub)?),
					Some(
						"font-display"
						| "font-style"
						| "font-stretch"
						| "unicode-range"
						| "font-feature-settings",
					) => {
						skip_rest(sub);
					},
					_ => {
						return reject!(
							"error.unknown_font_face_descriptor",
							other = Text::Lowercase(name),
						);
					},
				}
				Ok(())
			});
			if let Err(err) = res {
				let loc = input.source_location_at(start_pos);
				ctx.error(loc, &err, input.slice_from(start_pos));
			}
		} else {
			let err = match input.next_owned() {
				Ok(tok) => {
					CssError::<Cause<'_>>::Basic(BasicParseError::UnexpectedToken(tok.kind_name()))
				},
				Err(e) => e.into(),
			};
			input.skip_to_after_semicolon(false);
			let loc = input.source_location_at(start_pos);
			ctx.error(loc, &err, input.slice_from(start_pos));
		}
	}

	let (Some(family), Some(src)) = (family, src) else {
		return reject!("error.font_face_needs_font_family_and_src");
	};
	sheet
		.font_faces
		.push(FontFace { family, src, weight: weight.unwrap_or((400.0, 400.0)) });
	Ok(())
}

/// Parses a `{ ... }` declaration list iteratively, reporting invalid
/// declarations.
fn declaration_block(input: &mut Parser<'_>, ctx: &mut Ctx<'_>) -> Vec<Declaration> {
	let mut out = Vec::new();
	while let Some(first) = next_body_byte(input) {
		let start_pos = input.position();
		if first == b'@' && input.try_take_at_keyword().is_some() {
			skip_invalid_at_rule(input);
			let loc = input.source_location_at(start_pos);
			ctx.error(
				loc,
				&CssError::<Cause<'_>>::Basic(BasicParseError::AtRuleInvalid),
				input.slice_from(start_pos),
			);
			continue;
		}
		if let Some(name) = input.try_take_ident_before_colon() {
			let res = match input.scan_raw_declaration_value(STOP_SEMICOLON, false) {
				Ok(val) => match ctx.link {
					Some(providers) => {
						validation::linked_into(providers, name, val.raw, val.important, &mut out)
					},
					None => declarations_into_hinted(
						name,
						val.raw,
						val.important,
						val.has_paren_or_escape,
						&mut out,
					),
				},
				Err(cause) => Err(CssError::custom(cause)),
			};
			if input.bytes().get(input.position().byte_index()) == Some(&b';') {
				input.advance_one();
			}
			if let Err(err) = res {
				let loc = input.source_location_at(start_pos);
				ctx.error(loc, &err, input.slice_from(start_pos));
			}
		} else {
			let err = match input.next_owned() {
				Ok(tok) => {
					CssError::<Cause<'_>>::Basic(BasicParseError::UnexpectedToken(tok.kind_name()))
				},
				Err(e) => e.into(),
			};
			input.skip_to_after_semicolon(false);
			let loc = input.source_location_at(start_pos);
			ctx.error(loc, &err, input.slice_from(start_pos));
		}
	}
	out
}

/// Takes the raw value text and strips a trailing `!important`.
fn raw_value<'i>(input: &mut Parser<'i>) -> ResultAt<'i, (&'i str, bool)> {
	let val = input
		.scan_raw_declaration_value(STOP_SEMICOLON, false)
		.map_err(CssError::custom)?;
	Ok((val.raw, val.important))
}

/// Appends the declarations for `name: raw` onto `out` (expanding shorthands
/// unless they contain `var()`).
fn declarations_into<'i>(
	name: CowStr<'i>,
	raw: &'i str,
	important: bool,
	out: &mut Vec<Declaration>,
) -> ResultAt<'i, ()> {
	declarations_into_hinted(name, raw, important, true, out)
}

/// Like [`declarations_into`], skipping the deferred-function scan when the
/// single-pass value scanner saw neither `(` nor `\`.
fn declarations_into_hinted<'i>(
	name: CowStr<'i>,
	raw: &'i str,
	important: bool,
	may_have_deferred_fn: bool,
	out: &mut Vec<Declaration>,
) -> ResultAt<'i, ()> {
	let first = name.as_bytes().first().copied();
	if first == Some(b'-') {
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
	}
	let Some(property) = Property::from_name(&name) else {
		return reject!("error.unknown_property", name = name);
	};
	if first == Some(b'-') && name.eq_ignore_ascii_case("-webkit-mask-composite") {
		let translated = translate_webkit_mask_composite(raw);
		return declaration_value_into(property, &translated, important, out)
			.map_err(|error| error.into::<GrammarError>().into());
	}
	if may_have_deferred_fn && contains_deferred_function(raw) {
		out.push(Declaration { property, value: DeclValue::Unresolved(raw.into()), important });
		return Ok(());
	}
	parsed_declaration_value_into(property, raw, important, out)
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
	let bytes = raw.as_bytes();
	if bytes.len() < 4 {
		return false;
	}
	if bytes[..4].eq_ignore_ascii_case(b"var(") {
		return true;
	}
	if !has_function_bytes(raw, b"var(") {
		return false;
	}
	if !bytes
		.iter()
		.any(|&b| matches!(b, b'"' | b'\'' | b'/' | b'\\'))
		&& !has_function_bytes(raw, b"url(")
		&& (0..=bytes.len() - 4).any(|i| function_at(bytes, i, b"var("))
	{
		return true;
	}
	contains_function(raw, "var")
}

/// Whether a value contains a `light-dark()` at any nesting depth (resolved
/// per element, like `var()`).
#[must_use]
pub fn contains_light_dark(raw: &str) -> bool {
	let bytes = raw.as_bytes();
	if bytes.len() >= LIGHT_DARK.len() && bytes[..LIGHT_DARK.len()].eq_ignore_ascii_case(LIGHT_DARK)
	{
		return true;
	}
	if !has_function_bytes(raw, LIGHT_DARK) && !bytes.contains(&b'\\') {
		return false;
	}
	if !bytes
		.iter()
		.any(|&b| matches!(b, b'"' | b'\'' | b'/' | b'\\'))
		&& !has_function_bytes(raw, b"url(")
		&& bytes.len() >= LIGHT_DARK.len()
		&& (0..=bytes.len() - LIGHT_DARK.len()).any(|i| function_at(bytes, i, LIGHT_DARK))
	{
		return true;
	}
	contains_function(raw, "light-dark")
}

#[inline]
fn has_function_bytes(raw: &str, spelling: &[u8]) -> bool {
	xutf::find_ignore_ascii_case::<xutf::Utf8>(raw.as_bytes(), spelling).is_some()
}

fn contains_deferred_function(raw: &str) -> bool {
	contains_var(raw)
		|| contains_light_dark(raw)
		// Declarations historically defer even escaped function names, which
		// the tokenizer decodes but the substitution scanner cannot expand.
		|| raw.as_bytes().contains(&b'\\') && contains_function(raw, "var")
}

/// Whether a value calls function `name` at any nesting depth (flat iterative
/// scan).
fn contains_function(raw: &str, name: &str) -> bool {
	let mut input = Parser::new(raw);
	while let Some(token) = input.next_raw_token() {
		if let Token::Function(called) = token
			&& called.eq_ignore_ascii_case(name)
		{
			return true;
		}
	}
	false
}

/// Token walk for `container_query`'s deferred `var()` check inside a nested
/// block.
fn tokens_contain(input: &mut Parser<'_>, name: &str) -> bool {
	let start = input.position();
	while input.next_including_whitespace_and_comments().is_ok() {}
	contains_function(input.slice_from(start), name)
}

// ---------------------------------------------------------------------------
// light-dark() resolution
// ---------------------------------------------------------------------------

const LIGHT_DARK: &[u8] = b"light-dark(";

/// An open call. Record the two ranges to omit in source order, so resolving
/// a parent never has to rescan or copy its children's text.
#[derive(Default)]
struct LightDark {
	/// Slot reserved at the function name, before any nested calls.
	cut:     usize,
	/// Nesting of other functions and blocks within this call.
	depth:   usize,
	/// The first top-level comma and the cut count there.
	comma:   Option<(usize, usize)>,
	extra:   bool,
	/// A nested call was skipped in the branch we expect to discard.
	skipped: bool,
}

impl LightDark {
	fn close(
		&self,
		text: &str,
		close: usize,
		scheme: Scheme,
		cuts: &mut SmallVec<[Range<usize>; 4]>,
	) {
		let Some((comma, before_dark)) = self.comma else {
			return;
		};
		if self.extra {
			return;
		}
		let start = cuts[self.cut].start;
		let (from, to) = match scheme {
			Scheme::Light => {
				// The closing cut replaces any cuts in the dark branch.
				cuts.truncate(before_dark);
				(start + LIGHT_DARK.len(), comma)
			},
			// The opening cut covers any cuts in the light branch.
			Scheme::Dark => (comma + 1, close),
		};
		let branch = text[from..to].trim_start();
		let first = to - branch.len();
		let last = first + branch.trim_end().len();
		if self.cut == 0
			&& text[..start].trim_end().is_empty()
			&& text[close + 1..].trim_start().is_empty()
		{
			cuts[0] = 0..first;
			cuts.push(last..text.len());
		} else {
			cuts[self.cut].end = first;
			cuts.push(last..close + 1);
		}
	}
}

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
	let mut calls = SmallVec::<[LightDark; 2]>::new();
	let mut cuts = SmallVec::<[Range<usize>; 4]>::new();
	let mut recover = false;
	let mut out = Cow::Borrowed("");
	let mut from = 0;
	let mut i = 0;
	while i < bytes.len() {
		match (bytes[i], calls.last_mut()) {
			(b'"' | b'\'', _) => {
				i = skip_string(bytes, i);
				continue;
			},
			(b'/', _) if bytes.get(i + 1) == Some(&b'*') => {
				i = skip_comment(bytes, i);
				continue;
			},
			// An escaped delimiter is part of an identifier.
			(b'\\', _) => {
				i += 2;
				continue;
			},
			(b'u' | b'U', _) if function_at(bytes, i, b"url(") => {
				// Brackets and escaped parentheses are data in an unquoted URL.
				let mut input = Parser::new(&text[i..]);
				if matches!(input.next(), Ok(Token::UnquotedUrl(_) | Token::BadUrl(_))) {
					i += input.position().byte_index();
					continue;
				}
			},
			(b'l' | b'L', parent) if function_at(bytes, i, LIGHT_DARK) => {
				if let Some(parent) = parent
					&& !recover
					&& parent.comma.is_some() != (scheme == Scheme::Dark)
				{
					// Just balance delimiters in the unselected branch, however
					// many calls it contains.
					parent.skipped = true;
					parent.depth += 1;
				} else {
					calls.push(LightDark { cut: cuts.len(), ..LightDark::default() });
					cuts.push(i..i);
				}
				i += LIGHT_DARK.len();
				continue;
			},
			(b'(' | b'[' | b'{', Some(call)) => call.depth += 1,
			(b',', Some(call)) if call.depth == 0 => {
				call.extra |= call.comma.replace((i, cuts.len())).is_some();
			},
			(b')', Some(call)) if call.depth == 0 => {
				if call.skipped && (call.extra || call.comma.is_none()) {
					// Wrong arity keeps all arguments. Revisit this outer
					// expression once, resolving calls in both branches.
					i = cuts[0].start;
					calls.clear();
					cuts.clear();
					recover = true;
					continue;
				}
				call.close(text, i, scheme, &mut cuts);
				calls.pop();
				// Only commit completed outer calls. Reuse the scratch space
				// for siblings and leave any unfinished call untouched.
				if calls.is_empty() {
					recover = false;
					for cut in cuts.drain(..) {
						if cut.is_empty() || cut.end <= from {
							continue;
						}
						if from < cut.start {
							out += &text[from..cut.start];
						}
						from = cut.end;
					}
				}
			},
			(b')' | b']' | b'}', Some(call)) => call.depth = call.depth.saturating_sub(1),
			_ => {},
		}
		i += 1;
	}
	out += &text[from..];
	out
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
