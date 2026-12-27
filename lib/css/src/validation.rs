//! Checks the grammar and substitutions that can be resolved within one
//! stylesheet. External custom properties belong to the live cascade.

use std::{
	cell::{Cell, RefCell},
	collections::{HashMap, HashSet},
};

use super::*;
use crate::{RuleCondition, selectors::PseudoClass, syntax::Extensions};

/// The most substitutions of one declaration checked: every combination of
/// its tokens' possible values up to this many.
const MAX_VARIANTS: usize = 256;

/// Validate registered syntax by name, never embedding a compiler-local id.
pub(super) fn linked_into<'i>(
	extensions: &Extensions,
	name: CowRcStr<'i>,
	raw: &'i str,
	important: bool,
	out: &mut Vec<Declaration>,
) -> ResultAt<'i, ()> {
	if contains_var(raw) {
		variable_syntax(&mut Parser::new(raw))?;
	}
	let mut buf = [0u8; 64];
	let owned;
	let lower = if let Some(s) = crate::ascii_lower(&name, &mut buf) {
		s
	} else {
		owned = name.to_ascii_lowercase();
		&owned
	};
	// A registered longhand, or one the runtime parses and drops: what it
	// holds is checked here (its grammar, what layout implements), once
	// substituted when it reads tokens.
	if extensions.property(lower).is_some() || IGNORED_PROPERTIES.contains(&lower) {
		let value = raw.trim();
		if !contains_var(value)
			&& !contains_light_dark(value)
			&& let Err(why) = check(extensions, lower, value)
		{
			return Err(CssError::custom(Cause::Message(why)));
		}
		// Kept as its text under its name, for `validate_sheet`.
		out.push(Declaration {
			property: Property::Custom,
			value: DeclValue::Custom { name: lower.into(), value: value.into() },
			important,
		});
		return Ok(());
	}
	let mark = out.len();
	match declarations_into(name.clone(), raw, important, out) {
		Ok(()) => {
			if let Some(why) = unsupported_decls(&out[mark..]) {
				out.truncate(mark);
				return Err(CssError::custom(Cause::Message(why)));
			}
			Ok(())
		},
		Err(err) => match with_functions(extensions, raw) {
			Some(probe) => {
				let mut probed = Vec::new();
				match declarations_into(name.clone(), &probe, important, &mut probed) {
					Ok(()) => {
						if let Some(why) = unsupported_decls(&probed) {
							return Err(CssError::custom(Cause::Message(why)));
						}
						out.push(Declaration {
							property: Property::from_name(lower).unwrap_or(Property::Custom),
							value: DeclValue::Unresolved(raw.trim().into()),
							important,
						});
						Ok(())
					},
					Err(_) => Err(err),
				}
			},
			None => Err(err),
		},
	}
}

/// Checks a substituted value `text` (no `var()`, no `light-dark()`) of
/// property `name`: its grammar, a registered longhand's declared syntax,
/// and what layout implements.
fn check(extensions: &Extensions, name: &str, text: &str) -> Result<(), String> {
	if let Some(extension) = extensions.property(name) {
		let mut input = Parser::new(text);
		return if extension.syntax.matches(text)
			|| input.parse_entirely(crate::properties::css_wide).is_ok()
		{
			Ok(())
		} else {
			Err(format!(
				"`{name}: {text}` does not match `{}`, its registered grammar",
				extension.syntax
			))
		};
	}
	let probe = with_functions(extensions, text);
	let mut decls = Vec::new();
	if declarations_into(name.into(), probe.as_deref().unwrap_or(text), false, &mut decls).is_err() {
		return Err(format!("invalid {name} value `{text}`"));
	}
	if decls
		.iter()
		.any(|d| matches!(d.value, DeclValue::Unresolved(_)))
	{
		return Err(format!("unresolvable var() or light-dark() in `{text}`"));
	}
	if let Some(why) = unsupported_decls(&decls) {
		return Err(why);
	}
	unsupported(name, text).map_or(Ok(()), Err)
}

