//! CSS value grammars used by themes and compile-time plugin validation.

use std::fmt;

use crate::{
	diagnostic::{Cause, ResultAt},
	parser::{ParseError as CssError, Parser, Token as CssToken},
	properties::{Property, longhand_value},
	values::{self, Length, Value},
};

/// A CSS Properties and Values grammar for theme tokens and native extensions
/// (`<length> | none`, `<color>+`, `*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValueSyntax {
	/// `*`: any value. Readers of it are typed by the cascade alone.
	Universal,
	/// One of these components.
	Alternatives(Vec<Component>),
}

/// One alternative of a [`ValueSyntax`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Component {
	/// What it matches once.
	pub term:     Term,
	/// How many times.
	pub repeated: Multiplier,
}

/// How a [`Component`] repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Multiplier {
	/// Once.
	One,
	/// `+`: one or more, space-separated.
	Space,
	/// `#`: one or more, comma-separated.
	Comma,
}

/// What a [`Component`] matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Term {
	/// A keyword, matched ASCII case-insensitively.
	Keyword(String),
	/// A data type.
	Type(DataType),
}

/// The data types in a CSS syntax.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataType {
	/// `<color>` (`currentcolor` included).
	Color,
	/// `<length>`.
	Length,
	/// `<length-percentage>`.
	LengthPercentage,
	/// `<percentage>`.
	Percentage,
	/// `<number>`.
	Number,
	/// `<integer>`.
	Integer,
	/// `<time>`.
	Time,
	/// `<angle>`.
	Angle,
	/// `<image>`: one `background-image` layer.
	Image,
	/// `<filter-value-list>`: a `filter` / `backdrop-filter` value but `none`.
	Filter,
	/// `<shadow>`: a `box-shadow` value but `none`, one or more shadows.
	Shadow,
	/// `<easing-function>`.
	Easing,
	/// `<font-family>`: a `font-family` list.
	FontFamily,
	/// `<transform-list>`.
	Transform,
	/// `<custom-ident>`.
	CustomIdent,
	/// `<dashed-ident>`.
	DashedIdent,
	/// `<string>`.
	String,
}

/// Every data type with its syntax name.
const DATA_TYPES: &[(&str, DataType)] = &[
	("color", DataType::Color),
	("length", DataType::Length),
	("length-percentage", DataType::LengthPercentage),
	("percentage", DataType::Percentage),
	("number", DataType::Number),
	("integer", DataType::Integer),
	("time", DataType::Time),
	("angle", DataType::Angle),
	("image", DataType::Image),
	("filter-value-list", DataType::Filter),
	("shadow", DataType::Shadow),
	("easing-function", DataType::Easing),
	("font-family", DataType::FontFamily),
	("transform-list", DataType::Transform),
	("custom-ident", DataType::CustomIdent),
	("dashed-ident", DataType::DashedIdent),
	("string", DataType::String),
];