fn unsupported_decls(decls: &[Declaration]) -> Option<String> {
	decls.iter().find_map(|d| match &d.value {
		DeclValue::Value(value) => unsupported_value(d.property, value),
		_ => None,
	})
}

/// Why layout cannot honor a typed value the parser accepts, if it cannot.
fn unsupported_value(property: Property, value: &Value) -> Option<String> {
	use crate::Keyword as K;
	let Value::Keyword(keyword) = value else {
		return None;
	};
	match (property.physical(K::HorizontalTb, K::Ltr), *keyword) {
		(
			Property::Width | Property::Height | Property::MinWidth | Property::MinHeight,
			K::Content,
		) => Some(format!(
			"`{}: content`: layout supports `content` only for `flex-basis`",
			property.name()
		)),
		(
			Property::AlignItems
			| Property::AlignSelf
			| Property::JustifyItems
			| Property::JustifySelf,
			K::Legacy | K::SpaceBetween | K::SpaceAround | K::SpaceEvenly,
		)
		| (Property::AlignItems | Property::JustifyItems, K::Auto) => Some(format!(
			"`{}: {}`: layout does not implement this self-alignment keyword",
			property.name(),
			keyword.name()
		)),
		(
			Property::AlignContent | Property::JustifyContent,
			K::Baseline | K::SelfStart | K::SelfEnd | K::Legacy | K::Auto,
		) => Some(format!(
			"`{}: {}`: layout does not implement this content-alignment keyword",
			property.name(),
			keyword.name()
		)),
		_ => None,
	}
}

/// Why layout cannot honor a value the parser accepts, if it cannot.
fn unsupported(name: &str, text: &str) -> Option<String> {
	match name {
		// Parsed for Chrome compatibility and dropped: `display: -webkit-box`
		// always lays out as its vertical, line-clamped form.
		"-webkit-box-orient" if !text.trim().eq_ignore_ascii_case("vertical") => Some(format!(
			"`-webkit-box-orient: {text}`: layout implements `display: -webkit-box` only as its \
			 vertical (line-clamp) form"
		)),
		_ => None,
	}
}

/// `raw` with every call of a function `extensions` register replaced by a
/// built-in value of its kind; `None` when it calls none.
fn with_functions(extensions: &Extensions, raw: &str) -> Option<String> {
	let bytes = raw.as_bytes();
	let mut out = String::new();
	let mut copied = 0;
	let mut i = 0;
	while i < bytes.len() {
		match bytes[i] {
			b'"' | b'\'' => i = skip_string(bytes, i),
			b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_comment(bytes, i),
			_ => {
				let call = extensions.functions.iter().find(|(name, _)| {
					function_at(bytes, i, name.as_bytes()) && bytes.get(i + name.len()) == Some(&b'(')
				});
				match call {
					Some((name, kind)) => {
						let close = closing_paren(bytes, i + name.len() + 1)?;
						out.push_str(&raw[copied..i]);
						out.push_str(kind.sample());
						i = close + 1;
						copied = i;
					},
					None => i += 1,
				}
			},
		}
	}
	(copied > 0).then(|| {
		out.push_str(&raw[copied..]);
		out
	})
}

pub(super) fn variable_syntax<'i>(input: &mut Parser<'i>) -> ResultAt<'i, ()> {
	while let Ok(token) = input.next_including_whitespace_and_comments().cloned() {
		match token {
			Token::Function(f) if f.eq_ignore_ascii_case("var") => {
				input.parse_nested_block(|i| {
					let n = i.expect_ident_cloned()?;
					if !n.starts_with("--") || n.len() <= 2 {
						return Err(CssError::custom(Cause::Literal(
							"var() requires a custom property name",
						)));
					}
					if !i.is_exhausted() {
						i.expect_comma()?;
						variable_syntax(i)?;
					}
					Ok(())
				})?;
			},
			Token::Function(_)
			| Token::ParenthesisBlock
			| Token::CurlyBracketBlock
			| Token::SquareBracketBlock => {
				input.parse_nested_block(variable_syntax)?;
			},
			_ => {},
		}
	}
	Ok(())
}

/// Names in a cycle among these simultaneous declarations (fallback edges
/// count too). Never synthesize cycles from mutually exclusive selector arms.
fn cyclic<'a>(definitions: &HashMap<&'a str, &'a str>) -> HashSet<&'a str> {
	let mut invalid = HashSet::new();
	for &name in definitions.keys() {
		let mut visited = HashSet::new();
		let mut stack = vec![name.to_owned()];
		while let Some(at) = stack.pop() {
			if !visited.insert(at.clone()) {
				continue;
			}
			if let Some(value) = definitions.get(at.as_str()) {
				for_each_var(value, |dep| {
					if dep == name {
						invalid.insert(name);
					}
					if definitions.contains_key(dep) {
						stack.push(dep.to_owned());
					}
				});
			}
		}
	}
	invalid
}

/// A group of simultaneous declarations: a style rule's or a keyframe's.
struct Group<'s> {
	line:         u32,
	column:       u32,
	declarations: &'s [Declaration],
	conditions:   &'s [RuleCondition],
	/// The roots of the innermost `@scope` around it.
	scope:        Option<&'s [Selector]>,
	/// Whether it styles exactly that scope's root (`:scope`) under no
	/// other condition: its custom properties reach every element in scope.
	scope_root:   bool,
	/// Its custom properties in a reference cycle (invalid at computed time).
	cyclic:       HashSet<&'s str>,
}

impl<'s> Group<'s> {
	fn rule(rule: &'s StyleRule) -> Self {
		let scope = rule.conditions.iter().rev().find_map(|c| match c {
			RuleCondition::Scope { roots, .. } => Some(roots.as_slice()),
			RuleCondition::Container(_) => None,
		});
		let only_scope = |s: &Selector| {
			s.pseudo_element.is_none()
				&& matches!(&s.parts[..], [(_, c)] if c.tag.is_none()
					&& c.id.is_none()
					&& c.classes.is_empty()
					&& c.attrs.is_empty()
					&& c.pseudo.as_slice() == [PseudoClass::Scope])
		};
		let scope_root = scope.is_some()
			&& rule.media.is_none()
			&& !rule.starting
			&& rule
				.conditions
				.iter()
				.all(|c| matches!(c, RuleCondition::Scope { .. }))
			&& rule.selectors.iter().all(only_scope);
		Self {
			line: rule.line,
			column: rule.column,
			declarations: &rule.declarations,
			conditions: &rule.conditions,
			scope,
			scope_root,
			cyclic: HashSet::new(),
		}
	}
}

/// External reads use their fallback if given, otherwise the cascade will
/// resolve them. A guaranteed-invalid local definition requires a fallback.
#[derive(Clone, Copy)]
enum Candidate<'a> {
	Text(&'a str),
	External,
	Invalid,
}

/// The sheet's definitions of each custom property (cyclic ones left out):
/// the group defining it and the value.
type Definitions<'g, 's> = HashMap<&'s str, Vec<(&'g Group<'s>, &'s str)>>;

/// Indexes `groups`' custom property definitions by name.
fn definitions<'g, 's>(groups: &'g [Group<'s>]) -> Definitions<'g, 's> {
	let mut out: Definitions<'g, 's> = HashMap::new();
	for g in groups {
		for d in g.declarations {
			if let DeclValue::Custom { name, value } = &d.value
				&& name.starts_with("--")
			{
				let entries = out.entry(name.as_str()).or_default();
				if !g.cyclic.contains(name.as_str()) {
					entries.push((g, value.as_str()));
				}
			}
		}
	}
	out
}