impl DataType {
	/// Its syntax name, without the angle brackets.
	#[must_use]
	pub fn name(self) -> &'static str {
		DATA_TYPES
			.iter()
			.find(|(_, t)| *t == self)
			.map_or("", |(name, _)| name)
	}

	/// Whether one value of it is a list on its own, so it takes no
	/// multiplier.
	const fn is_list(self) -> bool {
		matches!(self, Self::Filter | Self::Shadow | Self::FontFamily | Self::Transform)
	}

	/// The values standing for it when a reader is checked: one per shape the
	/// reader's grammar may treat differently.
	const fn samples(self) -> &'static [&'static str] {
		match self {
			Self::Color => &["red"],
			Self::Length => &["1px"],
			Self::LengthPercentage => &["1px", "1%"],
			Self::Percentage => &["1%"],
			Self::Number => &["1.5"],
			Self::Integer => &["1"],
			Self::Time => &["1s"],
			Self::Angle => &["1deg"],
			Self::Image => &["linear-gradient(red, blue)"],
			Self::Filter => &["blur(1px)"],
			Self::Shadow => &["0 1px 2px red"],
			Self::Easing => &["ease"],
			Self::FontFamily => &["sans-serif"],
			Self::Transform => &["scale(1)"],
			Self::CustomIdent => &["x"],
			Self::DashedIdent => &["--x"],
			Self::String => &["\"x\""],
		}
	}

	/// Parses one value of it.
	fn parse<'i>(self, input: &mut Parser<'i>) -> ResultAt<'i, ()> {
		let probe = |property: Property, input: &mut Parser<'i>| -> ResultAt<'i, ()> {
			// Longhands encode `none` as an empty list or a missing image layer.
			let none = match longhand_value(property, input)? {
				Value::Wide(_) => return Err(CssError::custom(Cause::Literal("a CSS-wide keyword"))),
				Value::Filters(list) => list.is_empty(),
				Value::Shadows(list) => list.is_empty(),
				Value::Transforms(list) => list.is_empty(),
				Value::Images(list) => matches!(&*list, [values::Image::None]),
				_ => false,
			};
			if none {
				return Err(CssError::custom(Cause::Literal("`none`")));
			}
			Ok(())
		};
		match self {
			Self::Color => values::color_or_current(input).map(|_| ()),
			Self::Length => match values::length(input, false)? {
				Length::Percent(_) => Err(CssError::custom(Cause::Literal("a percentage"))),
				_ => Ok(()),
			},
			Self::LengthPercentage => values::length(input, false).map(|_| ()),
			Self::Percentage => {
				if matches!(input.next()?, CssToken::Percentage { .. }) {
					Ok(())
				} else {
					Err(CssError::custom(Cause::Literal("expected a percentage")))
				}
			},
			Self::Number => values::number(input).map(|_| ()),
			Self::Integer => values::integer(input).map(|_| ()),
			Self::Time => values::time(input).map(|_| ()),
			Self::Angle => values::angle(input).map(|_| ()),
			Self::Image => {
				let state = input.state();
				let comma = std::iter::from_fn(|| input.next().ok().cloned())
					.any(|t| matches!(t, CssToken::Comma));
				input.reset(&state);
				if comma {
					return Err(CssError::custom(Cause::Literal("more than one image")));
				}
				probe(Property::BackgroundImage, input)
			},
			Self::Filter => probe(Property::Filter, input),
			Self::Shadow => probe(Property::BoxShadow, input),
			Self::Easing => probe(Property::TransitionTimingFunction, input),
			Self::FontFamily => probe(Property::FontFamily, input),
			Self::Transform => probe(Property::Transform, input),
			Self::CustomIdent => {
				let name = input.expect_ident_cloned()?;
				let wide = ["initial", "inherit", "unset", "revert", "revert-layer", "default"];
				if name.starts_with("--") || wide.iter().any(|w| name.eq_ignore_ascii_case(w)) {
					return Err(CssError::custom(Cause::Literal("not a <custom-ident>")));
				}
				Ok(())
			},
			Self::DashedIdent => {
				let name = input.expect_ident_cloned()?;
				if name.len() > 2 && name.starts_with("--") {
					Ok(())
				} else {
					Err(CssError::custom(Cause::Literal("not a <dashed-ident>")))
				}
			},
			Self::String => input.expect_string().map(|_| ()).map_err(Into::into),
		}
	}
}

impl ValueSyntax {
	/// Parses a syntax string (`<length> | none`, `<color>+`, `*`).
	///
	/// # Errors
	/// Describes the first part that is not one.
	pub fn parse(src: &str) -> Result<Self, String> {
		let src = src.trim();
		if src == "*" {
			return Ok(Self::Universal);
		}
		let mut alternatives = Vec::new();
		for part in src.split('|') {
			let part = part.trim();
			let (body, repeated) = if let Some(body) = part.strip_suffix('+') {
				(body, Multiplier::Space)
			} else if let Some(body) = part.strip_suffix('#') {
				(body, Multiplier::Comma)
			} else {
				(part, Multiplier::One)
			};
			let term = if let Some(name) = body.strip_prefix('<').and_then(|b| b.strip_suffix('>')) {
				let Some(&(_, ty)) = DATA_TYPES.iter().find(|(n, _)| *n == name) else {
					return Err(format!("unknown data type `<{name}>` in `{src}`"));
				};
				if ty.is_list() && repeated != Multiplier::One {
					return Err(format!("`<{name}>` is a list already and takes no multiplier"));
				}
				Term::Type(ty)
			} else if !body.is_empty()
				&& body
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
			{
				Term::Keyword(body.to_ascii_lowercase())
			} else {
				return Err(format!("`{part}` is neither a `<type>` nor a keyword in `{src}`"));
			};
			alternatives.push(Component { term, repeated });
		}
		Ok(Self::Alternatives(alternatives))
	}