/// An unconditional definition on the reader's scope root shadows the
/// outer definitions. Only absent names may come from another sheet.
fn candidates<'s>(
	name: &str,
	reader: &Group<'_>,
	defined: &Definitions<'_, 's>,
) -> Vec<Candidate<'s>> {
	let Some(definitions) = defined.get(name) else {
		return vec![Candidate::External];
	};
	let shadowed = reader.scope.is_some()
		&& definitions
			.iter()
			.any(|(g, _)| g.scope_root && g.scope == reader.scope);
	let mut out = Vec::new();
	for &(group, raw) in definitions {
		if shadowed && group.scope != reader.scope {
			continue;
		}
		let value = raw.trim();
		if value.eq_ignore_ascii_case("initial") {
			out.push(Candidate::Invalid);
		} else if ["inherit", "unset", "revert", "revert-layer"]
			.iter()
			.any(|k| value.eq_ignore_ascii_case(k))
		{
			out.push(Candidate::External);
		} else {
			out.push(Candidate::Text(value));
		}
	}
	// Cycles are excluded when building the index. An empty entry had only
	// cyclic definitions, unlike a name that this sheet never defined.
	if out.is_empty() {
		out.push(Candidate::Invalid);
	}
	out
}

/// One substitution of a declaration's value.
struct Variant {
	/// The substituted text; `None` when a token is absent without a usable
	/// fallback.
	text:     Option<String>,
	/// A failed substitution depends on an input outside this sheet.
	external: bool,
	/// The tokens substituted and their values, for messages.
	picks:    Vec<(String, String)>,
}

/// Every substitution of `raw` (up to [`MAX_VARIANTS`]), each token taking
/// each of its possible values in turn.
fn variants<'s>(raw: &str, options: impl Fn(&str) -> Vec<Candidate<'s>>) -> Vec<Variant> {
	// Each token's values, looked up once: the ones definitions read too.
	let cache: RefCell<HashMap<String, Vec<Candidate<'s>>>> = RefCell::new(HashMap::new());
	let mut out = Vec::new();
	let mut choices: Vec<usize> = Vec::new();
	while out.len() < MAX_VARIANTS {
		let counts = RefCell::new(Vec::new());
		let external = Cell::new(false);
		let picks = RefCell::new(Vec::new());
		let text = substitute_vars(raw, &|name: &str| {
			let at = counts.borrow().len();
			let pick = choices.get(at).copied().unwrap_or(0);
			let candidate = {
				let mut cache = cache.borrow_mut();
				let options = cache
					.entry(name.to_owned())
					.or_insert_with(|| options(name));
				counts.borrow_mut().push(options.len().max(1));
				options.get(pick).copied()
			};
			match candidate {
				Some(Candidate::Text(text)) => {
					picks.borrow_mut().push((name.to_owned(), text.to_owned()));
					Some(text)
				},
				other => {
					external.set(matches!(other, Some(Candidate::External)));
					None
				},
			}
		});
		out.push(Variant { text, external: external.get(), picks: picks.into_inner() });
		// The next combination, odometer-style; later reads may differ once
		// an earlier one changes, so they restart from their first value.
		let counts = counts.into_inner();
		choices.resize(counts.len(), 0);
		loop {
			let Some(last) = choices.len().checked_sub(1) else {
				return out;
			};
			choices[last] += 1;
			if choices[last] < counts[last] {
				break;
			}
			choices.pop();
		}
	}
	out
}

/// Check a compiled sheet's syntax, local variables, fallbacks and both
/// color schemes. Variables supplied by other sheets or Rust are resolved
/// at computed-value time, not guessed from a global list.
#[must_use]
pub fn validate_sheet(src: &str, file: &str, extensions: &Extensions) -> Vec<ParseError> {
	link_sheet(src, file, extensions).err().unwrap_or_default()
}

/// The validated tree for the stylesheet compiler. Extension longhands are
/// still named, not numbered: only the target process owns their registry.
///
/// # Errors
/// Returns all diagnostics from [`validate_sheet`] in source order.
pub fn link_sheet(
	src: &str,
	file: &str,
	extensions: &Extensions,
) -> Result<Stylesheet, Vec<ParseError>> {
	if let Err((pos, message)) = balanced(src) {
		let before = &src[..pos];
		return Err(vec![ParseError {
			file:    file.into(),
			line:    1 + before.bytes().filter(|&b| b == b'\n').count() as u32,
			column:  1
				+ before
					.rsplit('\n')
					.next()
					.unwrap_or_default()
					.chars()
					.count() as u32,
			message: message.into(),
		}]);
	}
	let (sheet, mut errors) = parse_sheet::<CssList<Declaration>>(src, file, Some(extensions));
	let mut groups: Vec<Group<'_>> = sheet.rules.iter().map(Group::rule).collect();
	groups.extend(sheet.keyframes.iter().flat_map(|k| {
		k.frames.iter().map(|f| Group {
			line:         1,
			column:       1,
			declarations: &f.declarations,
			conditions:   &[],
			scope:        None,
			scope_root:   false,
			cyclic:       HashSet::new(),
		})
	}));
	// A cyclic definition is not a provider, even for an inheriting rule
	// elsewhere. An independent non-cyclic definition can still supply it.
	for g in &mut groups {
		let definitions: HashMap<_, _> = g
			.declarations
			.iter()
			.filter_map(|d| match &d.value {
				DeclValue::Custom { name, value } if name.starts_with("--") => {
					Some((name.as_str(), value.as_str()))
				},
				_ => None,
			})
			.collect();
		g.cyclic = cyclic(&definitions);
	}
	let defined = definitions(&groups);
	let mut report = |g: &Group<'_>, message: String| {
		errors.push(ParseError { file: file.into(), line: g.line, column: g.column, message });
	};
	for g in &groups {
		let thresholds = g
			.conditions
			.iter()
			.flat_map(|condition| match condition {
				RuleCondition::Container(query) => query.bounds.as_slice(),
				RuleCondition::Scope { .. } => &[],
			})
			.filter_map(|(_, _, bound)| match bound {
				crate::SizeThreshold::Deferred(raw) => Some((None, raw.as_str())),
				crate::SizeThreshold::Px(_) => None,
			});
		let declarations = g.declarations.iter().filter_map(|d| match &d.value {
			DeclValue::Unresolved(raw) => Some((Some(d.property.name()), raw.as_str())),
			DeclValue::Custom { name, value } if !name.starts_with("--") => {
				Some((Some(name.as_str()), value.as_str()))
			},
			_ => None,
		});
		for (name, raw) in thresholds.chain(declarations) {
			let property = name.unwrap_or("@container");
			for variant in variants(raw, |name| candidates(name, g, &defined)) {
				let Some(value) = variant.text else {
					if variant.external {
						continue;
					}
					report(
						g,
						format!("`{property}: {raw}`: invalid local variable without a usable fallback"),
					);
					break;
				};
				let picks: String = variant
					.picks
					.iter()
					.map(|(n, v)| format!(" {n} = `{v}`"))
					.collect::<Vec<_>>()
					.join(",");
				let from = if picks.is_empty() {
					String::new()
				} else {
					format!(" (with{picks})")
				};
				let mut failed = None;
				for scheme in [Scheme::Light, Scheme::Dark] {
					let picked = pick_light_dark(&value, scheme);
					let result = if contains_light_dark(&picked) {
						Err(format!("unresolvable light-dark() in `{picked}`"))
					} else if name.is_none() {
						resolved_container_px(&picked).map(|_| ()).ok_or_else(|| {
							format!("`@container` requires an absolute length, got `{picked}`")
						})
					} else {
						check(extensions, property, &picked)
					};
					if let Err(why) = result {
						failed = Some(why);
						break;
					}
					if !contains_light_dark(&value) {
						break;
					}
				}
				if let Some(why) = failed {
					report(g, format!("{why}{from}"));
					break;
				}
			}
		}
	}
	if errors.is_empty() {
		Ok(sheet)
	} else {
		errors.sort_by_key(|e| (e.line, e.column));
		Err(errors)
	}
}