	/// Whether `value` matches the syntax: wholly one of its alternatives.
	/// Always true for [`Self::Universal`].
	#[must_use]
	pub fn matches(&self, value: &str) -> bool {
		match self {
			Self::Universal => true,
			Self::Alternatives(alternatives) => alternatives.iter().any(|c| {
				let mut input = Parser::new(value);
				input.parse_entirely(|i| c.parse(i)).is_ok()
			}),
		}
	}

	/// Values standing for every shape the syntax admits, for checking a
	/// reader's grammar; `None` for [`Self::Universal`], which only the
	/// cascade can type.
	#[must_use]
	pub fn samples(&self) -> Option<Vec<String>> {
		match self {
			Self::Universal => None,
			Self::Alternatives(alternatives) => Some(
				alternatives
					.iter()
					.flat_map(|c| {
						let one: Vec<String> = match &c.term {
							Term::Keyword(k) => vec![k.clone()],
							Term::Type(t) => t.samples().iter().map(|&s| s.to_owned()).collect(),
						};
						// A list stands as two items: what a reader of one sees,
						// and what a reader of a single value refuses.
						let separator = match c.repeated {
							Multiplier::One => return one,
							Multiplier::Space => " ",
							Multiplier::Comma => ", ",
						};
						one.into_iter()
							.map(|s| format!("{s}{separator}{s}"))
							.collect()
					})
					.collect(),
			),
		}
	}
}

impl Component {
	/// Parses this component's value, all of `input`.
	fn parse<'i>(&self, input: &mut Parser<'i>) -> ResultAt<'i, ()> {
		let one = |input: &mut Parser<'i>| -> ResultAt<'i, ()> {
			match &self.term {
				Term::Keyword(k) => input.expect_ident_matching(k).map_err(Into::into),
				Term::Type(t) => t.parse(input),
			}
		};
		match self.repeated {
			Multiplier::One => one(input),
			Multiplier::Space => {
				one(input)?;
				while !input.is_exhausted() {
					one(input)?;
				}
				Ok(())
			},
			Multiplier::Comma => input.parse_comma_separated(|i| one(i)).map(|_| ()),
		}
	}
}

impl fmt::Display for ValueSyntax {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Universal => f.write_str("*"),
			Self::Alternatives(alternatives) => {
				for (i, c) in alternatives.iter().enumerate() {
					if i > 0 {
						f.write_str(" | ")?;
					}
					match &c.term {
						Term::Keyword(k) => f.write_str(k)?,
						Term::Type(t) => write!(f, "<{}>", t.name())?,
					}
					f.write_str(match c.repeated {
						Multiplier::One => "",
						Multiplier::Space => "+",
						Multiplier::Comma => "#",
					})?;
				}
				Ok(())
			},
		}
	}
}

/// What a provider's run-time function produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FunctionKind {
	/// An `<image>` (`register_image_fn`).
	Image,
	/// A `<filter-function>` (`register_filter_fn`).
	Filter,
}

impl FunctionKind {
	/// A built-in value of the same kind standing for a call in a reader.
	#[must_use]
	pub const fn sample(self) -> &'static str {
		match self {
			Self::Image => "linear-gradient(red, blue)",
			Self::Filter => "blur(1px)",
		}
	}
}

/// A runtime longhand and the grammar the compiler can check without loading
/// its plugin.
#[derive(Debug)]
pub struct Extension {
	/// Registered CSS name.
	pub name:   &'static str,
	/// Values accepted by the plugin. Native-only grammars use `*`.
	pub syntax: ValueSyntax,
}