/// CSS's runtime recovery at EOF is useful for live edits, not for shipping
/// a truncated source. Strings, comments and escaped delimiters are inert.
fn balanced(s: &str) -> Result<(), (usize, &'static str)> {
	let bytes = s.as_bytes();
	let mut stack = Vec::new();
	let mut i = 0;
	while i < bytes.len() {
		match bytes[i] {
			b'\'' | b'"' => {
				let start = i;
				let quote = bytes[i];
				i += 1;
				loop {
					match bytes.get(i) {
						None | Some(b'\n' | b'\r') => return Err((start, "unterminated CSS string")),
						Some(b'\\') => i += 2,
						Some(&c) if c == quote => {
							i += 1;
							break;
						},
						_ => i += 1,
					}
				}
				continue;
			},
			b'/' if bytes.get(i + 1) == Some(&b'*') => {
				let Some(end) = s[i + 2..].find("*/") else {
					return Err((i, "unterminated CSS comment"));
				};
				i += end + 4;
				continue;
			},
			b'\\' => i += 1,
			b'(' => stack.push((b')', i)),
			b'[' => stack.push((b']', i)),
			b'{' => stack.push((b'}', i)),
			c @ (b')' | b']' | b'}') if stack.pop().map(|(expected, _)| expected) != Some(c) => {
				return Err((i, "unmatched CSS delimiter"));
			},
			_ => {},
		}
		i += 1;
	}
	stack
		.last()
		.map_or(Ok(()), |&(_, at)| Err((at, "unclosed CSS block")))
}

#[cfg(test)]
mod tests {
	use super::{Extensions, validate_sheet};

	fn errors(src: &str, extensions: &Extensions) -> Vec<String> {
		validate_sheet(src, "test.css", extensions)
			.into_iter()
			.map(|e| e.message)
			.collect()
	}

	#[test]
	fn sheet_link_checks_grammar_and_token_fallbacks() {
		let none = Extensions::default();
		for src in [
			".x {color:red",
			".x{colour:red}",
			".x{width:var(wrong,2px)}",
			".x{--rec:var(--rec)} .y{width:var(--rec)}",
			".x{width:tomato}",
			".x{width:var(--missing-width,red)}",
			".x{width:light-dark(2px,red)}",
			".x{--a:var(--b);--b:var(--a); width:var(--a)}",
		] {
			assert!(!errors(src, &none).is_empty(), "{src}");
		}
		for src in [
			".x { width:var(--from-another-sheet) }",
			".x { --a:var(--b); --b:var(--a); width:var(--a,var(--from-rust)); \
			 color:var(--absent,red) }",
			".x { width:var(--external, var(--nested, 3px)) }",
		] {
			assert!(errors(src, &none).is_empty(), "{src}");
		}
	}

	#[test]
	fn container_bounds_check_local_length_arithmetic() {
		let css = "@container pane (calc(var(--cell) * 2 + 1px) <= width < var(--max, 90px)) { \
		           .leaf { opacity: .5 } }";
		let none = Extensions::default();
		assert!(errors(css, &none).is_empty());
		assert!(errors(&format!(":root{{--cell:3px}}{css}"), &none).is_empty());
		assert!(!errors(&format!(":root{{--cell:3}}{css}"), &none).is_empty());
	}

	#[test]
	fn substituted_values_parse_as_the_reading_property() {
		let none = Extensions::default();
		assert!(errors(".a{--w:4px} .b{--w:50%} .c{width:var(--w)}", &none).is_empty());
		assert!(!errors(".a{--w:4px} .b{--w:red} .c{width:var(--w)}", &none).is_empty());
		assert!(!errors(".x{--w:light-dark(4px,red)} .y{width:var(--w)}", &none).is_empty());
		assert!(!errors(".x{--w:initial; width:var(--w)}", &none).is_empty());
		assert!(!errors(".x{width:var(--ext,var(--nested,red))}", &none).is_empty());
	}

	#[test]
	fn a_scope_root_definition_shadows_outer_definitions() {
		let none = Extensions::default();
		let src = ":root { --size: red } @scope (.card) { :scope { --size: 4px } .title { width: \
		           var(--size) } }";
		assert!(errors(src, &none).is_empty());
		assert!(!errors(&format!("{src} .other {{ width: var(--size) }}"), &none).is_empty());
	}

	#[test]
	fn tokens_inside_nested_layers_are_definitions_like_any_other() {
		let none = Extensions::default();
		let src = "@layer base, app; @layer app { @layer chrome { .x { --pad: 6px } } } @layer base \
		           { .y { padding: var(--pad) } }";
		assert!(errors(src, &none).is_empty(), "{:?}", errors(src, &none));
		let bad = "@layer app { @layer chrome { .x { --pad: red } } } .y { padding: var(--pad) }";
		assert!(!errors(bad, &none).is_empty());
	}

	#[test]
	fn values_layout_does_not_implement_are_rejected() {
		let none = Extensions::default();
		assert!(errors(".x{display:-webkit-box;-webkit-box-orient:vertical}", &none).is_empty());
		assert!(
			errors(
				".x{display:grid;grid-template-columns:repeat(auto-fill,minmax(100px,1fr));\
				 grid-template-rows:repeat(auto-fit,80px);flex-basis:content;justify-content:safe \
				 center}",
				&none
			)
			.is_empty()
		);
		let horizontal = errors(".x{-webkit-box-orient:horizontal}", &none);
		assert!(horizontal.iter().any(|m| m.contains("vertical")), "{horizontal:?}");

		assert!(
			!errors(".x{--orient:horizontal;-webkit-box-orient:var(--orient)}", &none).is_empty()
		);
		for bad in [
			".x{width:content}",
			".x{inline-size:content}",
			".x{min-width:content}",
			".x{align-items:legacy}",
			".x{align-items:space-between}",
			".x{justify-items:auto}",
			".x{place-items:legacy}",
			".x{align-content:baseline}",
			".x{justify-content:self-start}",
			".x{place-content:auto}",
			".x{--k:content;width:var(--k)}",
			".x{--k:legacy;align-items:var(--k)}",
			r".x{width:v\61 r(--missing)}",
		] {
			assert!(!errors(bad, &none).is_empty(), "{bad}");
		}
	}

	#[test]
	fn extension_grammar_requires_the_plugin() {
		let mut effects = Extensions::default();
		effects.effects();
		let none = Extensions::default();
		for src in [
			".x{-stencil-progress:0.5}",
			".x{-stencil-shape:shape-union(12px, round-rect(0 0 1px 1px))}",
			".x{background:color-field(1), linear-gradient(red, blue)}",
			".x{filter:ripple(1) blur(2px)}",
			".x{-stencil-progress:var(--p)}",
		] {
			assert!(errors(src, &effects).is_empty(), "{src}: {:?}", errors(src, &effects));
			// Without the provider the names are unknown.
			assert!(!errors(src, &none).is_empty(), "{src}");
		}
		assert!(errors(".x{-stencil-progress:inherit}", &effects).is_empty());
		// The declared grammar holds, also once substituted.
		assert!(!errors(".x{-stencil-progress:red}", &effects).is_empty());
		assert!(!errors(".x{--q:red} .y{-stencil-progress:var(--q)}", &effects).is_empty());
		// A function stands for its kind: an image is no color.
		assert!(!errors(".x{color:color-field(1)}", &effects).is_empty());
	}
}