/// The optional native vocabulary used by a compiled sheet. Standard sheets
/// need none. The plugin's own parser still checks its native arguments.
#[derive(Default, Debug)]
pub struct Extensions {
	/// Additional registered longhands.
	pub properties: Vec<Extension>,
	/// Procedural images and filters, by name.
	pub functions:  Vec<(String, FunctionKind)>,
}

impl Extensions {
	/// Add all longhands with the given grammar.
	fn add(&mut self, grammar: &str, names: &[&'static str]) {
		let syntax = ValueSyntax::parse(grammar).expect("valid built-in CSS extension syntax");
		self.properties.extend(
			names
				.iter()
				.map(|&name| Extension { name, syntax: syntax.clone() }),
		);
	}

	/// The typed properties of the kit's scroll rail.
	pub fn rail(&mut self) {
		self.add("<color>", &[
			"-stencil-rail-add",
			"-stencil-rail-del",
			"-stencil-rail-edge",
			"-stencil-rail-error",
			"-stencil-rail-find",
			"-stencil-rail-hover",
			"-stencil-rail-lit",
			"-stencil-rail-mark",
			"-stencil-rail-mod",
			"-stencil-rail-occur",
			"-stencil-rail-thumb",
			"-stencil-rail-warn",
		]);
	}

	/// Effect longhands and procedural functions supplied by the effects plugin.
	pub fn effects(&mut self) {
		self.add("none | mirror", &["-stencil-background-extension"]);
		self.add("*", &[
			"-stencil-bridge",
			"-stencil-follow",
			"-stencil-follow-target",
			"-stencil-island",
			"-stencil-particles",
			"-stencil-shape",
			"-stencil-shape-stroke",
			"-stencil-snapshot-target",
			"-stencil-squash",
		]);
		self.add("none | <dashed-ident>", &["-stencil-bridge-name"]);
		self.add("<number>", &["-stencil-progress", "-stencil-text-stagger"]);
		self.add("<time>", &[
			"-stencil-snapshot-duration",
			"-stencil-text-duration",
			"-stencil-time",
		]);
		self.add(
			"none | fade | blur | wipe-left | wipe-right | wipe-up | wipe-down | genie | poof",
			&["-stencil-snapshot-transition"],
		);
		self.add("<length>", &["-stencil-text-blur"]);
		self.add("none | reveal | morph | numeric", &["-stencil-text-effect"]);
		self.add("<length>+", &["-stencil-text-offset"]);
		self.add("<number>+", &["-stencil-text-scale"]);
		for name in ["color-field", "flux", "mesh-gradient", "perimeter-gradient"] {
			self.functions.push((name.into(), FunctionKind::Image));
		}
		for name in ["color-matrix", "dissolve", "ripple", "snapshot-warp", "variable-blur"] {
			self.functions.push((name.into(), FunctionKind::Filter));
		}
	}

	pub(crate) fn property(&self, name: &str) -> Option<&Extension> {
		self
			.properties
			.iter()
			.find(|extension| extension.name == name)
	}
}

#[cfg(test)]
mod tests {
	use super::ValueSyntax;

	#[test]
	fn syntaxes_match_their_values_and_reject_the_rest() {
		let syntax = |s| ValueSyntax::parse(s).unwrap();
		assert!(syntax("<length> | none").matches("calc(2px + 1em)"));
		assert!(syntax("<length> | none").matches("none"));
		assert!(!syntax("<length> | none").matches("10%"));
		assert!(syntax("<length-percentage>+").matches("1px 50% 0"));
		assert!(syntax("<color>#").matches("red, #fff"));
		assert!(!syntax("<integer>").matches("1.5"));
		assert!(syntax("<filter-value-list>").matches("blur(2px) saturate(1.5)"));
		assert!(!syntax("<filter-value-list>").matches("none"));
		assert!(!syntax("<image>").matches("linear-gradient(red, blue), none"));
		assert!(syntax("*").matches("anything at all"));
		assert_eq!(syntax("*").samples(), None);
		assert_eq!(syntax("<length-percentage> | auto").samples().unwrap(), ["1px", "1%", "auto"]);
		for bad in ["<lenght>", "<shadow>#", "a b", ""] {
			assert!(ValueSyntax::parse(bad).is_err(), "{bad}");
		}
	}
}
