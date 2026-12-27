//! Typed computed-ish values and the component parsers that produce them.
//!
//! Conventions: lengths keep their unit until layout ([`Length::resolve`]);
//! percentages are stored in percent units (`50%` is `50.0`); angles are in
//! degrees; times are in seconds; colors are straight (non-premultiplied) sRGB
//! in `0..=1`. `none` for list-valued properties (`box-shadow`, `transform`,
//! `filter`) is the empty list.

use std::{fmt, iter, time::Duration};

use cssparser::{CowRcStr, ParseError as CssError, Parser, Token};
use stencil_color::{
	Hsl, Rgb8, Rgba, Rgba8, Srgb,
	css::{self as color, AbsColor, HueMethod, Space},
};
use stencil_math::{Mat4, Vec2, Vec3};

use crate::{
	CssBox, CssList, CssShared, CssText, Transform,
	diagnostic::{Cause, ResultAt, Text, reject, unexpected},
	keywords::Keyword,
	properties::Property,
	timing::{StepPosition, TimingFunction},
	transform::Op,
};

/// Exact float zero test (CSS `0` literals).
pub fn is_zero(v: f32) -> bool {
	v == 0.0
}

/// Linear interpolation between two floats.
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
	a + (b - a) * t
}

/// A CSS-wide keyword.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CssWide {
	/// `inherit`.
	Inherit,
	/// `initial`.
	Initial,
	/// `unset`.
	Unset,
}

/// Inputs needed to turn a [`Length`] into CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct LengthContext {
	/// Computed `font-size` of the element, for `em`.
	pub em:                f32,
	/// Computed `font-size` of the document root, for `rem`.
	pub rem:               f32,
	/// Explicit computed line height, in pixels. `None` uses font metrics.
	pub line_height:       Option<f32>,
	/// Explicit computed root line height, in pixels.
	pub root_line_height:  Option<f32>,
	/// The reference length `100%` resolves against.
	pub percent_base:      f32,
	/// Viewport width, for `vw`.
	pub viewport_width:    f32,
	/// Viewport height, for `vh`.
	pub viewport_height:   f32,
	/// Whether the viewport's inline axis is vertical (`vi`/`vb`).
	pub viewport_vertical: bool,
}

/// Ems per `ch` when the `0` advance is unavailable (CSS Values 4 §6.1.1).
pub const CH_EM: f32 = 0.5;

const NORMAL_LINE_HEIGHT_EM: f32 = 1.2;
const FALLBACK_ASCENT_EM: f32 = 0.8;

/// Metrics of the first available font, expressed as fractions of one em.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FontLengthMetrics {
	/// The height of the lowercase x.
	pub x_height:          Option<f32>,
	/// The advance of U+0030 DIGIT ZERO.
	pub zero_advance:      Option<f32>,
	/// The height of capital letters.
	pub cap_height:        Option<f32>,
	/// The font's ascent, used when no cap height is available.
	pub ascent:            Option<f32>,
	/// The advance of U+6C34, the water ideograph.
	pub water_advance:     Option<f32>,
	/// The sum of ascent, descent and line gap.
	pub line_height:       Option<f32>,
	/// Whether automatic optical sizing can vary the metrics with font size.
	pub uses_optical_size: bool,
}

fn lazy_metrics(mut get: impl FnMut() -> FontLengthMetrics) -> impl FnMut() -> FontLengthMetrics {
	let mut cached = None;
	move || *cached.get_or_insert_with(&mut get)
}

/// A `<length-percentage>`.
#[derive(Clone, Debug, PartialEq)]
pub enum Length {
	/// CSS pixels (unitless numbers in SVG properties land here too).
	Px(f32),
	/// Percent of the property's reference length (`50%` is `50.0`).
	Percent(f32),
	/// Multiples of the element's font size.
	Em(f32),
	/// Multiples of the root element's font size.
	Rem(f32),
	/// Multiples of the element's x-height.
	Ex(f32),
	/// Multiples of the `0` advance.
	Ch(f32),
	/// Multiples of the font's cap height.
	Cap(f32),
	/// Multiples of the `水` advance.
	Ic(f32),
	/// Multiples of the element's line height.
	Lh(f32),
	/// Multiples of the root element's line height.
	Rlh(f32),
	/// Percent of the viewport width.
	Vw(f32),
	/// Percent of the viewport height.
	Vh(f32),
	/// Percent of the smaller viewport dimension.
	Vmin(f32),
	/// Percent of the larger viewport dimension.
	Vmax(f32),
	/// Percent of the viewport's inline dimension.
	Vi(f32),
	/// Percent of the viewport's block dimension.
	Vb(f32),
	/// `calc()` / `min()` / `max()` / `clamp()` that did not fold to one unit.
	Calc(CssBox<Calc>),
}

impl Length {
	/// `0px`.
	pub const ZERO: Self = Self::Px(0.0);

	/// Resolves to CSS pixels using fallback font metrics.
	#[must_use]
	pub fn resolve(&self, cx: &LengthContext) -> f32 {
		self.resolve_with(cx, FontLengthMetrics::default, FontLengthMetrics::default)
	}

	/// Resolves with font metrics fetched only when a unit needs them, at
	/// most once per source even within nested math expressions.
	#[must_use]
	pub fn resolve_with(
		&self,
		cx: &LengthContext,
		current: impl FnMut() -> FontLengthMetrics,
		root: impl FnMut() -> FontLengthMetrics,
	) -> f32 {
		censor_calc_nan(self.resolve_using(cx, &mut lazy_metrics(current), &mut lazy_metrics(root)))
	}

	fn resolve_using(
		&self,
		cx: &LengthContext,
		current: &mut impl FnMut() -> FontLengthMetrics,
		root: &mut impl FnMut() -> FontLengthMetrics,
	) -> f32 {
		match self {
			Self::Px(v) => *v,
			Self::Percent(p) => p / 100.0 * cx.percent_base,
			Self::Em(v) => v * cx.em,
			Self::Rem(v) => v * cx.rem,
			Self::Ex(v) => v * current().x_height.unwrap_or(0.5) * cx.em,
			Self::Ch(v) => v * current().zero_advance.unwrap_or(CH_EM) * cx.em,
			Self::Cap(v) => {
				let metrics = current();
				v * metrics
					.cap_height
					.or(metrics.ascent)
					.unwrap_or(FALLBACK_ASCENT_EM)
					* cx.em
			},
			Self::Ic(v) => v * current().water_advance.unwrap_or(1.0) * cx.em,
			Self::Lh(v) => {
				v * cx
					.line_height
					.unwrap_or_else(|| current().line_height.unwrap_or(NORMAL_LINE_HEIGHT_EM) * cx.em)
			},
			Self::Rlh(v) => {
				v * cx
					.root_line_height
					.unwrap_or_else(|| root().line_height.unwrap_or(NORMAL_LINE_HEIGHT_EM) * cx.rem)
			},
			Self::Vw(v) => v / 100.0 * cx.viewport_width,
			Self::Vh(v) => v / 100.0 * cx.viewport_height,
			Self::Vmin(v) => v / 100.0 * cx.viewport_width.min(cx.viewport_height),
			Self::Vmax(v) => v / 100.0 * cx.viewport_width.max(cx.viewport_height),
			Self::Vi(v) => {
				v / 100.0
					* if cx.viewport_vertical {
						cx.viewport_height
					} else {
						cx.viewport_width
					}
			},
			Self::Vb(v) => {
				v / 100.0
					* if cx.viewport_vertical {
						cx.viewport_width
					} else {
						cx.viewport_height
					}
			},
			Self::Calc(c) => c.resolve_using(cx, current, root),
		}
	}

	/// Tests the units of literal leaves, including those in math functions.
	#[must_use]
	pub fn any_unit(&self, predicate: impl Fn(Unit) -> bool) -> bool {
		fn any(length: &Length, predicate: &impl Fn(Unit) -> bool) -> bool {
			match length {
				Length::Calc(c) => c.any_length(&|l| any(l, predicate)),
				l => l.split().is_some_and(|(unit, _)| predicate(unit)),
			}
		}

		any(self, &predicate)
	}

	/// Resolves all contextual units to pixels, leaving percentages for their
	/// eventual reference box.
	pub fn absolutize_with(
		&mut self,
		cx: &LengthContext,
		current: impl FnMut() -> FontLengthMetrics,
		root: impl FnMut() -> FontLengthMetrics,
	) {
		fn absolutize(
			length: &mut Length,
			cx: &LengthContext,
			current: &mut impl FnMut() -> FontLengthMetrics,
			root: &mut impl FnMut() -> FontLengthMetrics,
		) {
			match length {
				Length::Px(_) | Length::Percent(_) => {},
				Length::Calc(c) => c.map_lengths(&mut |l| absolutize(l, cx, current, root)),
				l => *l = Length::Px(l.resolve_using(cx, current, root)),
			}
		}

		absolutize(self, cx, &mut lazy_metrics(current), &mut lazy_metrics(root));
	}

	/// Whether this is a literal zero of any unit.
	#[must_use]
	pub fn is_zero(&self) -> bool {
		self
			.split()
			.is_some_and(|(_, magnitude)| is_zero(magnitude))
	}

	/// The absolute pixel value, if the length has no relative units.
	#[must_use]
	pub const fn as_px(&self) -> Option<f32> {
		match self {
			Self::Px(v) => Some(*v),
			_ => None,
		}
	}

	/// Unit and magnitude of a non-calc length.
	#[must_use]
	pub const fn split(&self) -> Option<(Unit, f32)> {
		Some(match self {
			Self::Px(v) => (Unit::Px, *v),
			Self::Percent(v) => (Unit::Percent, *v),
			Self::Em(v) => (Unit::Em, *v),
			Self::Rem(v) => (Unit::Rem, *v),
			Self::Ex(v) => (Unit::Ex, *v),
			Self::Ch(v) => (Unit::Ch, *v),
			Self::Cap(v) => (Unit::Cap, *v),
			Self::Ic(v) => (Unit::Ic, *v),
			Self::Lh(v) => (Unit::Lh, *v),
			Self::Rlh(v) => (Unit::Rlh, *v),
			Self::Vw(v) => (Unit::Vw, *v),
			Self::Vh(v) => (Unit::Vh, *v),
			Self::Vmin(v) => (Unit::Vmin, *v),
			Self::Vmax(v) => (Unit::Vmax, *v),
			Self::Vi(v) => (Unit::Vi, *v),
			Self::Vb(v) => (Unit::Vb, *v),
			Self::Calc(_) => return None,
		})
	}

	/// Wraps a calc tree, unwrapping single leaves.
	pub(crate) fn from_calc(calc: Calc) -> Self {
		match calc.simplify() {
			Calc::Leaf(l) => l,
			Calc::Number(n) => Self::Px(n),
			other => Self::Calc(CssBox::new(other)),
		}
	}

	/// Converts to a calc node (calc lengths unwrap).
	pub(crate) fn into_calc(self) -> Calc {
		match self {
			Self::Calc(c) => c.into_inner(),
			other => Calc::Leaf(other),
		}
	}
}

/// Units of a plain [`Length`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Unit {
	/// `px`.
	Px,
	/// `%`.
	Percent,
	/// `em`.
	Em,
	/// `rem`.
	Rem,
	/// `ex`.
	Ex,
	/// `ch`.
	Ch,
	/// `cap`.
	Cap,
	/// `ic`.
	Ic,
	/// `lh`.
	Lh,
	/// `rlh`.
	Rlh,
	/// `vw`.
	Vw,
	/// `vh`.
	Vh,
	/// `vmin`.
	Vmin,
	/// `vmax`.
	Vmax,
	/// `vi`.
	Vi,
	/// `vb`.
	Vb,
}

impl Unit {
	const fn suffix(self) -> &'static str {
		match self {
			Self::Px => "px",
			Self::Percent => "%",
			Self::Em => "em",
			Self::Rem => "rem",
			Self::Ex => "ex",
			Self::Ch => "ch",
			Self::Cap => "cap",
			Self::Ic => "ic",
			Self::Lh => "lh",
			Self::Rlh => "rlh",
			Self::Vw => "vw",
			Self::Vh => "vh",
			Self::Vmin => "vmin",
			Self::Vmax => "vmax",
			Self::Vi => "vi",
			Self::Vb => "vb",
		}
	}

	/// Rebuilds a length of this unit.
	pub(crate) const fn make(self, v: f32) -> Length {
		match self {
			Self::Px => Length::Px(v),
			Self::Percent => Length::Percent(v),
			Self::Em => Length::Em(v),
			Self::Rem => Length::Rem(v),
			Self::Ex => Length::Ex(v),
			Self::Ch => Length::Ch(v),
			Self::Cap => Length::Cap(v),
			Self::Ic => Length::Ic(v),
			Self::Lh => Length::Lh(v),
			Self::Rlh => Length::Rlh(v),
			Self::Vw => Length::Vw(v),
			Self::Vh => Length::Vh(v),
			Self::Vmin => Length::Vmin(v),
			Self::Vmax => Length::Vmax(v),
			Self::Vi => Length::Vi(v),
			Self::Vb => Length::Vb(v),
		}
	}
}

/// A math-function expression tree over lengths and numbers.
#[derive(Clone, Debug, PartialEq)]
pub enum Calc {
	/// A plain length.
	Leaf(Length),
	/// A unitless number (multiplier or divisor).
	Number(f32),
	/// `a + b`.
	Sum(CssBox<Self>, CssBox<Self>),
	/// `a - b`.
	Difference(CssBox<Self>, CssBox<Self>),
	/// `a * b`.
	Product(CssBox<Self>, CssBox<Self>),
	/// `a / b`.
	Quotient(CssBox<Self>, CssBox<Self>),
	/// `min(...)`.
	Min(CssList<Self>),
	/// `max(...)`.
	Max(CssList<Self>),
}

/// CSS Values 4 censors a top-level NaN to zero. Do not do this inside
/// the expression: e.g. adding a length to NaN still yields NaN.
fn censor_calc_nan(px: f32) -> f32 {
	if px.is_nan() { 0.0 } else { px }
}

impl Calc {
	/// Evaluates to CSS pixels (numbers evaluate to themselves).
	#[must_use]
	pub fn resolve(&self, cx: &LengthContext) -> f32 {
		censor_calc_nan(self.resolve_using(
			cx,
			&mut FontLengthMetrics::default,
			&mut FontLengthMetrics::default,
		))
	}

	fn resolve_using(
		&self,
		cx: &LengthContext,
		current: &mut impl FnMut() -> FontLengthMetrics,
		root: &mut impl FnMut() -> FontLengthMetrics,
	) -> f32 {
		match self {
			Self::Leaf(l) => l.resolve_using(cx, current, root),
			Self::Number(n) => *n,
			Self::Sum(a, b) => a.resolve_using(cx, current, root) + b.resolve_using(cx, current, root),
			Self::Difference(a, b) => {
				a.resolve_using(cx, current, root) - b.resolve_using(cx, current, root)
			},
			Self::Product(a, b) => {
				a.resolve_using(cx, current, root) * b.resolve_using(cx, current, root)
			},
			Self::Quotient(a, b) => {
				a.resolve_using(cx, current, root) / b.resolve_using(cx, current, root)
			},
			Self::Min(items) => items
				.iter()
				.map(|c| c.resolve_using(cx, current, root))
				.fold(f32::INFINITY, f32::min),
			Self::Max(items) => items
				.iter()
				.map(|c| c.resolve_using(cx, current, root))
				.fold(f32::NEG_INFINITY, f32::max),
		}
	}

	fn any_length(&self, predicate: &impl Fn(&Length) -> bool) -> bool {
		match self {
			Self::Leaf(length) => predicate(length),
			Self::Number(_) => false,
			Self::Sum(a, b) | Self::Difference(a, b) | Self::Product(a, b) | Self::Quotient(a, b) => {
				a.any_length(predicate) || b.any_length(predicate)
			},
			Self::Min(items) | Self::Max(items) => items.iter().any(|c| c.any_length(predicate)),
		}
	}

	fn map_lengths(&mut self, map: &mut impl FnMut(&mut Length)) {
		match self {
			Self::Leaf(length) => map(length),
			Self::Number(_) => {},
			Self::Sum(a, b) | Self::Difference(a, b) | Self::Product(a, b) | Self::Quotient(a, b) => {
				a.map_lengths(map);
				b.map_lengths(map);
			},
			Self::Min(items) | Self::Max(items) => items.iter_mut().for_each(|c| c.map_lengths(map)),
		}
	}

	/// Constant-folds same-unit arithmetic.
	#[must_use]
	pub fn simplify(self) -> Self {
		match self {
			Self::Leaf(Length::Calc(inner)) => inner.into_inner().simplify(),
			Self::Sum(a, b) => {
				fold_additive(a.into_inner().simplify(), b.into_inner().simplify(), 1.0)
			},
			Self::Difference(a, b) => {
				fold_additive(a.into_inner().simplify(), b.into_inner().simplify(), -1.0)
			},
			Self::Product(a, b) => match (a.into_inner().simplify(), b.into_inner().simplify()) {
				(Self::Number(x), Self::Number(y)) => Self::Number(x * y),
				(Self::Leaf(l), Self::Number(n)) | (Self::Number(n), Self::Leaf(l)) => {
					match l.split() {
						Some((unit, v)) => Self::Leaf(unit.make(v * n)),
						None => Self::Product(CssBox::new(Self::Leaf(l)), CssBox::new(Self::Number(n))),
					}
				},
				(a, b) => Self::Product(CssBox::new(a), CssBox::new(b)),
			},
			Self::Quotient(a, b) => match (a.into_inner().simplify(), b.into_inner().simplify()) {
				(Self::Number(x), Self::Number(y)) if !is_zero(y) => Self::Number(x / y),
				(Self::Leaf(l), Self::Number(n)) if !is_zero(n) => match l.split() {
					Some((unit, v)) => Self::Leaf(unit.make(v / n)),
					None => Self::Quotient(CssBox::new(Self::Leaf(l)), CssBox::new(Self::Number(n))),
				},
				(a, b) => Self::Quotient(CssBox::new(a), CssBox::new(b)),
			},
			Self::Min(items) => fold_extremum(items, true),
			Self::Max(items) => fold_extremum(items, false),
			other => other,
		}
	}
}

/// CSS text: `9.6px`, `50%`, `calc(100% - 20px)` (Rust's float formatting never
/// uses exponent form, which CSS would reject).
impl fmt::Display for Length {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Calc(c) => write!(f, "calc({c})"),
			l => {
				let (unit, v) = l.split().expect("a plain length");
				write!(f, "{v}{}", unit.suffix())
			},
		}
	}
}

/// The inside of a `calc()`: `100% - 20px`, `(1em + 2px) * 3`, `min(10px, 5%)`.
impl fmt::Display for Calc {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		/// An operand, parenthesized when parsing it unwrapped would regroup
		/// it (`wrap_products` for right operands of `*` and `/`).
		fn operand(c: &Calc, wrap_products: bool, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			match c {
				Calc::Sum(..) | Calc::Difference(..) => write!(f, "({c})"),
				Calc::Product(..) | Calc::Quotient(..) if wrap_products => write!(f, "({c})"),
				_ => write!(f, "{c}"),
			}
		}
		/// A comma-separated argument list.
		fn list(name: &str, items: &[Calc], f: &mut fmt::Formatter<'_>) -> fmt::Result {
			f.write_str(name)?;
			f.write_str("(")?;
			for (i, item) in items.iter().enumerate() {
				if i > 0 {
					f.write_str(", ")?;
				}
				write!(f, "{item}")?;
			}
			f.write_str(")")
		}
		match self {
			Self::Leaf(l) => write!(f, "{l}"),
			Self::Number(n) => write!(f, "{n}"),
			Self::Sum(a, b) | Self::Difference(a, b) => {
				write!(f, "{a}")?;
				f.write_str(if matches!(self, Self::Sum(..)) {
					" + "
				} else {
					" - "
				})?;
				operand(b, false, f)
			},
			Self::Product(a, b) | Self::Quotient(a, b) => {
				operand(a, false, f)?;
				f.write_str(if matches!(self, Self::Product(..)) {
					" * "
				} else {
					" / "
				})?;
				operand(b, true, f)
			},
			Self::Min(items) => list("min", items, f),
			Self::Max(items) => list("max", items, f),
		}
	}
}

/// A bare number is CSS pixels.
impl From<f32> for Length {
	fn from(v: f32) -> Self {
		Self::Px(v)
	}
}
/// A bare number is CSS pixels.
impl From<f64> for Length {
	fn from(v: f64) -> Self {
		Self::Px(v as f32)
	}
}

/// Folds `a ± b` when both sides share a unit.
fn fold_additive(a: Calc, b: Calc, sign: f32) -> Calc {
	match (&a, &b) {
		(Calc::Number(x), Calc::Number(y)) => return Calc::Number(x + sign * y),
		(Calc::Leaf(x), Calc::Leaf(y)) => {
			if let (Some((ux, vx)), Some((uy, vy))) = (x.split(), y.split()) {
				if ux == uy {
					return Calc::Leaf(ux.make(vx + sign * vy));
				}
				if is_zero(vy) {
					return a;
				}
				if is_zero(vx) && sign > 0.0 {
					return b;
				}
			}
		},
		_ => {},
	}
	if sign > 0.0 {
		Calc::Sum(CssBox::new(a), CssBox::new(b))
	} else {
		Calc::Difference(CssBox::new(a), CssBox::new(b))
	}
}

/// Folds `min()` / `max()` when every argument is a number or every one
/// shares a unit.
fn fold_extremum(items: CssList<Calc>, min: bool) -> Calc {
	let items: CssList<Calc> = items.into_iter().map(Calc::simplify).collect();
	if let Some(n) = number_extremum(&items, min) {
		return Calc::Number(n);
	}
	same_unit_extremum(&items, min).map_or_else(|| rebuild_extremum(items, min), Calc::Leaf)
}

/// The folded extremum when every item is a unitless number.
fn number_extremum(items: &[Calc], min: bool) -> Option<f32> {
	let mut acc: Option<f32> = None;
	for item in items {
		let Calc::Number(n) = *item else { return None };
		acc = Some(acc.map_or(n, |a| if min { a.min(n) } else { a.max(n) }));
	}
	acc
}

/// The folded extremum when every item is a plain length of one unit.
fn same_unit_extremum(items: &[Calc], min: bool) -> Option<Length> {
	let mut acc: Option<(Unit, f32)> = None;
	for item in items {
		let Calc::Leaf(l) = item else { return None };
		let (u, v) = l.split()?;
		acc = Some(match acc {
			None => (u, v),
			Some((pu, pv)) if pu == u => (u, if min { pv.min(v) } else { pv.max(v) }),
			Some(_) => return None,
		});
	}
	acc.map(|(u, v)| u.make(v))
}

/// Rebuilds an unfoldable `min()` / `max()`.
const fn rebuild_extremum(items: CssList<Calc>, min: bool) -> Calc {
	if min {
		Calc::Min(items)
	} else {
		Calc::Max(items)
	}
}

/// A 2D position (`background-position`, gradient centers, origins).
#[derive(Clone, Debug, PartialEq)]
pub struct Position {
	/// Horizontal offset from the left edge.
	pub x: Length,
	/// Vertical offset from the top edge.
	pub y: Length,
}

impl Position {
	/// `50% 50%`.
	#[must_use]
	pub const fn center() -> Self {
		Self { x: Length::Percent(50.0), y: Length::Percent(50.0) }
	}
}

/// One gradient color stop (double-position stops are split in two).
#[derive(Clone, Debug, PartialEq)]
pub struct ColorStop {
	/// Stop color.
	pub color:    Rgba,
	/// Explicit position along the gradient line, if given.
	pub position: Option<Length>,
}

/// The direction of a linear gradient.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LinearDirection {
	/// An explicit angle in degrees (`to bottom` is `180`).
	Angle(f32),
	/// `to <corner>`; the angle depends on the box's aspect ratio.
	Corner {
		/// Toward the right edge (else left).
		right:  bool,
		/// Toward the bottom edge (else top).
		bottom: bool,
	},
}

/// Supported color spaces for gradient interpolation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GradientInterpolation {
	/// Gamma-encoded sRGB (the default).
	#[default]
	Srgb,
	/// Linear-light sRGB.
	LinearSrgb,
}

/// `linear-gradient()` / `repeating-linear-gradient()`.
#[derive(Clone, Debug, PartialEq)]
pub struct LinearGradient {
	/// The interpolation color space.
	pub interpolation: GradientInterpolation,
	/// Gradient line direction.
	pub direction:     LinearDirection,
	/// Rgba stops in order.
	pub stops:         CssList<ColorStop>,
	/// `repeating-` variant.
	pub repeating:     bool,
}

/// Radial gradient ending shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadialShape {
	/// `circle`.
	Circle,
	/// `ellipse` (default).
	Ellipse,
}

/// Radial gradient size.
#[derive(Clone, Debug, PartialEq)]
pub enum RadialSize {
	/// `closest-side`.
	ClosestSide,
	/// `closest-corner`.
	ClosestCorner,
	/// `farthest-side`.
	FarthestSide,
	/// `farthest-corner` (default).
	FarthestCorner,
	/// Explicit circle radius.
	Circle(Length),
	/// Explicit ellipse radii (percentages refer to the box's width and height).
	Ellipse(Length, Length),
}

/// `radial-gradient()` / `repeating-radial-gradient()`.
#[derive(Clone, Debug, PartialEq)]
pub struct RadialGradient {
	/// The interpolation color space.
	pub interpolation: GradientInterpolation,
	/// Ending shape.
	pub shape:         RadialShape,
	/// Ending shape size.
	pub size:          RadialSize,
	/// Center.
	pub position:      Position,
	/// Rgba stops in order.
	pub stops:         CssList<ColorStop>,
	/// `repeating-` variant.
	pub repeating:     bool,
}

/// `conic-gradient()` / `repeating-conic-gradient()`.
#[derive(Clone, Debug, PartialEq)]
pub struct ConicGradient {
	/// The interpolation color space.
	pub interpolation: GradientInterpolation,
	/// Where offset 0 points, in degrees clockwise from up (`from <angle>`).
	pub from:          f32,
	/// Center (`at <position>`).
	pub position:      Position,
	/// Rgba stops in order, positioned in percentages of a turn (`90deg` is
	/// `25%`).
	pub stops:         CssList<ColorStop>,
	/// `repeating-` variant.
	pub repeating:     bool,
}

/// One `<image>` layer.
#[derive(Clone, Debug, PartialEq)]
pub enum Image {
	/// `none`.
	None,
	/// `url(...)` (including `data:` URLs).
	Url(CssText),
	/// Linear gradient.
	Linear(LinearGradient),
	/// Radial gradient.
	Radial(RadialGradient),
	/// Conic gradient.
	Conic(ConicGradient),
	/// A registered image function ([`crate::register_image_fn`]).
	Registered {
		/// The function.
		id:   crate::ImageFnId,
		/// What its grammar read.
		args: CssShared<Value>,
	},
	/// `paint(name[, <arg>]*)`: a registered paint source draws it
	/// ([`crate::register_paint_name`]).
	Paint {
		/// The paint source.
		source: crate::PaintSourceId,
		/// Its arguments.
		args:   CssShared<Value>,
	},
}

/// `background-size` / `mask-size` for one layer.
#[derive(Clone, Debug, PartialEq)]
pub enum BgSize {
	/// `cover`.
	Cover,
	/// `contain`.
	Contain,
	/// Width and height; `None` is `auto`.
	Explicit(Option<Length>, Option<Length>),
}

/// Tiling along one axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatStyle {
	/// `repeat`.
	Repeat,
	/// `no-repeat`.
	NoRepeat,
	/// `space`.
	Space,
	/// `round`.
	Round,
}

/// `background-repeat` / `mask-repeat` for one layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BgRepeat {
	/// Horizontal tiling.
	pub x: RepeatStyle,
	/// Vertical tiling.
	pub y: RepeatStyle,
}

/// One `box-shadow` (or `drop-shadow()`).
#[derive(Clone, Debug, PartialEq)]
pub struct Shadow {
	/// `inset` keyword present.
	pub inset:  bool,
	/// Horizontal offset.
	pub x:      Length,
	/// Vertical offset.
	pub y:      Length,
	/// Blur radius (σ = blur / 2).
	pub blur:   Length,
	/// Spread distance.
	pub spread: Length,
	/// Rgba; `None` is `currentColor`.
	pub color:  Option<Rgba>,
}

impl Shadow {
	/// A transparent zero shadow, used to pad shadow lists for interpolation.
	#[must_use]
	pub const fn transparent(inset: bool) -> Self {
		Self {
			inset,
			x: Length::ZERO,
			y: Length::ZERO,
			blur: Length::ZERO,
			spread: Length::ZERO,
			color: Some(Rgba::TRANSPARENT),
		}
	}
}

/// A filter function (`filter`, `backdrop-filter`).
#[derive(Clone, Debug, PartialEq)]
pub enum FilterFn {
	/// A registered filter function ([`crate::register_filter_fn`]).
	Registered {
		/// The function.
		id:   crate::FilterFnId,
		/// What its grammar read.
		args: CssShared<Value>,
	},
	/// `blur(<length>)` (σ = length).
	Blur(Length),
	/// `brightness()`.
	Brightness(f32),
	/// `contrast()`.
	Contrast(f32),
	/// `grayscale()`.
	Grayscale(f32),
	/// `hue-rotate()` in degrees.
	HueRotate(f32),
	/// `invert()`.
	Invert(f32),
	/// `opacity()`.
	Opacity(f32),
	/// `saturate()`.
	Saturate(f32),
	/// `sepia()`.
	Sepia(f32),
	/// `drop-shadow()` (no spread, never inset).
	DropShadow(Shadow),
	/// `url(#id)` reference to an SVG filter.
	Url(CssText),
	/// `glass([<frost>] [<formed>] [, <tint>])`: liquid glass over what lies
	/// behind the element (`backdrop-filter`; as a `filter` it changes
	/// nothing).
	Glass(Glass),
}

/// `glass()`'s arguments.
///
/// - frost: `clear` (0: most of the backdrop's detail, the least tint),
///   `regular` (½, the default) or `frosted` (1: the backdrop's mean color
///   alone, the most tint), or a number from 0 to 1;
/// - formed: a percentage, how far the glass has formed (100%, the default).
///   `none` and shorter filter lists ramp it from 0%, so glass materializes by
///   transition instead of fading;
/// - tint: a color the face blends toward, its alpha scaling how far; by
///   default the appearance's neutral.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Glass {
	/// 0 clear, ½ regular, 1 frosted.
	pub frost:  f32,
	/// How far it has formed, 0 to 1.
	pub formed: f32,
	/// The color the face blends toward; `None`: the appearance's neutral.
	pub tint:   Option<Rgba>,
}

impl Default for Glass {
	fn default() -> Self {
		Self { frost: 0.5, formed: 1.0, tint: None }
	}
}

/// A `clip-path: inset()` rectangle with optional `round` corner radii.
#[derive(Clone, Debug, PartialEq)]
pub struct InsetRect {
	/// Top inset.
	pub top:    Length,
	/// Right inset.
	pub right:  Length,
	/// Bottom inset.
	pub bottom: Length,
	/// Left inset.
	pub left:   Length,
	/// `round` radii `(horizontal, vertical)` in `border-radius` corner order
	/// (top-left, top-right, bottom-right, bottom-left); zero without `round`.
	/// Percentages resolve against the reference box (horizontal against its
	/// width, vertical against its height).
	pub radii:  [(Length, Length); 4],
}

impl InsetRect {
	/// Square corners (no `round`).
	pub const SQUARE: [(Length, Length); 4] = [
		(Length::ZERO, Length::ZERO),
		(Length::ZERO, Length::ZERO),
		(Length::ZERO, Length::ZERO),
		(Length::ZERO, Length::ZERO),
	];
}

/// Reference box for a basic clip shape.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClipBox {
	/// The default reference box for CSS boxes.
	#[default]
	Border,
	/// Padding box.
	Padding,
	/// Content box.
	Content,
	/// Margin box.
	Margin,
	/// SVG object bounds (content box for CSS boxes).
	Fill,
	/// SVG stroke bounds (border box for CSS boxes).
	Stroke,
	/// SVG viewport (border box for CSS boxes).
	View,
}

/// A circle or ellipse radius.
#[derive(Clone, Debug, PartialEq)]
pub enum ShapeRadius {
	/// Distance to the nearest side.
	ClosestSide,
	/// Distance to the farthest side.
	FarthestSide,
	/// Explicit length or percentage.
	Length(Length),
}

/// A CSS basic shape used as a clip.
#[derive(Clone, Debug, PartialEq)]
pub enum ClipShape {
	/// An inset rounded rectangle.
	Inset(InsetRect),
	/// A circle with radius and center.
	Circle(ShapeRadius, Position),
	/// An ellipse with horizontal and vertical radii and center.
	Ellipse(ShapeRadius, ShapeRadius, Position),
	/// A closed outline given by a fill rule and coordinate pairs.
	Polygon(stencil_path::FillRule, CssList<(Length, Length)>),
	/// SVG path data with a fill rule.
	Path(stencil_path::FillRule, stencil_path::PathData),
}

/// A basic shape resolved against a rectangle in the caller's coordinate space.
#[derive(Clone, Debug)]
pub enum BasicClipGeometry {
	/// An analytic rectangle and its four elliptical corner radii.
	Inset(stencil_math::Rect, [Vec2; 4]),
	/// A filled retained vector path.
	Path(stencil_path::Path, stencil_path::FillRule),
	/// A shape without a filled area.
	Empty,
}

impl ClipShape {
	/// Resolves lengths in `reference`, rebasing percentages for each axis.
	pub fn resolve(
		&self,
		reference: stencil_math::Rect,
		context: LengthContext,
	) -> BasicClipGeometry {
		use stencil_math::{Affine2, Rect};
		use stencil_path::{FillRule, PathBuilder};

		let (w, h) = (reference.w, reference.h);
		let resolve =
			|l: &Length, percent_base| l.resolve(&LengthContext { percent_base, ..context });
		let origin = reference.origin();
		let center = |p: &Position| Vec2::new(resolve(&p.x, w), resolve(&p.y, h));
		let distances = |p: f32, size: f32| (p.abs(), (size - p).abs());
		let radius = |r: &ShapeRadius, (a, b): (f32, f32), reference| match r {
			ShapeRadius::ClosestSide => a.min(b),
			ShapeRadius::FarthestSide => a.max(b),
			ShapeRadius::Length(l) => resolve(l, reference).max(0.0),
		};
		let filled = |path: Option<stencil_path::Path>, rule| {
			path.map_or(BasicClipGeometry::Empty, |path| BasicClipGeometry::Path(path, rule))
		};
		let mut path = PathBuilder::new();
		let rule = match self {
			Self::Inset(inset) => {
				let fit = |a: f32, b: f32, size| {
					let sum = a + b;
					if sum > size {
						let ratio = size / sum;
						(a * ratio, b * ratio)
					} else {
						(a, b)
					}
				};
				let (t, b) = fit(resolve(&inset.top, h), resolve(&inset.bottom, h), h);
				let (l, r) = fit(resolve(&inset.left, w), resolve(&inset.right, w), w);
				let rect = Rect::new(
					reference.x + l,
					reference.y + t,
					(w - l - r).max(0.0),
					(h - t - b).max(0.0),
				);
				let radii = inset
					.radii
					.each_ref()
					.map(|(x, y)| Vec2::new(resolve(x, w).max(0.0), resolve(y, h).max(0.0)));
				return BasicClipGeometry::Inset(rect, radii);
			},
			Self::Circle(r, p) => {
				let p = center(p);
				let (x0, x1) = distances(p.x, w);
				let (y0, y1) = distances(p.y, h);
				let r = radius(
					r,
					(x0.min(x1).min(y0).min(y1), x0.max(x1).max(y0).max(y1)),
					w.hypot(h) * std::f32::consts::FRAC_1_SQRT_2,
				);
				return filled(PathBuilder::from_circle(origin + p, r), FillRule::NonZero);
			},
			Self::Ellipse(x, y, p) => {
				let p = center(p);
				let rx = radius(x, distances(p.x, w), w);
				let ry = radius(y, distances(p.y, h), h);
				return filled(
					PathBuilder::from_ellipse(origin + p, Vec2::new(rx, ry)),
					FillRule::NonZero,
				);
			},
			Self::Polygon(rule, points) => {
				if points.len() < 3 {
					return BasicClipGeometry::Empty;
				}
				path = PathBuilder::with_capacity(points.len() + 1);
				for (i, (x, y)) in points.iter().enumerate() {
					let p = origin + Vec2::new(resolve(x, w), resolve(y, h));
					if i == 0 {
						path.move_to(p);
					} else {
						path.line_to(p);
					}
				}
				path.close();
				*rule
			},
			Self::Path(rule, data) => {
				data.append_to(&mut path);
				if origin != Vec2::ZERO {
					path.transform(&Affine2::from_translation(origin));
				}
				*rule
			},
		};
		filled(path.finish(), rule)
	}
}

/// A basic shape, a reference box or both.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipPath {
	/// Coordinate reference box.
	pub reference: ClipBox,
	/// Absent when the box's own rounded outline supplies the clip.
	pub shape:     Option<ClipShape>,
}

/// A grid track size.
#[derive(Clone, Debug, PartialEq)]
pub enum TrackSize {
	/// A fixed length or percentage.
	Length(Length),
	/// Flexible `fr`.
	Fr(f32),
	/// `auto`.
	Auto,
	/// `min-content`.
	MinContent,
	/// `max-content`.
	MaxContent,
	/// `minmax(min, max)`: `min` is never [`Self::Fr`]; neither is a
	/// `MinMax` or a `FitContent`.
	MinMax(CssBox<Self>, CssBox<Self>),
	/// `fit-content(limit)`: a non-negative length or percentage.
	FitContent(Length),
}

impl TrackSize {
	/// Whether this is a `<fixed-size>`: a length or percentage, or a
	/// `minmax()` with one at either end, which is all an auto-repeated track
	/// list may hold.
	#[must_use]
	pub fn is_fixed(&self) -> bool {
		match self {
			Self::Length(_) => true,
			Self::MinMax(min, max) => {
				matches!(**min, Self::Length(_)) || matches!(**max, Self::Length(_))
			},
			_ => false,
		}
	}
}

/// A grid track list: the tracks of `grid-template-rows`/`-columns`
/// (integer `repeat()`s expanded) with at most one `repeat(auto-fill |
/// auto-fit, …)` among them, or of `grid-auto-rows`/`-columns` (never one).
#[derive(Clone, Debug, PartialEq)]
pub struct TrackList {
	/// The tracks; an auto repetition's appear once, where it stands.
	pub tracks: CssList<TrackSize>,
	/// The auto repetition among `tracks`.
	pub repeat: Option<AutoRepeat>,
}

impl From<Vec<TrackSize>> for TrackList {
	fn from(tracks: Vec<TrackSize>) -> Self {
		Self { tracks: tracks.into(), repeat: None }
	}
}

/// `repeat(auto-fill | auto-fit, …)` in a [`TrackList`]: its tracks are
/// `tracks[start..end]`, which layout repeats as many times as fit the grid
/// container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoRepeat {
	/// `auto-fit` (repetitions no item occupies collapse) rather than
	/// `auto-fill`.
	pub fit:   bool,
	/// The first repeated track.
	pub start: u16,
	/// The end of the repeated tracks (exclusive).
	pub end:   u16,
}

/// A generic font family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GenericFamily {
	/// `serif`.
	Serif,
	/// `sans-serif`.
	SansSerif,
	/// `monospace`.
	Monospace,
	/// `cursive`.
	Cursive,
	/// `fantasy`.
	Fantasy,
	/// `system-ui` (also `-apple-system`, `BlinkMacSystemFont`).
	SystemUi,
	/// `ui-monospace`.
	UiMonospace,
	/// `ui-sans-serif`.
	UiSansSerif,
	/// `ui-serif`.
	UiSerif,
	/// `ui-rounded`.
	UiRounded,
}

/// One entry in a `font-family` list.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FontFamily {
	/// A named family (`"Geist"`, `SFMono-Regular`, `Menlo`).
	Named(CssText),
	/// A generic family.
	Generic(GenericFamily),
}

/// Optional OpenType feature groups controlled by `font-variant-ligatures`.
///
/// Each group can be enabled, disabled, or left to the shaping engine. The
/// default (`normal`) leaves every group unspecified.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Ligatures(u8);

struct LigatureGroup {
	on:   Keyword,
	off:  Keyword,
	tags: &'static [[u8; 4]],
}

static LIGATURE_GROUPS: [LigatureGroup; 4] = [
	LigatureGroup {
		on:   Keyword::CommonLigatures,
		off:  Keyword::NoCommonLigatures,
		tags: &[*b"liga", *b"clig"],
	},
	LigatureGroup {
		on:   Keyword::DiscretionaryLigatures,
		off:  Keyword::NoDiscretionaryLigatures,
		tags: &[*b"dlig"],
	},
	LigatureGroup {
		on:   Keyword::HistoricalLigatures,
		off:  Keyword::NoHistoricalLigatures,
		tags: &[*b"hlig"],
	},
	LigatureGroup { on: Keyword::Contextual, off: Keyword::NoContextual, tags: &[*b"calt"] },
];

impl Ligatures {
	/// `none`: all optional ligatures and contextual alternates disabled.
	pub const NONE: Self = Self(0xf0);

	/// The low nibble enables groups; the high nibble disables them. Within
	/// each nibble the order is common, discretionary, historical, contextual.
	#[must_use]
	pub const fn bits(self) -> u8 {
		self.0
	}

	/// Reconstructs a selection from [`Self::bits`]. If both bits for a group
	/// are set, disabling it takes precedence.
	#[must_use]
	pub const fn from_bits(bits: u8) -> Self {
		Self(bits & !(bits >> 4))
	}

	/// Fills only unspecified groups from `defaults`.
	#[must_use]
	pub const fn with_defaults(self, defaults: Self) -> Self {
		let groups = (self.0 | (self.0 >> 4)) & 0x0f;
		Self(self.0 | (defaults.0 & !(groups | (groups << 4))))
	}

	/// Emits the OpenType tags controlled by explicit selections. Required
	/// ligatures (`rlig`) are never affected.
	pub fn features(self) -> impl Iterator<Item = ([u8; 4], u32)> {
		self
			.selections()
			.flat_map(|(group, enabled)| group.tags.iter().map(move |&tag| (tag, u32::from(enabled))))
	}

	fn selections(self) -> impl Iterator<Item = (&'static LigatureGroup, bool)> {
		LIGATURE_GROUPS
			.iter()
			.enumerate()
			.filter_map(move |(i, group)| {
				let enabled = self.0 & (1 << i) != 0;
				(enabled || self.0 & (0x10 << i) != 0).then_some((group, enabled))
			})
	}

	pub(crate) fn keywords(self) -> impl Iterator<Item = Keyword> {
		self
			.selections()
			.map(|(group, enabled)| if enabled { group.on } else { group.off })
	}

	pub(crate) fn matching_keyword(name: &str) -> Option<(Keyword, Self)> {
		LIGATURE_GROUPS.iter().enumerate().find_map(|(i, group)| {
			if name.eq_ignore_ascii_case(group.on.name()) {
				Some((group.on, Self(1 << i)))
			} else if name.eq_ignore_ascii_case(group.off.name()) {
				Some((group.off, Self(0x10 << i)))
			} else {
				None
			}
		})
	}
}

/// One `content` item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentItem {
	/// A literal string.
	Str(CssText),
	/// `attr(name)`.
	Attr(CssText),
}

/// `text-fit` (CSS Text 5): how a block container scales the text of its
/// lines so each fills its line box's inline size.
///
/// Kept as specified: [`TextFit::scale`] decides at use which parts apply
/// (`none` ignores the rest; a limit on the wrong side of 100% is none).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextFit {
	/// `grow` or `shrink`; `None` is `none`.
	pub mode:   Option<FitMode>,
	/// Which lines scale, and whether by one factor.
	pub target: FitTarget,
	/// The `<percentage>` as a fraction (`300%` is `3.0`).
	pub limit:  Option<f32>,
}

/// Which way `text-fit` scales lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitMode {
	/// `grow`: lines short of their line box scale up.
	Grow,
	/// `shrink`: lines overflowing their line box scale down.
	Shrink,
}

/// Which lines `text-fit` scales.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitTarget {
	/// `consistent`: every line by the smallest line scaling factor.
	Consistent,
	/// `per-line`: each line by its own, but for the last line and lines
	/// ending in a forced break.
	PerLine,
	/// `per-line-all`: each line by its own.
	PerLineAll,
}

impl TextFit {
	/// `text-fit: none`.
	pub const NONE: Self = Self { mode: None, target: FitTarget::Consistent, limit: None };

	/// The scaling it asks for, `None` for `none`: the mode, the target and
	/// the limit where it applies (at least 100% growing, at most 100%
	/// shrinking).
	#[must_use]
	pub fn scale(&self) -> Option<(FitMode, FitTarget, Option<f32>)> {
		let mode = self.mode?;
		let limit = self.limit.filter(|&l| match mode {
			FitMode::Grow => l >= 1.0,
			FitMode::Shrink => l <= 1.0,
		});
		Some((mode, self.target, limit))
	}
}

/// One `transition-property` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransitionTarget {
	/// `all`.
	All,
	/// `none`.
	None,
	/// A known property (shorthands expand to their longhands at use).
	Property(Property),
	/// An unrecognized identifier (valid CSS, never matches).
	Unknown(CssText),
}

/// One `animation-timeline` entry (Scroll-driven Animations 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Timeline {
	/// `auto`: the document's timeline (time drives the animation).
	Auto,
	/// `none`: no timeline; the animation is inactive.
	None,
	/// `<dashed-ident>`: the scroll progress timeline an element declares
	/// with `scroll-timeline-name` (visible to its descendants, and through
	/// `timeline-scope` to an ancestor's subtree).
	Named(CssText),
	/// `scroll([<scroller>] [<axis>])`: an anonymous scroll progress
	/// timeline.
	Scroll(Scroller, ScrollAxis),
}

/// The scroll container of a `scroll()` timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Scroller {
	/// `nearest`: the nearest ancestor scroll container.
	#[default]
	Nearest,
	/// `root`: the document's root scroller.
	Root,
	/// `self`: the element itself.
	Itself,
}

/// The axis a scroll progress timeline follows. The engine lays out
/// horizontal writing only, where block is y and inline is x.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ScrollAxis {
	/// `block`.
	#[default]
	Block,
	/// `inline`.
	Inline,
	/// `x`.
	X,
	/// `y`.
	Y,
}

impl ScrollAxis {
	/// The axis as an index into `[x, y]` vectors.
	#[must_use]
	pub const fn index(self) -> usize {
		match self {
			Self::Block | Self::Y => 1,
			Self::Inline | Self::X => 0,
		}
	}

	/// The axis a `scroll-timeline-axis` keyword names.
	#[must_use]
	pub const fn from_keyword(keyword: Keyword) -> Option<Self> {
		match keyword {
			Keyword::Block => Some(Self::Block),
			Keyword::Inline => Some(Self::Inline),
			Keyword::X => Some(Self::X),
			Keyword::Y => Some(Self::Y),
			_ => None,
		}
	}
}

/// The paint used when an SVG paint server cannot be resolved.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PaintFallback {
	/// Do not paint.
	None,
	/// Use the element's computed `color`.
	CurrentColor,
	/// Use this concrete color.
	Color(Rgba),
}

/// A typed property value.
///
/// The list payloads that appear in initial values (`Images` … `FontFamilies`)
/// use [`CssShared`], so cloning those lists never allocates.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
	/// Caret on/off/fade seconds, or document defaults for `auto`.
	CaretAnimation(Option<[f32; 3]>),
	/// A single time in seconds.
	Time(f32),
	/// Two length-percentage components.
	LengthPair([Length; 2]),
	/// Two numeric components.
	NumberPair(Vec2),
	/// `text-fit`.
	TextFit(TextFit),
	/// `inherit` / `initial` / `unset`.
	Wide(CssWide),
	/// An identifier keyword.
	Keyword(Keyword),
	/// A `<length-percentage>`.
	Length(Length),
	/// A plain number.
	Number(f32),
	/// An integer (`z-index`, `order`).
	Integer(i32),
	/// A percentage in percent units (where not a length).
	Percentage(f32),
	/// A concrete color.
	Color(Rgba),
	/// A `url()` reference without a fallback.
	Url(CssText),
	/// An SVG paint server URL with an explicit fallback.
	PaintUrl(CssBox<(CssText, PaintFallback)>),
	/// SVG `d: path("…")`, retained as commands rather than drawing segments.
	SvgPath(stencil_path::PathData),
	/// A position (`transform-origin`, `perspective-origin`).
	Position(Position),
	/// One corner radius: horizontal and vertical.
	Radius(Length, Length),
	/// Image layers (`background-image`, `mask-image`, `list-style-image`).
	Images(CssShared<Image>),
	/// Position layers (`background-position`, `mask-position`).
	Positions(CssShared<Position>),
	/// Size layers.
	Sizes(CssShared<BgSize>),
	/// Repeat layers.
	Repeats(CssShared<BgRepeat>),
	/// A keyword list (clip/origin layers, composite ops, animation keyword
	/// lists, decoration lines).
	Keywords(CssShared<Keyword>),
	/// Shadows, front to back (`none` is empty).
	Shadows(CssList<Shadow>),
	/// Transform functions in application order (`none` is empty).
	Transforms(Transform),
	/// Filter functions in order (`none` is empty).
	Filters(CssList<FilterFn>),
	/// Easing functions.
	Timings(CssShared<TimingFunction>),
	/// Times in seconds.
	Times(CssShared<f32>),
	/// `transition-property`.
	TransitionProperties(CssShared<TransitionTarget>),
	/// `animation-name` (`None` is `none`).
	AnimationNames(CssShared<Option<CssText>>),
	/// `animation-iteration-count` (`infinite` is `f32::INFINITY`).
	IterationCounts(CssShared<f32>),
	/// `animation-timeline`.
	Timelines(CssShared<Timeline>),
	/// `animation-range`: each entry's start and end scroll offsets
	/// (`None` is `normal`: the scroll range's start or end).
	Ranges(CssShared<[Option<Length>; 2]>),
	/// Grid track list.
	GridTracks(TrackList),
	/// A `grid-column` / `grid-row` placement: the start and end `<grid-line>`.
	GridPlacement(GridLine, GridLine),
	/// `font-family` list.
	FontFamilies(CssShared<FontFamily>),
	/// Explicit group keywords in `font-variant-ligatures`.
	FontLigatures(Ligatures),
	/// OpenType `font-variation-settings` design coordinates, in cascade order.
	FontVariations(CssShared<([u8; 4], f32)>),
	/// An authored `font-style: oblique` angle, in degrees.
	FontOblique(f32),
	/// `content` items.
	Content(CssList<ContentItem>),
	/// `stroke-dasharray` lengths.
	Dashes(CssList<Length>),
	/// A `clip-path` basic shape and/or reference box.
	ClipPath(CssBox<ClipPath>),
	/// Identifier list (`will-change`).
	Idents(CssList<CssText>),
	/// Rgba list (`scrollbar-color`: thumb, track).
	Colors(CssList<Rgba>),
	/// A string (`list-style-type: "-"`).
	Str(CssText),
	/// One identifier of a registered property's
	/// [`Syntax::Ident`](crate::Syntax::Ident) list.
	Ident(&'static str),
	/// `contain-intrinsic-width`/`-height: auto <length> | auto none`: the
	/// size last laid out, else the length (`None` is `none`).
	Remembered(Option<Length>),
	/// A registrant's own typed value ([`crate::Native`]).
	Native(crate::NativeValue),
}

impl Value {
	/// The requested oblique angle, including the default for bare `oblique`.
	pub const fn oblique_angle(&self) -> Option<f32> {
		match self {
			Self::FontOblique(angle) => Some(*angle),
			Self::Keyword(Keyword::Oblique) => Some(14.0),
			_ => None,
		}
	}

	/// The CSS font stretch percentage represented by a font-stretch value.
	pub const fn font_stretch_percent(&self) -> f32 {
		match self {
			Self::Length(Length::Percent(p)) | Self::Percentage(p) => *p,
			Self::Keyword(Keyword::UltraCondensed) => 50.0,
			Self::Keyword(Keyword::ExtraCondensed) => 62.5,
			Self::Keyword(Keyword::Condensed) => 75.0,
			Self::Keyword(Keyword::SemiCondensed) => 87.5,
			Self::Keyword(Keyword::SemiExpanded) => 112.5,
			Self::Keyword(Keyword::Expanded) => 125.0,
			Self::Keyword(Keyword::ExtraExpanded) => 150.0,
			Self::Keyword(Keyword::UltraExpanded) => 200.0,
			_ => 100.0,
		}
	}

	/// The optional OpenType feature groups requested by a ligature variant.
	#[must_use]
	pub const fn ligatures(&self) -> Ligatures {
		match self {
			Self::FontLigatures(value) => *value,
			Self::Keyword(Keyword::None) => Ligatures::NONE,
			_ => Ligatures::from_bits(0),
		}
	}

	/// Whether a numeric font variant requests tabular numbers.
	pub fn tabular_nums(&self) -> bool {
		match self {
			Self::Keywords(list) => list.contains(&Keyword::TabularNums),
			Self::Keyword(k) => *k == Keyword::TabularNums,
			_ => false,
		}
	}

	/// The payload of a [`Value::Native`] of type `T`.
	#[must_use]
	pub fn native<T: crate::Native>(&self) -> Option<&T> {
		match self {
			Self::Native(value) => value.get(),
			_ => None,
		}
	}
}

/// A bare number; [`Property::coerce`] gives it the unit the property reads.
impl From<f32> for Value {
	fn from(v: f32) -> Self {
		Self::Number(v)
	}
}
/// A bare number; [`Property::coerce`] gives it the unit the property reads.
impl From<f64> for Value {
	fn from(v: f64) -> Self {
		Self::Number(v as f32)
	}
}
/// An integer; [`Property::coerce`] turns it into a number or length where the
/// property is not an integer one.
impl From<i32> for Value {
	fn from(v: i32) -> Self {
		Self::Integer(v)
	}
}
macro_rules! unsigned_number {
	($($ty:ty),+) => {$(
		impl From<$ty> for Value {
			fn from(n: $ty) -> Self {
				Self::Number(n as f32)
			}
		}
	)+};
}
unsigned_number!(u8, u16, u32, usize);

impl From<InsetRect> for Value {
	fn from(inset: InsetRect) -> Self {
		Self::ClipPath(CssBox::new(ClipPath {
			reference: ClipBox::Border,
			shape:     Some(ClipShape::Inset(inset)),
		}))
	}
}

impl From<Length> for Value {
	fn from(v: Length) -> Self {
		Self::Length(v)
	}
}
impl From<Keyword> for Value {
	fn from(v: Keyword) -> Self {
		Self::Keyword(v)
	}
}
impl From<CssWide> for Value {
	fn from(v: CssWide) -> Self {
		Self::Wide(v)
	}
}
impl From<Rgba> for Value {
	fn from(v: Rgba) -> Self {
		Self::Color(v)
	}
}
/// One time (`animation-delay`, `transition-duration`).
impl From<Duration> for Value {
	fn from(v: Duration) -> Self {
		Self::Times([v.as_secs_f32()].into())
	}
}
impl<const N: usize> From<[Transform; N]> for Value {
	fn from(v: [Transform; N]) -> Self {
		Self::Transforms(v.into())
	}
}
impl From<Transform> for Value {
	fn from(v: Transform) -> Self {
		Self::Transforms(v)
	}
}
impl From<FilterFn> for Value {
	fn from(v: FilterFn) -> Self {
		Self::Filters([v].into())
	}
}
impl From<Vec<FilterFn>> for Value {
	fn from(v: Vec<FilterFn>) -> Self {
		Self::Filters(v.into())
	}
}

/// One `<grid-line>` of a `grid-column` / `grid-row` placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridLine {
	/// `auto`.
	Auto,
	/// A line number; negative counts back from the end.
	Line(i16),
	/// `span n` tracks.
	Span(u16),
}

// ---------------------------------------------------------------------------
// Primitive parsers
// ---------------------------------------------------------------------------

/// Parses the next token as an identifier, lowercased.
pub fn ident_lower<'i>(input: &mut Parser<'i>) -> ResultAt<'i, String> {
	Ok(input.expect_ident()?.to_ascii_lowercase())
}

/// Parses one of `allowed` keywords.
pub fn keyword<'i>(input: &mut Parser<'i>, allowed: &[Keyword]) -> ResultAt<'i, Keyword> {
	let name = input.expect_ident()?;
	match matching_keyword(name, allowed) {
		Some(keyword) => Ok(keyword),
		None => reject!("error.unexpected_keyword", name = Text::Lowercase(name.clone())),
	}
}

/// Looks up a token spelling directly in a property's allowed keywords.
pub fn matching_keyword(name: &str, allowed: &[Keyword]) -> Option<Keyword> {
	allowed
		.iter()
		.copied()
		.find(|keyword| name.eq_ignore_ascii_case(keyword.name()))
}

/// Parses a plain number.
pub fn number<'i>(input: &mut Parser<'i>) -> ResultAt<'i, f32> {
	let token = input.next()?.clone();
	let value = match token {
		Token::Number { value, .. } => value,
		Token::Function(name) if is_math_fn(&name) => {
			let mut buf = [0u8; 64];
			let lower = crate::ascii_lower(&name, &mut buf).unwrap_or("");
			match input.parse_nested_block(|i| dim_math(TIME, lower, i))? {
				(value, false) => value,
				(_, true) => return reject!("error.expected_a_number_not_a_time"),
			}
		},
		t => return unexpected(t),
	};
	if !value.is_finite() {
		return reject!("error.number_must_be_finite");
	}
	Ok(value)
}

/// Parses a number or a percentage (as a fraction, `50%` is `0.5`).
pub fn number_or_percent<'i>(input: &mut Parser<'i>) -> ResultAt<'i, f32> {
	let token = input.next()?.clone();
	match token {
		Token::Number { value, .. } => Ok(value),
		Token::Percentage { unit_value, .. } => Ok(unit_value),
		t => unexpected(t),
	}
}

/// Parses an integer.
pub fn integer<'i>(input: &mut Parser<'i>) -> ResultAt<'i, i32> {
	Ok(input.expect_integer()?)
}

/// Maps a dimension unit to a length.
pub fn length_from_unit(value: f32, unit: &str, dpi: f32) -> Option<Length> {
	let mut lower = [0; 4];
	let bytes = lower.get_mut(..unit.len())?;
	bytes.copy_from_slice(unit.as_bytes());
	bytes.make_ascii_lowercase();
	Some(match &*bytes {
		b"px" => Length::Px(value),
		b"cm" => Length::Px(value * (dpi / 2.54)),
		b"mm" => Length::Px(value * (dpi / 25.4)),
		b"q" => Length::Px(value * (dpi / 101.6)),
		b"in" => Length::Px(value * dpi),
		b"pt" => Length::Px(value * (dpi / 72.0)),
		b"pc" => Length::Px(value * (dpi / 6.0)),
		b"em" => Length::Em(value),
		b"rem" => Length::Rem(value),
		b"ex" => Length::Ex(value),
		b"ch" => Length::Ch(value),
		b"cap" => Length::Cap(value),
		b"ic" => Length::Ic(value),
		b"lh" => Length::Lh(value),
		b"rlh" => Length::Rlh(value),
		b"vw" => Length::Vw(value),
		b"vh" => Length::Vh(value),
		b"vmin" => Length::Vmin(value),
		b"vmax" => Length::Vmax(value),
		b"vi" => Length::Vi(value),
		b"vb" => Length::Vb(value),
		_ => return None,
	})
}

/// Whether `name` is a math function we evaluate.
pub(crate) fn is_math_fn(name: &str) -> bool {
	["calc", "min", "max", "clamp"]
		.iter()
		.any(|f| name.eq_ignore_ascii_case(f))
}

/// Parses a `<length-percentage>`; `unitless` admits bare numbers as px (SVG).
pub fn length<'i>(input: &mut Parser<'i>, unitless: bool) -> ResultAt<'i, Length> {
	length_with_dpi(input, unitless, 96.0)
}

/// Parses a `<length-percentage>` resolving physical units at `dpi` dots per
/// inch.
pub fn length_with_dpi<'i>(
	input: &mut Parser<'i>,
	unitless: bool,
	dpi: f32,
) -> ResultAt<'i, Length> {
	let token = input.next()?.clone();
	length_token(input, token, unitless, dpi)
}

fn length_token<'i>(
	input: &mut Parser<'i>,
	token: Token<'i>,
	unitless: bool,
	dpi: f32,
) -> ResultAt<'i, Length> {
	match token {
		Token::Dimension { value, unit, .. } => match length_from_unit(value, &unit, dpi) {
			Some(l) => Ok(l),
			None => reject!("error.unsupported_length_unit", unit = unit),
		},
		Token::Percentage { unit_value, .. } => Ok(Length::Percent(unit_value * 100.0)),
		Token::Number { value, .. } if unitless || is_zero(value) => Ok(Length::Px(value)),
		Token::Function(name) if is_math_fn(&name) => {
			let calc = input.parse_nested_block(|i| math_fn_token_with_dpi(name, i, dpi))?;
			Ok(Length::from_calc(calc))
		},
		t => unexpected(t),
	}
}

/// Parses the arguments of `calc()` / `min()` / `max()` / `clamp()`.
pub fn math_fn<'i>(name: String, input: &mut Parser<'i>) -> ResultAt<'i, Calc> {
	math_fn_known(&name, input, &mut CalcContext { dpi: 96.0, operators: 0 })
		.unwrap_or_else(|| reject!("error.unsupported_math_function", name = name))
}

/// Parses the arguments of `calc()` / `min()` / `max()` / `clamp()` from a
/// function token, preserving the lowercased token name on error.
pub(crate) fn math_fn_token<'i>(name: CowRcStr<'i>, input: &mut Parser<'i>) -> ResultAt<'i, Calc> {
	math_fn_token_with_dpi(name, input, 96.0)
}

fn math_fn_token_with_dpi<'i>(
	name: CowRcStr<'i>,
	input: &mut Parser<'i>,
	dpi: f32,
) -> ResultAt<'i, Calc> {
	calc_function(name, input, &mut CalcContext { dpi, operators: 0 })
}

/// A chain of 512 terms has 511 binary operators. Nested functions, groups
/// and products all contribute to the same recursively processed tree.
const MAX_CALC_OPERATORS: usize = 511;

/// State shared by one whole math expression, however it nests.
struct CalcContext {
	dpi:       f32,
	operators: usize,
}

impl CalcContext {
	/// Counts one binary operator, failing past [`MAX_CALC_OPERATORS`].
	fn operator<'i>(&mut self) -> ResultAt<'i, ()> {
		self.operators += 1;
		if self.operators > MAX_CALC_OPERATORS {
			return Err(CssError::custom(Cause::Literal("too many operators in calculation")));
		}
		Ok(())
	}
}

fn calc_function<'i>(
	name: CowRcStr<'i>,
	input: &mut Parser<'i>,
	cx: &mut CalcContext,
) -> ResultAt<'i, Calc> {
	math_fn_known(&name, input, cx)
		.unwrap_or_else(|| reject!("error.unsupported_math_function", name = Text::Lowercase(name)))
}

fn math_fn_known<'i>(
	name: &str,
	input: &mut Parser<'i>,
	cx: &mut CalcContext,
) -> Option<ResultAt<'i, Calc>> {
	if name.eq_ignore_ascii_case("calc") {
		Some(calc_sum(input, cx))
	} else if name.eq_ignore_ascii_case("min") {
		Some(
			input
				.parse_comma_separated(|i| calc_sum(i, cx))
				.map(|items| Calc::Min(items.into())),
		)
	} else if name.eq_ignore_ascii_case("max") {
		Some(
			input
				.parse_comma_separated(|i| calc_sum(i, cx))
				.map(|items| Calc::Max(items.into())),
		)
	} else if name.eq_ignore_ascii_case("clamp") {
		Some((|| {
			let mut items = input.parse_comma_separated(|i| calc_sum(i, cx))?;
			if items.len() != 3 {
				return reject!("error.clamp_takes_three_arguments");
			}
			let max = items.pop().unwrap_or(Calc::Number(0.0));
			let value = items.pop().unwrap_or(Calc::Number(0.0));
			let min = items.pop().unwrap_or(Calc::Number(0.0));
			Ok(Calc::Max([min, Calc::Min([value, max].into())].into()))
		})())
	} else {
		None
	}
}

/// `<calc-sum>`.
fn calc_sum<'i>(input: &mut Parser<'i>, cx: &mut CalcContext) -> ResultAt<'i, Calc> {
	let mut acc = calc_product(input, cx)?;
	loop {
		let state = input.state();
		let token = input.next().ok().cloned();
		match token {
			Some(Token::Delim('+')) => {
				cx.operator()?;
				acc = Calc::Sum(CssBox::new(acc), CssBox::new(calc_product(input, cx)?));
			},
			Some(Token::Delim('-')) => {
				cx.operator()?;
				acc = Calc::Difference(CssBox::new(acc), CssBox::new(calc_product(input, cx)?));
			},
			_ => {
				input.reset(&state);
				return Ok(acc);
			},
		}
	}
}

/// `<calc-product>`.
fn calc_product<'i>(input: &mut Parser<'i>, cx: &mut CalcContext) -> ResultAt<'i, Calc> {
	let mut acc = calc_value(input, cx)?;
	loop {
		let state = input.state();
		let token = input.next().ok().cloned();
		match token {
			Some(Token::Delim('*')) => {
				cx.operator()?;
				acc = Calc::Product(CssBox::new(acc), CssBox::new(calc_value(input, cx)?));
			},
			Some(Token::Delim('/')) => {
				cx.operator()?;
				acc = Calc::Quotient(CssBox::new(acc), CssBox::new(calc_value(input, cx)?));
			},
			_ => {
				input.reset(&state);
				return Ok(acc);
			},
		}
	}
}

/// `<calc-value>`.
fn calc_value<'i>(input: &mut Parser<'i>, cx: &mut CalcContext) -> ResultAt<'i, Calc> {
	let token = input.next()?.clone();
	match token {
		Token::Number { value, .. } => Ok(Calc::Number(value)),
		Token::Dimension { value, unit, .. } => match length_from_unit(value, &unit, cx.dpi) {
			Some(l) => Ok(Calc::Leaf(l)),
			None => reject!("error.unsupported_length_unit_in_calc", unit = unit),
		},
		Token::Percentage { unit_value, .. } => Ok(Calc::Leaf(Length::Percent(unit_value * 100.0))),
		Token::ParenthesisBlock => input.parse_nested_block(|i| calc_sum(i, cx)),
		Token::Function(name) if is_math_fn(&name) => {
			input.parse_nested_block(|i| calc_function(name, i, cx))
		},
		t => unexpected(t),
	}
}

/// Parses an `<angle>` in degrees (unitless zero allowed; math functions over
/// angles and numbers fold at parse time, e.g. `calc(7 * 6deg)`).
pub fn angle<'i>(input: &mut Parser<'i>) -> ResultAt<'i, f32> {
	let token = input.next()?.clone();
	match token {
		Token::Dimension { .. } => angle_of(token),
		Token::Number { value, .. } if is_zero(value) => Ok(0.0),
		Token::Function(name) if is_math_fn(&name) => dim_fn(ANGLE, &name, input),
		t => unexpected(t),
	}
}

/// Degrees per unit of an `<angle>` dimension, shared by CSS and SVG.
pub fn angle_unit_degrees(unit: &str) -> Option<f32> {
	Some(if unit.eq_ignore_ascii_case("deg") {
		1.0
	} else if unit.eq_ignore_ascii_case("rad") {
		180.0 / std::f32::consts::PI
	} else if unit.eq_ignore_ascii_case("grad") {
		0.9
	} else if unit.eq_ignore_ascii_case("turn") {
		360.0
	} else {
		return None;
	})
}

fn angle_unit(unit: CowRcStr<'_>) -> ResultAt<'_, f32> {
	match angle_unit_degrees(&unit) {
		Some(factor) => Ok(factor),
		None => reject!("error.unsupported_angle_unit", unit = unit),
	}
}

/// Seconds per unit of a `<time>` dimension.
fn time_unit(unit: CowRcStr<'_>) -> ResultAt<'_, f32> {
	if unit.eq_ignore_ascii_case("s") {
		Ok(1.0)
	} else if unit.eq_ignore_ascii_case("ms") {
		Ok(0.001)
	} else {
		reject!("error.unsupported_time_unit", unit = unit)
	}
}

/// A dimension whose math functions fold at parse time ([`time`], [`angle`]).
#[derive(Clone, Copy)]
struct Dim {
	/// The type, for errors (`<time>`).
	name: &'static str,
	/// The factor from a unit to the canonical one (seconds, degrees).
	unit: for<'i> fn(CowRcStr<'i>) -> ResultAt<'i, f32>,
}

/// `<time>`, in seconds.
const TIME: Dim = Dim { name: "<time>", unit: time_unit };

/// `<angle>`, in degrees.
const ANGLE: Dim = Dim { name: "<angle>", unit: angle_unit };

/// Folds math function `name` (its `(` already read) to a value of `dim`.
fn dim_fn<'i>(dim: Dim, name: &str, input: &mut Parser<'i>) -> ResultAt<'i, f32> {
	let mut buf = [0u8; 64];
	let lower = crate::ascii_lower(name, &mut buf).unwrap_or("");
	match input.parse_nested_block(|i| dim_math(dim, lower, i))? {
		(value, true) => Ok(value),
		(_, false) => {
			reject!("error.math_function_does_not_resolve_to_a", detail = dim.name)
		},
	}
}

/// Parses a `<time>` in seconds (math functions over times and numbers fold
/// at parse time, e.g. `calc(2 * 30ms)`).
pub fn time<'i>(input: &mut Parser<'i>) -> ResultAt<'i, f32> {
	let token = input.next()?.clone();
	match token {
		Token::Dimension { value, unit, .. } => Ok(value * time_unit(unit)?),
		Token::Function(name) if is_math_fn(&name) => dim_fn(TIME, &name, input),
		t => unexpected(t),
	}
}

/// A folded math value: `(value, has_dim)` (in the dimension's canonical
/// unit, or a plain number).
type Folded = (f32, bool);

/// The arguments of a math function over values of `dim` and numbers.
fn dim_math<'i>(dim: Dim, name: &str, input: &mut Parser<'i>) -> ResultAt<'i, Folded> {
	let items = match name {
		"calc" => return dim_sum(dim, input),
		_ => input.parse_comma_separated(|i| dim_sum(dim, i))?,
	};
	let Some(&(_, is_dim)) = items.first() else {
		return reject!("error.empty_math_function");
	};
	if items.iter().any(|&(_, d)| d != is_dim) {
		return reject!("error.mixed_types_in_a_math_function", detail = dim.name);
	}
	let values = items.iter().map(|&(v, _)| v);
	let value = match (name, items.as_slice()) {
		("min", _) => values.fold(f32::INFINITY, f32::min),
		("max", _) => values.fold(f32::NEG_INFINITY, f32::max),
		("clamp", &[(lo, _), (v, _), (hi, _)]) => v.min(hi).max(lo),
		_ => {
			return Err(CssError::custom(Cause::MathFunction(dim.name, name.to_owned().into())));
		},
	};
	Ok((value, is_dim))
}

/// `<calc-sum>` over values of `dim` and numbers.
fn dim_sum<'i>(dim: Dim, input: &mut Parser<'i>) -> ResultAt<'i, Folded> {
	let (mut acc, is_dim) = dim_product(dim, input)?;
	loop {
		let state = input.state();
		let sign = match input.next().ok().cloned() {
			Some(Token::Delim('+')) => 1.0,
			Some(Token::Delim('-')) => -1.0,
			_ => {
				input.reset(&state);
				return Ok((acc, is_dim));
			},
		};
		let (value, d) = dim_product(dim, input)?;
		if d != is_dim {
			return reject!("error.cannot_add_a_and_a_number", detail = dim.name);
		}
		acc += sign * value;
	}
}

/// `<calc-product>` over values of `dim` and numbers.
fn dim_product<'i>(dim: Dim, input: &mut Parser<'i>) -> ResultAt<'i, Folded> {
	let (mut acc, mut is_dim) = dim_value(dim, input)?;
	loop {
		let state = input.state();
		let token = input.next().ok().cloned();
		match token {
			Some(Token::Delim('*')) => {
				let (value, d) = dim_value(dim, input)?;
				if d && is_dim {
					return reject!("error.cannot_multiply_two_s", detail = dim.name);
				}
				acc *= value;
				is_dim |= d;
			},
			Some(Token::Delim('/')) => {
				let (value, d) = dim_value(dim, input)?;
				if d || is_zero(value) {
					return reject!("error.invalid_divisor_in_a_calculation", detail = dim.name);
				}
				acc /= value;
			},
			_ => {
				input.reset(&state);
				return Ok((acc, is_dim));
			},
		}
	}
}

/// `<calc-value>` over values of `dim` and numbers.
fn dim_value<'i>(dim: Dim, input: &mut Parser<'i>) -> ResultAt<'i, Folded> {
	let token = input.next()?.clone();
	match token {
		Token::Number { value, .. } => Ok((value, false)),
		Token::Dimension { value, unit, .. } => Ok((value * (dim.unit)(unit)?, true)),
		Token::ParenthesisBlock => input.parse_nested_block(|i| dim_sum(dim, i)),
		Token::Function(name) if is_math_fn(&name) => {
			let mut buf = [0u8; 64];
			let lower = crate::ascii_lower(&name, &mut buf).unwrap_or("");
			input.parse_nested_block(|i| dim_math(dim, lower, i))
		},
		t => unexpected(t),
	}
}

/// Parses a color; `Ok(None)` is `currentColor`.
pub fn color_or_current<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Option<Rgba>> {
	Ok(abs_color_or_current(input)?.map(AbsColor::to_rgba))
}

/// Parses a color keeping its color space and `none` components (needed by
/// `color-mix()`); `Ok(None)` is `currentColor`.
fn abs_color_or_current<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Option<AbsColor>> {
	let token = input.next()?.clone();
	let srgb = match token {
		Token::Hash(v) | Token::IDHash(v) => match Rgba8::parse_hex(&v) {
			Some(c) => c.into(),
			None => return reject!("error.invalid_hex_color", v = v),
		},
		Token::Ident(name) => {
			if name.eq_ignore_ascii_case("currentcolor") {
				return Ok(None);
			}
			if name.eq_ignore_ascii_case("transparent") {
				Rgba::TRANSPARENT
			} else {
				match cssparser::color::parse_named_color(&name) {
					Ok((r, g, b)) => Rgb8::new(r, g, b).into(),
					Err(()) => return reject!("error.unknown_color", name = name),
				}
			}
		},
		Token::Function(name) => {
			if let Some(function) = ["rgb", "rgba", "hsl", "hsla", "oklab", "oklch"]
				.into_iter()
				.find(|function| name.eq_ignore_ascii_case(function))
			{
				return input
					.parse_nested_block(|i| color_function(function, i))
					.map(Some);
			}
			if name.eq_ignore_ascii_case("color-mix") {
				return input.parse_nested_block(color_mix_args).map(Some);
			}
			return reject!("error.unsupported_color_function", name = Text::Lowercase(name));
		},
		t => return unexpected(t),
	};
	Ok(Some(AbsColor::from_rgba(srgb)))
}

/// The arguments of a color function: its absolute form, or the relative
/// form `from <color> …` (CSS Color 5 §4) whose channels may name the
/// origin's (`r g b`, `h s l`, `l a b`, `l c h`, `alpha`) and compute on them.
fn color_function<'i>(name: &str, input: &mut Parser<'i>) -> ResultAt<'i, AbsColor> {
	if input
		.try_parse(|i| i.expect_ident_matching("from"))
		.is_err()
	{
		return match name {
			"rgb" | "rgba" => rgb_args(input).map(AbsColor::from_rgba),
			"hsl" | "hsla" => hsl_args(input).map(AbsColor::from_rgba),
			"oklab" => oklab_args(input),
			_ => oklch_args(input),
		};
	}
	let Some(origin) = abs_color_or_current(input)? else {
		return reject!("error.currentcolor_cannot_be_a_relative_color_s_origin");
	};
	let (space, names, scale, percent_refs) = match name {
		// Channel keywords carry the units the channels are written in.
		"rgb" | "rgba" => (Space::Srgb, ["r", "g", "b"], 255.0, [255.0; 3]),
		"hsl" | "hsla" => (Space::Hsl, ["h", "s", "l"], 100.0, [0.0, 100.0, 100.0]),
		"oklab" => (Space::Oklab, ["l", "a", "b"], 1.0, [1.0, 0.4, 0.4]),
		_ => (Space::Oklch, ["l", "c", "h"], 1.0, [1.0, 0.4, 0.0]),
	};
	let origin = origin.convert(space);
	let hue = space.hue_index();
	// Missing origin components read as zero through their keywords; hues
	// are degrees, every other channel is scaled to its written units.
	let mut values = [0.0_f32; 4];
	for (i, component) in origin.components.iter().enumerate() {
		let v = component.unwrap_or(0.0);
		values[i] = if hue == Some(i) { v } else { v * scale };
	}
	values[3] = origin.alpha.unwrap_or(0.0);
	let env = ChannelEnv { names, values };
	let mut components = [None; 3];
	for (i, slot) in components.iter_mut().enumerate() {
		let channel = relative_channel(input, &env, percent_refs[i], hue == Some(i))?;
		*slot = channel.map(|v| if hue == Some(i) { v } else { v / scale });
	}
	// Unlike an absolute color's, an omitted alpha is the origin's.
	let alpha = if input.is_exhausted() {
		origin.alpha
	} else {
		input.expect_delim('/')?;
		relative_channel(input, &env, 1.0, false)?.map(|a| a.clamp(0.0, 1.0))
	};
	let clamp = |c: Option<f32>, lo: f32, hi: f32| c.map(|v| v.clamp(lo, hi));
	let components = match space {
		Space::Srgb => components.map(|c| clamp(c, 0.0, 1.0)),
		Space::Hsl => [components[0], clamp(components[1], 0.0, 1.0), clamp(components[2], 0.0, 1.0)],
		Space::Oklab => [clamp(components[0], 0.0, 1.0), components[1], components[2]],
		_ => {
			[clamp(components[0], 0.0, 1.0), clamp(components[1], 0.0, f32::INFINITY), components[2]]
		},
	};
	Ok(AbsColor { space, components, alpha })
}

/// What a relative color's channel keywords stand for: the origin's channels
/// in the function's written units and its alpha.
struct ChannelEnv {
	/// The three channel keywords.
	names:  [&'static str; 3],
	/// Their values, then `alpha`.
	values: [f32; 4],
}

impl ChannelEnv {
	/// The value a keyword stands for.
	fn get(&self, name: &str) -> Option<f32> {
		if name.eq_ignore_ascii_case("alpha") {
			return Some(self.values[3]);
		}
		self
			.names
			.iter()
			.position(|n| name.eq_ignore_ascii_case(n))
			.map(|i| self.values[i])
	}
}

/// One channel of a relative color: `none`, a keyword, a number, a
/// percentage of `percent_ref`, an angle when `hue`, or a math function over
/// those.
fn relative_channel<'i>(
	input: &mut Parser<'i>,
	env: &ChannelEnv,
	percent_ref: f32,
	hue: bool,
) -> ResultAt<'i, Option<f32>> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(None);
	}
	scalar_value(input, env, percent_ref, hue).map(Some)
}

/// `<calc-value>` over numbers and channel keywords.
fn scalar_value<'i>(
	input: &mut Parser<'i>,
	env: &ChannelEnv,
	percent_ref: f32,
	hue: bool,
) -> ResultAt<'i, f32> {
	let token = input.next()?.clone();
	match token {
		Token::Number { value, .. } => Ok(value),
		Token::Percentage { unit_value, .. } => Ok(unit_value * percent_ref),
		Token::Dimension { .. } if hue => angle_of(token),
		Token::Ident(name) => match env.get(&name) {
			Some(v) => Ok(v),
			None => reject!("error.unknown_channel_keyword", name = name),
		},
		Token::ParenthesisBlock => input.parse_nested_block(|i| scalar_sum(i, env, percent_ref, hue)),
		Token::Function(name) if is_math_fn(&name) => {
			let mut buf = [0u8; 64];
			let lower = crate::ascii_lower(&name, &mut buf).unwrap_or("");
			input.parse_nested_block(|i| scalar_math(lower, i, env, percent_ref, hue))
		},
		t => unexpected(t),
	}
}

/// An `<angle>` dimension token in degrees.
fn angle_of(token: Token<'_>) -> ResultAt<'_, f32> {
	match token {
		Token::Dimension { value, unit, .. } => Ok(value * angle_unit(unit)?),
		t => unexpected(t),
	}
}

/// The arguments of a math function over channel values.
fn scalar_math<'i>(
	name: &str,
	input: &mut Parser<'i>,
	env: &ChannelEnv,
	percent_ref: f32,
	hue: bool,
) -> ResultAt<'i, f32> {
	if name == "calc" {
		return scalar_sum(input, env, percent_ref, hue);
	}
	let items = input.parse_comma_separated(|i| scalar_sum(i, env, percent_ref, hue))?;
	match (name, items.as_slice()) {
		("min", [_, ..]) => Ok(items.iter().copied().fold(f32::INFINITY, f32::min)),
		("max", [_, ..]) => Ok(items.iter().copied().fold(f32::NEG_INFINITY, f32::max)),
		("clamp", &[lo, v, hi]) => Ok(v.min(hi).max(lo)),
		_ => reject!("error.invalid_arguments_to", name = name.to_owned()),
	}
}

/// `<calc-sum>` over channel values.
fn scalar_sum<'i>(
	input: &mut Parser<'i>,
	env: &ChannelEnv,
	percent_ref: f32,
	hue: bool,
) -> ResultAt<'i, f32> {
	let mut acc = scalar_product(input, env, percent_ref, hue)?;
	loop {
		let state = input.state();
		let sign = match input.next().ok().cloned() {
			Some(Token::Delim('+')) => 1.0,
			Some(Token::Delim('-')) => -1.0,
			_ => {
				input.reset(&state);
				return Ok(acc);
			},
		};
		acc += sign * scalar_product(input, env, percent_ref, hue)?;
	}
}

/// `<calc-product>` over channel values.
fn scalar_product<'i>(
	input: &mut Parser<'i>,
	env: &ChannelEnv,
	percent_ref: f32,
	hue: bool,
) -> ResultAt<'i, f32> {
	let mut acc = scalar_value(input, env, percent_ref, hue)?;
	loop {
		let state = input.state();
		match input.next().ok().cloned() {
			Some(Token::Delim('*')) => acc *= scalar_value(input, env, percent_ref, hue)?,
			Some(Token::Delim('/')) => {
				let divisor = scalar_value(input, env, percent_ref, hue)?;
				if is_zero(divisor) {
					return reject!("error.division_by_zero_in_a_color_channel");
				}
				acc /= divisor;
			},
			_ => {
				input.reset(&state);
				return Ok(acc);
			},
		}
	}
}

/// Parses a concrete color (`currentColor` rejected).
pub fn color<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Rgba> {
	match color_or_current(input)? {
		Some(c) => Ok(c),
		None => reject!("error.currentcolor_is_not_allowed_here"),
	}
}

/// Parses an optional separator between color channels; returns whether it was
/// a comma.
fn channel_separator(input: &mut Parser<'_>) -> bool {
	input.try_parse(|i| i.expect_comma()).is_ok()
}

/// Parses the alpha channel after `,` or `/`, if any.
fn alpha_channel<'i>(input: &mut Parser<'i>, legacy: bool) -> ResultAt<'i, f32> {
	if input.is_exhausted() {
		return Ok(1.0);
	}
	if legacy {
		input.expect_comma()?;
	} else {
		input.expect_delim('/')?;
	}
	Ok(number_or_percent(input)?.clamp(0.0, 1.0))
}

/// `rgb()` / `rgba()` arguments (legacy comma and modern space syntax).
fn rgb_args<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Rgba> {
	let mut channels = [0.0_f32; 3];
	let mut legacy = false;
	let mut percent = false;
	for (index, slot) in channels.iter_mut().enumerate() {
		if index > 0 {
			let comma = channel_separator(input);
			if index == 1 {
				legacy = comma;
			} else if comma != legacy {
				return reject!("error.mixed_separators_in_rgb");
			}
		}
		let token = input.next()?.clone();
		let is_percent = matches!(token, Token::Percentage { .. });
		if index == 0 {
			percent = is_percent;
		} else if legacy && percent != is_percent {
			return unexpected(token);
		}
		*slot = match token {
			Token::Number { value, .. } => value / 255.0,
			Token::Percentage { unit_value, .. } => unit_value,
			t => return unexpected(t),
		}
		.clamp(0.0, 1.0);
	}
	let a = alpha_channel(input, legacy)?;
	Ok(Rgba::new(channels[0], channels[1], channels[2], a))
}

/// One modern-syntax color component: `none` (missing), a number, a
/// percentage scaled so `100%` is `percent_ref`, or (when `hue`) an angle in
/// degrees.
fn modern_component<'i>(
	input: &mut Parser<'i>,
	percent_ref: f32,
	hue: bool,
) -> ResultAt<'i, Option<f32>> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(None);
	}
	if hue {
		return input.try_parse(angle).or_else(|_| number(input)).map(Some);
	}
	let token = input.next()?.clone();
	match token {
		Token::Number { value, .. } => Ok(Some(value)),
		Token::Percentage { unit_value, .. } => Ok(Some(unit_value * percent_ref)),
		t => unexpected(t),
	}
}

/// Parses the optional `/ <alpha-value> | none` tail of a modern color
/// function; absent alpha is opaque.
fn modern_alpha<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Option<f32>> {
	if input.is_exhausted() {
		return Ok(Some(1.0));
	}
	input.expect_delim('/')?;
	Ok(modern_component(input, 1.0, false)?.map(|a| a.clamp(0.0, 1.0)))
}

/// `oklab()` arguments: `L a b [/ alpha]` (`100%` is `1` for `L`, `0.4` for
/// `a`/`b`).
fn oklab_args<'i>(input: &mut Parser<'i>) -> ResultAt<'i, AbsColor> {
	let l = modern_component(input, 1.0, false)?.map(|l| l.clamp(0.0, 1.0));
	let a = modern_component(input, 0.4, false)?;
	let b = modern_component(input, 0.4, false)?;
	let alpha = modern_alpha(input)?;
	Ok(AbsColor { space: Space::Oklab, components: [l, a, b], alpha })
}

/// `oklch()` arguments: `L C H [/ alpha]` (`100%` is `1` for `L`, `0.4` for
/// `C`).
fn oklch_args<'i>(input: &mut Parser<'i>) -> ResultAt<'i, AbsColor> {
	let l = modern_component(input, 1.0, false)?.map(|l| l.clamp(0.0, 1.0));
	let c = modern_component(input, 0.4, false)?.map(|c| c.max(0.0));
	let h = modern_component(input, 0.0, true)?;
	let alpha = modern_alpha(input)?;
	Ok(AbsColor { space: Space::Oklch, components: [l, c, h], alpha })
}

/// `color-mix()` arguments: `in <space> [<hue-method> hue]?, <color> <pct>?,
/// <color> <pct>?`.
fn color_mix_args<'i>(input: &mut Parser<'i>) -> ResultAt<'i, AbsColor> {
	input.expect_ident_matching("in")?;
	let name = ident_lower(input)?;
	let Some(space) = Space::from_name(&name) else {
		return reject!("error.unsupported_color_mix_color_space", name = name);
	};
	let hue_method = if space.hue_index().is_some() {
		input
			.try_parse(hue_interpolation_method)
			.unwrap_or_default()
	} else {
		HueMethod::Shorter
	};
	input.expect_comma()?;
	let (first, p1) = mix_operand(input)?;
	input.expect_comma()?;
	let (second, p2) = mix_operand(input)?;
	match color::mix(space, hue_method, first, p1, second, p2) {
		Some(mixed) => Ok(mixed),
		None => reject!("error.color_mix_percentages_must_not_both_be_zero"),
	}
}

/// `[shorter | longer | increasing | decreasing] hue`.
fn hue_interpolation_method<'i>(input: &mut Parser<'i>) -> ResultAt<'i, HueMethod> {
	let name = input.expect_ident_cloned()?;
	let mut buf = [0u8; 64];
	let method = match crate::ascii_lower(&name, &mut buf) {
		Some("shorter") => HueMethod::Shorter,
		Some("longer") => HueMethod::Longer,
		Some("increasing") => HueMethod::Increasing,
		Some("decreasing") => HueMethod::Decreasing,
		_ => return reject!("error.unexpected_in_color_mix", other = Text::Lowercase(name)),
	};
	input.expect_ident_matching("hue")?;
	Ok(method)
}

/// One `color-mix()` operand: a color and an optional percentage (either
/// order), the percentage as a fraction in `0..=1`.
fn mix_operand<'i>(input: &mut Parser<'i>) -> ResultAt<'i, (AbsColor, Option<f32>)> {
	let before = input.try_parse(mix_percentage).ok();
	let Some(color) = abs_color_or_current(input)? else {
		return reject!("error.currentcolor_is_not_supported_in_color_mix");
	};
	let percentage = match before {
		Some(p) => Some(p),
		None => input.try_parse(mix_percentage).ok(),
	};
	Ok((color, percentage))
}

/// A `color-mix()` percentage in `0%..=100%`, as a fraction.
fn mix_percentage<'i>(input: &mut Parser<'i>) -> ResultAt<'i, f32> {
	let p = input.expect_percentage()?;
	if (0.0..=1.0).contains(&p) {
		Ok(p)
	} else {
		reject!("error.color_mix_percentage_out_of_range")
	}
}

/// `hsl()` / `hsla()` arguments.
fn hsl_args<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Rgba> {
	let token = input.next()?.clone();
	let hue = match token {
		Token::Number { value, .. } => value,
		Token::Dimension { value, unit, .. } if unit.eq_ignore_ascii_case("deg") => value,
		t => return unexpected(t),
	};
	let legacy = channel_separator(input);
	let s = input.expect_percentage()?.clamp(0.0, 1.0);
	if channel_separator(input) != legacy {
		return reject!("error.mixed_separators_in_hsl");
	}
	let l = input.expect_percentage()?.clamp(0.0, 1.0);
	let a = alpha_channel(input, legacy)?;
	let hsl = Hsl([f64::from(hue), f64::from(s), f64::from(l)]);
	Ok(Rgba::from_srgb(Srgb::from(hsl), a))
}

/// Horizontal or vertical keyword component of a position.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
	/// `left`.
	Left,
	/// `right`.
	Right,
	/// `top`.
	Top,
	/// `bottom`.
	Bottom,
	/// `center`.
	Center,
}

/// A raw position component.
enum PosPart {
	/// A keyword.
	Edge(Edge),
	/// A length.
	Len(Length),
}

/// Parses one position component.
fn pos_part<'i>(input: &mut Parser<'i>, unitless: bool, dpi: f32) -> ResultAt<'i, PosPart> {
	if let Ok(name) = input.try_parse(|i| i.expect_ident_cloned()) {
		let edge = if name.eq_ignore_ascii_case("left") {
			Edge::Left
		} else if name.eq_ignore_ascii_case("right") {
			Edge::Right
		} else if name.eq_ignore_ascii_case("top") {
			Edge::Top
		} else if name.eq_ignore_ascii_case("bottom") {
			Edge::Bottom
		} else if name.eq_ignore_ascii_case("center") {
			Edge::Center
		} else {
			return reject!("error.unexpected_in_position", name = Text::Lowercase(name));
		};
		return Ok(PosPart::Edge(edge));
	}
	length_with_dpi(input, unitless, dpi).map(PosPart::Len)
}

/// Converts an edge keyword to a percentage.
const fn edge_percent(edge: Edge) -> Length {
	match edge {
		Edge::Left | Edge::Top => Length::Percent(0.0),
		Edge::Right | Edge::Bottom => Length::Percent(100.0),
		Edge::Center => Length::Percent(50.0),
	}
}

/// `100% - offset` (or `offset`) for four-value positions.
fn offset_from(edge: Edge, offset: Length) -> Length {
	match edge {
		Edge::Right | Edge::Bottom => Length::from_calc(Calc::Difference(
			CssBox::new(Calc::Leaf(Length::Percent(100.0))),
			CssBox::new(offset.into_calc()),
		)),
		_ => offset,
	}
}

/// Parses a `<position>` (one, two or four components).
pub fn position<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Position> {
	position_with_units(input, false, 96.0)
}

/// Parses the basic-shape position grammar, including a single edge offset.
pub fn shape_position<'i>(input: &mut Parser<'i>, dpi: f32) -> ResultAt<'i, Position> {
	parse_position(input, false, dpi, true)
}

/// Parses a `<position>` resolving physical units at `dpi` dots per inch.
pub fn position_with_units<'i>(
	input: &mut Parser<'i>,
	unitless: bool,
	dpi: f32,
) -> ResultAt<'i, Position> {
	parse_position(input, unitless, dpi, false)
}

fn parse_position<'i>(
	input: &mut Parser<'i>,
	unitless: bool,
	dpi: f32,
	three_values: bool,
) -> ResultAt<'i, Position> {
	let mut parts = [const { None }; 4];
	for part in &mut parts {
		let Ok(value) = input.try_parse(|i| pos_part(i, unitless, dpi)) else {
			break;
		};
		*part = Some(value);
	}
	let is_vertical = |p: &PosPart| matches!(p, PosPart::Edge(Edge::Top | Edge::Bottom));
	let is_horizontal = |p: &PosPart| matches!(p, PosPart::Edge(Edge::Left | Edge::Right));
	let to_len = |p: PosPart| match p {
		PosPart::Edge(e) => edge_percent(e),
		PosPart::Len(l) => l,
	};
	match parts {
		[Some(p), None, None, None] => {
			if is_vertical(&p) {
				Ok(Position { x: Length::Percent(50.0), y: to_len(p) })
			} else {
				Ok(Position { x: to_len(p), y: Length::Percent(50.0) })
			}
		},
		[Some(a), Some(b), None, None] => {
			if !is_vertical(&a) && !is_horizontal(&b) {
				Ok(Position { x: to_len(a), y: to_len(b) })
			} else if matches!((&a, &b), (PosPart::Edge(_), PosPart::Edge(_)))
				&& !is_horizontal(&a)
				&& !is_vertical(&b)
			{
				Ok(Position { x: to_len(b), y: to_len(a) })
			} else {
				reject!("error.expected_a_position")
			}
		},
		[Some(a), Some(b), Some(c), None] if three_values => {
			let (offset_edge, offset, other) = match (a, b, c) {
				(PosPart::Edge(a), PosPart::Len(b), PosPart::Edge(c)) => (a, b, c),
				(PosPart::Edge(a), PosPart::Edge(b), PosPart::Len(c)) => (b, c, a),
				_ => return reject!("error.expected_a_position"),
			};
			match (offset_edge, other) {
				(Edge::Left | Edge::Right, Edge::Top | Edge::Bottom | Edge::Center) => {
					Ok(Position { x: offset_from(offset_edge, offset), y: edge_percent(other) })
				},
				(Edge::Top | Edge::Bottom, Edge::Left | Edge::Right | Edge::Center) => {
					Ok(Position { x: edge_percent(other), y: offset_from(offset_edge, offset) })
				},
				_ => reject!("error.expected_a_position"),
			}
		},
		[
			Some(PosPart::Edge(e1)),
			Some(PosPart::Len(o1)),
			Some(PosPart::Edge(e2)),
			Some(PosPart::Len(o2)),
		] => {
			let (hx, ox, vy, oy) = match (e1, e2) {
				(Edge::Left | Edge::Right, Edge::Top | Edge::Bottom) => (e1, o1, e2, o2),
				(Edge::Top | Edge::Bottom, Edge::Left | Edge::Right) => (e2, o2, e1, o1),
				_ => return reject!("error.invalid_four_value_position"),
			};
			Ok(Position { x: offset_from(hx, ox), y: offset_from(vy, oy) })
		},
		[None, ..] => reject!("error.expected_a_position"),
		[_, _, _, Some(_)] => reject!("error.invalid_four_value_position"),
		_ => reject!("error.three_value_positions_are_not_supported"),
	}
}

/// Parses a `url()` token.
pub fn url<'i>(input: &mut Parser<'i>) -> ResultAt<'i, String> {
	Ok(input.expect_url()?.to_string())
}

/// Parses an `<image>` (including `none`).
pub fn image<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Image> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Image::None);
	}
	if let Ok(u) = input.try_parse(url) {
		return Ok(Image::Url(u.into()));
	}
	let raw_name = input.expect_function()?.clone();
	let mut buf = [0u8; 64];
	let lower = crate::ascii_lower(&raw_name, &mut buf);
	match lower {
		Some("linear-gradient") => input.parse_nested_block(|i| linear_gradient(i, false)),
		Some("repeating-linear-gradient") => input.parse_nested_block(|i| linear_gradient(i, true)),
		Some("radial-gradient") => input.parse_nested_block(|i| radial_gradient(i, false)),
		Some("repeating-radial-gradient") => input.parse_nested_block(|i| radial_gradient(i, true)),
		Some("conic-gradient") => input.parse_nested_block(|i| conic_gradient(i, false)),
		Some("repeating-conic-gradient") => input.parse_nested_block(|i| conic_gradient(i, true)),
		Some("paint") => input.parse_nested_block(paint),
		_ => {
			let owned;
			let lookup = if let Some(s) = lower {
				s
			} else {
				owned = raw_name.to_ascii_lowercase();
				&owned
			};
			match crate::functions::image_fn(lookup) {
				Some((id, parse)) => {
					let args = input
						.parse_nested_block(|i| parse(i).map_err(|error| error.into::<Cause<'i>>()))?;
					Ok(Image::Registered { id, args: args.into() })
				},
				None => reject!("error.unsupported_image_function", name = Text::Lowercase(raw_name)),
			}
		},
	}
}

/// Parses `paint()`'s arguments: a registered paint source's name, then
/// comma-separated numbers, lengths, colors, strings or URLs.
fn paint<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Image> {
	let raw_name = input.expect_ident()?.clone();
	let mut buf = [0u8; 64];
	let owned;
	let lookup = if let Some(s) = crate::ascii_lower(&raw_name, &mut buf) {
		s
	} else {
		owned = raw_name.to_ascii_lowercase();
		&owned
	};
	let Some(source) = crate::functions::paint_source(lookup) else {
		return reject!("error.unknown_paint_source", name = Text::Lowercase(raw_name));
	};
	let mut args = Vec::new();
	while input.try_parse(|i| i.expect_comma()).is_ok() {
		args.push(paint_arg(input)?);
	}
	Ok(Image::Paint { source, args: args.into() })
}

/// One `paint()` argument.
fn paint_arg<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(n) = input.try_parse(number) {
		return Ok(Value::Number(n));
	}
	if let Ok(l) = input.try_parse(|i| length(i, false)) {
		return Ok(Value::Length(l));
	}
	if let Ok(c) = input.try_parse(color_or_current) {
		return Ok(c.map_or(Value::Keyword(Keyword::CurrentColor), Value::Color));
	}
	if let Ok(u) = input.try_parse(url) {
		return Ok(Value::Url(u.into()));
	}
	let text: &str = input.expect_string()?;
	Ok(Value::Str(text.into()))
}

/// Parses the color stop list (after the optional prelude).
pub fn color_stops<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Vec<ColorStop>> {
	stop_list(input, |i| length(i, false))
}

/// Parses a color stop list whose stop positions `place` reads.
fn stop_list<'i>(
	input: &mut Parser<'i>,
	place: fn(&mut Parser<'i>) -> ResultAt<'i, Length>,
) -> ResultAt<'i, Vec<ColorStop>> {
	let mut stops = Vec::new();
	loop {
		let color = color(input)?;
		let first = input.try_parse(place).ok();
		let second = if first.is_some() {
			input.try_parse(place).ok()
		} else {
			None
		};
		stops.push(ColorStop { color, position: first });
		if let Some(p) = second {
			stops.push(ColorStop { color, position: Some(p) });
		}
		if input.is_exhausted() {
			break;
		}
		input.expect_comma()?;
	}
	if stops.len() < 2 {
		return reject!("error.a_gradient_needs_at_least_two_color_stops");
	}
	Ok(stops)
}

/// Parses `to <side-or-corner>`.
fn linear_to<'i>(input: &mut Parser<'i>) -> ResultAt<'i, LinearDirection> {
	input.expect_ident_matching("to")?;
	let mut horizontal = None;
	let mut vertical = None;
	for _ in 0..2 {
		let before = input.state();
		let Ok(name) = input.try_parse(|i| i.expect_ident_cloned()) else {
			break;
		};
		let mut buf = [0u8; 64];
		match crate::ascii_lower(&name, &mut buf) {
			Some("in") => {
				input.reset(&before);
				break;
			},
			Some("left") if horizontal.is_none() => horizontal = Some(false),
			Some("right") if horizontal.is_none() => horizontal = Some(true),
			Some("top") if vertical.is_none() => vertical = Some(false),
			Some("bottom") if vertical.is_none() => vertical = Some(true),
			_ => {
				return reject!("error.unexpected_in_gradient_direction", name = Text::Lowercase(name));
			},
		}
	}
	Ok(match (horizontal, vertical) {
		(Some(right), Some(bottom)) => LinearDirection::Corner { right, bottom },
		(Some(true), None) => LinearDirection::Angle(90.0),
		(Some(false), None) => LinearDirection::Angle(270.0),
		(None, Some(false)) => LinearDirection::Angle(0.0),
		(None, Some(true)) => LinearDirection::Angle(180.0),
		(None, None) => return reject!("error.to_needs_a_side_or_corner"),
	})
}

fn gradient_interpolation<'i>(input: &mut Parser<'i>) -> ResultAt<'i, GradientInterpolation> {
	input.expect_ident_matching("in")?;
	let space = input.expect_ident_cloned()?;
	if space.eq_ignore_ascii_case("srgb") {
		Ok(GradientInterpolation::Srgb)
	} else if space.eq_ignore_ascii_case("srgb-linear") {
		Ok(GradientInterpolation::LinearSrgb)
	} else {
		unexpected(Token::Ident(space))
	}
}

// A color interpolation clause may precede or follow the geometry. Only a
// present clause or geometry needs the separator before the first stop.
fn gradient_prelude<'i, T>(
	input: &mut Parser<'i>,
	geometry: impl FnOnce(&mut Parser<'i>) -> ResultAt<'i, T>,
) -> ResultAt<'i, (Option<T>, GradientInterpolation)> {
	let before = input.try_parse(gradient_interpolation).ok();
	let geometry = input.try_parse(geometry).ok();
	let interpolation = before.or_else(|| {
		geometry.as_ref()?;
		input.try_parse(gradient_interpolation).ok()
	});
	if geometry.is_some() || interpolation.is_some() {
		input.expect_comma()?;
	}
	Ok((geometry, interpolation.unwrap_or_default()))
}

/// `linear-gradient()` arguments.
fn linear_gradient<'i>(input: &mut Parser<'i>, repeating: bool) -> ResultAt<'i, Image> {
	let (direction, interpolation) = gradient_prelude(input, |i| {
		i.try_parse(angle)
			.map(LinearDirection::Angle)
			.or_else(|_| linear_to(i))
	})?;
	let direction = direction.unwrap_or(LinearDirection::Angle(180.0));
	let stops = color_stops(input)?.into();
	Ok(Image::Linear(LinearGradient { direction, stops, repeating, interpolation }))
}

/// Parses `[shape || size] [at position]`.
fn radial_prelude<'i>(input: &mut Parser<'i>) -> ResultAt<'i, (RadialShape, RadialSize, Position)> {
	let mut shape = None;
	let mut extent = None;
	let mut lengths: [Option<Length>; 2] = [None, None];
	let mut length_count = 0usize;
	let mut center = None;
	let mut any = false;
	loop {
		let before = input.state();
		if let Ok(name) = input.try_parse(|i| i.expect_ident_cloned()) {
			let mut buf = [0u8; 64];
			let lower = crate::ascii_lower(&name, &mut buf);
			if lower == Some("in") {
				input.reset(&before);
				break;
			}
			any = true;
			match lower {
				Some("circle") => shape = Some(RadialShape::Circle),
				Some("ellipse") => shape = Some(RadialShape::Ellipse),
				Some("closest-side") => extent = Some(RadialSize::ClosestSide),
				Some("closest-corner") => extent = Some(RadialSize::ClosestCorner),
				Some("farthest-side") => extent = Some(RadialSize::FarthestSide),
				Some("farthest-corner") => extent = Some(RadialSize::FarthestCorner),
				Some("at") => {
					center = Some(position(input)?);
					break;
				},
				_ => {
					return reject!("error.unexpected_in_radial_gradient", name = Text::Lowercase(name));
				},
			}
			continue;
		}
		if length_count < 2
			&& let Ok(l) = input.try_parse(|i| length(i, false))
		{
			any = true;
			lengths[length_count] = Some(l);
			length_count += 1;
			continue;
		}
		break;
	}
	if !any {
		return reject!("error.no_radial_gradient_prelude");
	}
	let shape = shape.unwrap_or(if length_count == 1 {
		RadialShape::Circle
	} else {
		RadialShape::Ellipse
	});
	let size = match (extent, lengths) {
		(Some(e), [None, None]) => e,
		(None, [None, None]) => RadialSize::FarthestCorner,
		(None, [Some(r), None]) if shape == RadialShape::Circle => RadialSize::Circle(r),
		(None, [Some(rx), Some(ry)]) if shape == RadialShape::Ellipse => RadialSize::Ellipse(rx, ry),
		_ => return reject!("error.invalid_radial_gradient_size"),
	};
	Ok((shape, size, center.unwrap_or_else(Position::center)))
}

/// `radial-gradient()` arguments.
fn radial_gradient<'i>(input: &mut Parser<'i>, repeating: bool) -> ResultAt<'i, Image> {
	let (geometry, interpolation) = gradient_prelude(input, radial_prelude)?;
	let (shape, size, position) = geometry
		.unwrap_or_else(|| (RadialShape::Ellipse, RadialSize::FarthestCorner, Position::center()));
	let stops = color_stops(input)?.into();
	Ok(Image::Radial(RadialGradient { shape, size, position, stops, repeating, interpolation }))
}

/// Parses `[from <angle>] [at <position>]`.
fn conic_prelude<'i>(input: &mut Parser<'i>) -> ResultAt<'i, (f32, Position)> {
	let from = input
		.try_parse(|i| {
			i.expect_ident_matching("from")?;
			angle(i)
		})
		.ok();
	let center = input
		.try_parse(|i| {
			i.expect_ident_matching("at")?;
			position(i)
		})
		.ok();
	if from.is_none() && center.is_none() {
		return reject!("error.no_conic_gradient_prelude");
	}
	Ok((from.unwrap_or(0.0), center.unwrap_or_else(Position::center)))
}

/// A conic stop's position: an `<angle>` or a `<percentage>`, as a percentage
/// of a turn.
fn turn_position<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Length> {
	if let Ok(deg) = input.try_parse(angle) {
		return Ok(Length::Percent(deg / 3.6));
	}
	match length(input, false)? {
		Length::Percent(p) => Ok(Length::Percent(p)),
		_ => reject!("error.a_conic_gradient_stop_takes_an_angle_or"),
	}
}

/// `conic-gradient()` arguments.
fn conic_gradient<'i>(input: &mut Parser<'i>, repeating: bool) -> ResultAt<'i, Image> {
	let (geometry, interpolation) = gradient_prelude(input, conic_prelude)?;
	let (from, position) = geometry.unwrap_or_else(|| (0.0, Position::center()));
	let stops = stop_list(input, turn_position)?.into();
	Ok(Image::Conic(ConicGradient { from, position, stops, repeating, interpolation }))
}

/// Parses one `background-size` layer.
pub fn bg_size<'i>(input: &mut Parser<'i>) -> ResultAt<'i, BgSize> {
	let auto_or_len = |i: &mut Parser<'i>| -> ResultAt<'i, Option<Length>> {
		if i.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
			return Ok(None);
		}
		length(i, false).map(Some)
	};
	if let Ok(name) = input.try_parse(|i| i.expect_ident_cloned()) {
		let mut buf = [0u8; 64];
		match crate::ascii_lower(&name, &mut buf) {
			Some("cover") => return Ok(BgSize::Cover),
			Some("contain") => return Ok(BgSize::Contain),
			Some("auto") => {},
			_ => {
				return reject!("error.unexpected_in_background_size", name = Text::Lowercase(name));
			},
		}
		let h = input.try_parse(auto_or_len).unwrap_or(None);
		return Ok(BgSize::Explicit(None, h));
	}
	let w = length(input, false)?;
	let h = input.try_parse(auto_or_len).unwrap_or(None);
	Ok(BgSize::Explicit(Some(w), h))
}

/// Parses a repeat keyword.
fn repeat_style(name: &str) -> Option<RepeatStyle> {
	Some(match name {
		"repeat" => RepeatStyle::Repeat,
		"no-repeat" => RepeatStyle::NoRepeat,
		"space" => RepeatStyle::Space,
		"round" => RepeatStyle::Round,
		_ => return None,
	})
}

/// Parses one `background-repeat` layer.
pub fn bg_repeat<'i>(input: &mut Parser<'i>) -> ResultAt<'i, BgRepeat> {
	let name = input.expect_ident_cloned()?;
	let mut buf = [0u8; 64];
	let lower = crate::ascii_lower(&name, &mut buf);
	match lower {
		Some("repeat-x") => return Ok(BgRepeat { x: RepeatStyle::Repeat, y: RepeatStyle::NoRepeat }),
		Some("repeat-y") => return Ok(BgRepeat { x: RepeatStyle::NoRepeat, y: RepeatStyle::Repeat }),
		_ => {},
	}
	let Some(x) = lower.and_then(repeat_style) else {
		return reject!("error.unexpected_in_background_repeat", name = Text::Lowercase(name));
	};
	let y = input
		.try_parse(|i| -> ResultAt<'i, RepeatStyle> {
			let n = i.expect_ident()?;
			let mut buf = [0u8; 64];
			crate::ascii_lower(n, &mut buf)
				.and_then(repeat_style)
				.map_or_else(|| reject!("error.not_a_repeat_keyword"), Ok)
		})
		.unwrap_or(x);
	Ok(BgRepeat { x, y })
}

fn shadow<'i>(
	input: &mut Parser<'i>,
	allow_inset_spread: bool,
	unitless: bool,
	dpi: f32,
) -> ResultAt<'i, Shadow> {
	let mut inset = false;
	let mut lengths: [Option<Length>; 4] = [None, None, None, None];
	let mut length_count = 0usize;
	let mut color: Option<Option<Rgba>> = None;
	loop {
		if allow_inset_spread
			&& !inset
			&& input
				.try_parse(|i| i.expect_ident_matching("inset"))
				.is_ok()
		{
			inset = true;
			continue;
		}
		if length_count == 0 {
			let max = if allow_inset_spread { 4 } else { 3 };
			while length_count < max {
				let third = length_count == 2;
				match input.try_parse(|i| {
					if allow_inset_spread {
						length_with_dpi(i, unitless, dpi)
					} else {
						length_no_percentage_with_dpi(i, unitless, third, dpi)
					}
				}) {
					Ok(l) => {
						lengths[length_count] = Some(l);
						length_count += 1;
					},
					Err(_) => break,
				}
			}
			if length_count > 0 {
				continue;
			}
		}
		if color.is_none()
			&& let Ok(c) = input.try_parse(color_or_current)
		{
			color = Some(c);
			continue;
		}
		break;
	}
	if length_count < 2 {
		return reject!("error.a_shadow_needs_at_least_two_lengths");
	}
	let [x, y, blur, spread] = lengths;
	Ok(Shadow {
		inset,
		x: x.unwrap_or(Length::ZERO),
		y: y.unwrap_or(Length::ZERO),
		blur: blur.unwrap_or(Length::ZERO),
		spread: spread.unwrap_or(Length::ZERO),
		color: color.unwrap_or(None),
	})
}

/// Parses a `box-shadow` or `text-shadow` list.
pub fn shadows<'i>(input: &mut Parser<'i>, box_shadow: bool) -> ResultAt<'i, Vec<Shadow>> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Vec::new());
	}
	input.parse_comma_separated(|i| shadow(i, box_shadow, false, 96.0))
}

/// Parses an easing function.
pub fn timing<'i>(input: &mut Parser<'i>) -> ResultAt<'i, TimingFunction> {
	let token = input.next()?.clone();
	match token {
		Token::Ident(name) => {
			let mut buf = [0u8; 64];
			Ok(match crate::ascii_lower(&name, &mut buf) {
				Some("linear") => TimingFunction::Linear,
				Some("ease") => TimingFunction::EASE,
				Some("ease-in") => TimingFunction::EASE_IN,
				Some("ease-out") => TimingFunction::EASE_OUT,
				Some("ease-in-out") => TimingFunction::EASE_IN_OUT,
				Some("step-start") => TimingFunction::Steps(1, StepPosition::JumpStart),
				Some("step-end") => TimingFunction::Steps(1, StepPosition::JumpEnd),
				_ => return reject!("error.unknown_easing", name = name),
			})
		},
		Token::Function(name) if name.eq_ignore_ascii_case("cubic-bezier") => input
			.parse_nested_block(|i| {
				let x1 = number(i)?;
				i.expect_comma()?;
				let y1 = number(i)?;
				i.expect_comma()?;
				let x2 = number(i)?;
				i.expect_comma()?;
				let y2 = number(i)?;
				if !(0.0..=1.0).contains(&x1) || !(0.0..=1.0).contains(&x2) {
					return reject!("error.cubic_bezier_x_values_must_be_in_0");
				}
				Ok(TimingFunction::CubicBezier(x1, y1, x2, y2))
			}),
		Token::Function(name) if name.eq_ignore_ascii_case("spring") => {
			input.parse_nested_block(|i| {
				let duration = crate::native::time(i, true)?;
				i.expect_comma()?;
				let bounce = number(i)?;
				if bounce <= -1.0 || bounce >= 1.0 {
					return reject!("error.spring_bounce_must_be_in_1_1");
				}
				Ok(TimingFunction::Spring { duration, bounce })
			})
		},
		Token::Function(name) if name.eq_ignore_ascii_case("steps") => {
			input.parse_nested_block(|i| {
				let n = integer(i)?;
				let position = if i.try_parse(|i| i.expect_comma()).is_ok() {
					let raw = i.expect_ident_cloned()?;
					let mut buf = [0u8; 64];
					match crate::ascii_lower(&raw, &mut buf) {
						Some("jump-start" | "start") => StepPosition::JumpStart,
						Some("jump-end" | "end") => StepPosition::JumpEnd,
						Some("jump-none") => StepPosition::JumpNone,
						Some("jump-both") => StepPosition::JumpBoth,
						_ => {
							return reject!("error.unknown_step_position", other = Text::Lowercase(raw));
						},
					}
				} else {
					StepPosition::JumpEnd
				};
				let min = if position == StepPosition::JumpNone {
					2
				} else {
					1
				};
				match u32::try_from(n) {
					Ok(n) if n >= min => Ok(TimingFunction::Steps(n, position)),
					_ => reject!("error.invalid_step_count"),
				}
			})
		},
		t => unexpected(t),
	}
}

/// Parses a transform list (`none` is empty).
pub fn transforms<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Transform> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Transform::default());
	}
	let list = iter::from_fn(|| {
		(!input.is_exhausted()).then(|| {
			let name = input.expect_function()?.clone();
			input.parse_nested_block(|i| transform_fn(name, i))
		})
	})
	.collect::<Result<Transform, _>>()?;
	if list.is_empty() {
		return reject!("error.expected_a_transform_function");
	}
	Ok(list)
}

/// Parses the `translate` property (`none` | `x [y [z]]`) as a one-function
/// transform list (`none` is empty).
pub fn translate_property<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Transform> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Transform::default());
	}
	let x = length(input, false)?;
	let y = input
		.try_parse(|i| length(i, false))
		.unwrap_or(Length::ZERO);
	let z = match input.try_parse(|i| length(i, false)) {
		Ok(Length::Percent(_)) => {
			return reject!("error.the_translate_z_component_cannot_be_a_percentage");
		},
		Ok(z) => z,
		Err(_) => Length::ZERO,
	};
	Ok(Transform::translate3d(x, y, z))
}

/// Parses the `rotate` property (`none` | `<angle> && [x | y | z |
/// <number>{3}]?`) as a one-function transform list (`none` is empty).
pub fn rotate_property<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Transform> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Transform::default());
	}
	let axis = |i: &mut Parser<'i>| -> ResultAt<'i, Vec3> {
		if let Ok(name) = i.try_parse(|i| i.expect_ident_cloned()) {
			let mut buf = [0u8; 64];
			return match crate::ascii_lower(&name, &mut buf) {
				Some("x") => Ok(Vec3::X),
				Some("y") => Ok(Vec3::Y),
				Some("z") => Ok(Vec3::Z),
				_ => reject!("error.unexpected_in_rotate", name = Text::Lowercase(name)),
			};
		}
		Ok(Vec3::new(number(i)?, number(i)?, number(i)?))
	};
	let (angle, axis) = if let Ok(a) = input.try_parse(angle) {
		(a, input.try_parse(axis).unwrap_or(Vec3::Z))
	} else {
		let v = axis(input)?;
		(angle(input)?, v)
	};
	Ok(Transform::rotate3d(axis.x, axis.y, axis.z, angle))
}

/// Parses the `scale` property (`none` | `<number | percentage>{1,3}`) as a
/// one-function transform list (`none` is empty).
pub fn scale_property<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Transform> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Transform::default());
	}
	let x = scale_factor(input)?;
	let y = input.try_parse(scale_factor).unwrap_or(x);
	let z = input.try_parse(scale_factor).unwrap_or(1.0);
	Ok(Transform::scale3d(x, y, z))
}

/// The authored perspective depth; the one-pixel minimum applies only at use.
pub fn perspective<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Option<Length>> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		Ok(None)
	} else {
		length_no_percentage(input, false, true).map(Some)
	}
}

/// Parses `n` comma-separated numbers.
fn numbers<'i, const N: usize>(input: &mut Parser<'i>) -> ResultAt<'i, [f32; N]> {
	let mut out = [0.0; N];
	for (index, slot) in out.iter_mut().enumerate() {
		if index > 0 {
			input.expect_comma()?;
		}
		*slot = number(input)?;
	}
	Ok(out)
}

/// Parses a `scale()` factor (number or percentage).
fn scale_factor<'i>(input: &mut Parser<'i>) -> ResultAt<'i, f32> {
	number_or_percent(input)
}

/// Parses the arguments of one transform function.
fn transform_fn<'i>(name: CowRcStr<'i>, input: &mut Parser<'i>) -> ResultAt<'i, Op> {
	let comma = |i: &mut Parser<'_>| i.try_parse(|i| i.expect_comma()).is_ok();
	let mut buf = [0u8; 64];
	Ok(match crate::ascii_lower(&name, &mut buf) {
		Some("translate") => {
			let x = length(input, false)?;
			let y = if comma(input) {
				length(input, false)?
			} else {
				Length::ZERO
			};
			Op::Translate(x, y, Length::ZERO)
		},
		Some("translatex") => Op::Translate(length(input, false)?, Length::ZERO, Length::ZERO),
		Some("translatey") => Op::Translate(Length::ZERO, length(input, false)?, Length::ZERO),
		Some("translatez") => Op::Translate(Length::ZERO, Length::ZERO, length(input, false)?),
		Some("translate3d") => {
			let x = length(input, false)?;
			input.expect_comma()?;
			let y = length(input, false)?;
			input.expect_comma()?;
			Op::Translate(x, y, length(input, false)?)
		},
		Some("scale") => {
			let x = scale_factor(input)?;
			let y = if comma(input) {
				scale_factor(input)?
			} else {
				x
			};
			Op::Scale(x, y, 1.0)
		},
		Some("scalex") => Op::Scale(scale_factor(input)?, 1.0, 1.0),
		Some("scaley") => Op::Scale(1.0, scale_factor(input)?, 1.0),
		Some("scalez") => Op::Scale(1.0, 1.0, scale_factor(input)?),
		Some("scale3d") => {
			let x = scale_factor(input)?;
			input.expect_comma()?;
			let y = scale_factor(input)?;
			input.expect_comma()?;
			Op::Scale(x, y, scale_factor(input)?)
		},
		Some("rotate" | "rotatez") => {
			Op::Rotate { x: 0.0, y: 0.0, z: 1.0, angle: angle(input)? }
		},
		Some("rotatex") => Op::Rotate { x: 1.0, y: 0.0, z: 0.0, angle: angle(input)? },
		Some("rotatey") => Op::Rotate { x: 0.0, y: 1.0, z: 0.0, angle: angle(input)? },
		Some("rotate3d") => {
			let [x, y, z] = numbers::<3>(input)?;
			input.expect_comma()?;
			Op::Rotate { x, y, z, angle: angle(input)? }
		},
		Some("skew") => {
			let ax = angle(input)?;
			let ay = if comma(input) { angle(input)? } else { 0.0 };
			Op::Skew(Vec2::new(ax, ay))
		},
		Some("skewx") => Op::Skew(Vec2::new(angle(input)?, 0.0)),
		Some("skewy") => Op::Skew(Vec2::new(0.0, angle(input)?)),
		Some("matrix") => {
			let [a, b, c, d, e, f] = numbers::<6>(input)?;
			Op::Matrix(Mat4::from_cols_array(&[
				a, b, 0.0, 0.0, c, d, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, e, f, 0.0, 1.0,
			]))
		},
		Some("matrix3d") => Op::Matrix(Mat4::from_cols_array(&numbers::<16>(input)?)),
		Some("perspective") => Op::Perspective(perspective(input)?),
		_ => return reject!("error.unsupported_transform_function", name = Text::Lowercase(name)),
	})
}

/// Parses a filter list (`none` is empty).
pub fn filters<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Vec<FilterFn>> {
	filters_with_units(input, false, 96.0)
}

/// Parses CSS filter functions with optional SVG unitless lengths and DPI.
pub fn filters_with_units<'i>(
	input: &mut Parser<'i>,
	unitless: bool,
	dpi: f32,
) -> ResultAt<'i, Vec<FilterFn>> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Vec::new());
	}
	let mut list = Vec::new();
	while !input.is_exhausted() {
		if let Ok(u) = input.try_parse(url) {
			list.push(FilterFn::Url(u.into()));
			continue;
		}
		let name = input.expect_function()?.clone();
		list.push(input.parse_nested_block(|i| filter_fn(name, i, unitless, dpi))?);
	}
	if list.is_empty() {
		return reject!("error.expected_a_filter_function");
	}
	Ok(list)
}

/// Parses a `<length>` that rejects percentages; `nonnegative` clamps signed
/// values per grammar.
pub fn length_no_percentage<'i>(
	input: &mut Parser<'i>,
	unitless: bool,
	nonnegative: bool,
) -> ResultAt<'i, Length> {
	length_no_percentage_with_dpi(input, unitless, nonnegative, 96.0)
}

fn length_no_percentage_with_dpi<'i>(
	input: &mut Parser<'i>,
	unitless: bool,
	nonnegative: bool,
	dpi: f32,
) -> ResultAt<'i, Length> {
	fn calc_has_percentage(value: &Calc) -> bool {
		match value {
			Calc::Leaf(value) => matches!(value, Length::Percent(_)),
			Calc::Number(_) => false,
			Calc::Sum(a, b) | Calc::Difference(a, b) | Calc::Product(a, b) | Calc::Quotient(a, b) => {
				calc_has_percentage(a) || calc_has_percentage(b)
			},
			Calc::Min(items) | Calc::Max(items) => items.iter().any(calc_has_percentage),
		}
	}

	let token = input.next()?.clone();
	let value = match token {
		Token::Percentage { .. } => return reject!("error.expected_a_length_not_a_percentage"),
		Token::Function(name) if is_math_fn(&name) => {
			let calc = input.parse_nested_block(|i| math_fn_token_with_dpi(name, i, dpi))?;
			if calc_has_percentage(&calc) {
				return reject!("error.expected_a_length_not_a_percentage");
			}
			let value = match calc.simplify() {
				Calc::Number(_) if !unitless => return reject!("error.expected_a_length_calculation"),
				Calc::Number(n) => Length::Px(n),
				Calc::Leaf(length) => length,
				calc => {
					return Ok(Length::Calc(CssBox::new(if nonnegative {
						// CSS reports range errors only for literals; clamp math
						// expressions after their relative units are resolved.
						Calc::Max([calc, Calc::Leaf(Length::ZERO)].into())
					} else {
						calc
					})));
				},
			};
			return Ok(
				if nonnegative && value.split().is_some_and(|(_, magnitude)| magnitude < 0.0) {
					Length::ZERO
				} else {
					value
				},
			);
		},
		token => length_token(input, token, unitless, dpi)?,
	};
	if nonnegative && value.split().is_some_and(|(_, magnitude)| magnitude < 0.0) {
		return reject!("error.length_cannot_be_negative");
	}
	Ok(value)
}

/// Parses the arguments of one filter function.
fn filter_fn<'i>(
	name: CowRcStr<'i>,
	input: &mut Parser<'i>,
	unitless: bool,
	dpi: f32,
) -> ResultAt<'i, FilterFn> {
	let amount = |i: &mut Parser<'i>| -> ResultAt<'i, f32> {
		if i.is_exhausted() {
			Ok(1.0)
		} else {
			let value = number_or_percent(i)?;
			if value < 0.0 {
				return reject!("error.filter_amount_must_be_non_negative");
			}
			Ok(value)
		}
	};
	let mut buf = [0u8; 64];
	let lower = crate::ascii_lower(&name, &mut buf);
	Ok(match lower {
		Some("blur") => FilterFn::Blur(if input.is_exhausted() {
			Length::ZERO
		} else {
			length_no_percentage_with_dpi(input, unitless, true, dpi)?
		}),
		Some("brightness") => FilterFn::Brightness(amount(input)?),
		Some("contrast") => FilterFn::Contrast(amount(input)?),
		Some("grayscale") => FilterFn::Grayscale(amount(input)?),
		Some("invert") => FilterFn::Invert(amount(input)?),
		Some("opacity") => FilterFn::Opacity(amount(input)?),
		Some("saturate") => FilterFn::Saturate(amount(input)?),
		Some("sepia") => FilterFn::Sepia(amount(input)?),
		Some("hue-rotate") => FilterFn::HueRotate(if input.is_exhausted() {
			0.0
		} else {
			angle(input)?
		}),
		Some("drop-shadow") => FilterFn::DropShadow(shadow(input, false, unitless, dpi)?),
		Some("glass") => FilterFn::Glass(glass(input)?),
		_ => {
			let owned;
			let lookup = if let Some(s) = lower {
				s
			} else {
				owned = name.to_ascii_lowercase();
				&owned
			};
			match crate::functions::filter_fn(lookup) {
				Some((id, parse)) => FilterFn::Registered {
					id,
					args: parse(input)
						.map_err(|error| error.into::<Cause<'i>>())?
						.into(),
				},
				None => {
					return reject!("error.unsupported_filter_function", name = Text::Lowercase(name));
				},
			}
		},
	})
}

/// Parses `glass()`'s arguments: a frost (`clear`, `regular`, `frosted` or
/// a number from 0 to 1), a formed percentage and, after an optional
/// comma, a tint, each optional.
fn glass<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Glass> {
	let mut glass = Glass::default();
	if let Ok(frost) = input.try_parse(number) {
		if !(0.0..=1.0).contains(&frost) {
			return reject!("error.glass_frost_must_be_a_keyword_or_within_0_and_1");
		}
		glass.frost = frost;
	} else if let Ok(frost) = input.try_parse(|i| -> ResultAt<'i, f32> {
		let name = i.expect_ident()?;
		let mut buf = [0u8; 64];
		match crate::ascii_lower(name, &mut buf) {
			Some("clear") => Ok(0.0),
			Some("regular") => Ok(0.5),
			Some("frosted") => Ok(1.0),
			_ => reject!("error.glass_frost_must_be_a_keyword_or_within_0_and_1"),
		}
	}) {
		glass.frost = frost;
	}
	if let Ok(formed) = input.try_parse(|i| i.expect_percentage()) {
		glass.formed = formed.clamp(0.0, 1.0);
	}
	if input.try_parse(|i| i.expect_comma()).is_ok() || !input.is_exhausted() {
		glass.tint = Some(color(input)?);
	}
	Ok(glass)
}

/// Parses one `<track-size>`: a `<track-breadth>`,
/// `minmax(<inflexible-breadth>, <track-breadth>)` or
/// `fit-content(<length-percentage [0,∞]>)` (Chrome rejects the rest:
/// fixture `track-grammar.html`).
pub fn track_size<'i>(input: &mut Parser<'i>) -> ResultAt<'i, TrackSize> {
	if input
		.try_parse(|i| i.expect_function_matching("minmax"))
		.is_ok()
	{
		return input.parse_nested_block(|i| {
			let min = track_breadth(i)?;
			if matches!(min, TrackSize::Fr(_)) {
				return reject!("error.minmax_takes_no_flexible_minimum");
			}
			i.expect_comma()?;
			let max = track_breadth(i)?;
			Ok(TrackSize::MinMax(CssBox::new(min), CssBox::new(max)))
		});
	}
	if input
		.try_parse(|i| i.expect_function_matching("fit-content"))
		.is_ok()
	{
		return input.parse_nested_block(|i| non_negative_length(i).map(TrackSize::FitContent));
	}
	track_breadth(input)
}

/// Parses one `<track-breadth>`: a non-negative length or percentage, a
/// non-negative `fr`, `auto`, `min-content` or `max-content`.
fn track_breadth<'i>(input: &mut Parser<'i>) -> ResultAt<'i, TrackSize> {
	let state = input.state();
	let token = input.next()?.clone();
	match token {
		Token::Dimension { value, unit, .. } if unit.eq_ignore_ascii_case("fr") => {
			if value < 0.0 {
				return reject!("error.a_flex_factor_cannot_be_negative");
			}
			Ok(TrackSize::Fr(value))
		},
		Token::Ident(name) => {
			let mut buf = [0u8; 64];
			match crate::ascii_lower(&name, &mut buf) {
				Some("auto") => Ok(TrackSize::Auto),
				Some("min-content") => Ok(TrackSize::MinContent),
				Some("max-content") => Ok(TrackSize::MaxContent),
				_ => reject!("error.unexpected_in_track_list", name = name),
			}
		},
		_ => {
			input.reset(&state);
			non_negative_length(input).map(TrackSize::Length)
		},
	}
}

/// Parses a `<length-percentage>` that is not negative (a `calc()` is not
/// checked).
pub fn non_negative_length<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Length> {
	let length = length(input, false)?;
	if length.split().is_some_and(|(_, n)| n < 0.0) {
		return reject!("error.length_cannot_be_negative");
	}
	Ok(length)
}

/// The count of a `repeat()`: a positive integer, `auto-fill` or `auto-fit`.
enum RepeatCount {
	/// `<integer [1,∞]>`.
	Times(usize),
	/// `auto-fill` (`false`) or `auto-fit` (`true`).
	Auto { fit: bool },
}

/// The most tracks a `repeat(<integer>, …)` fills a list up to. Layout drops
/// the tracks past its own limit, which is the same.
const MAX_TRACKS: usize = 10_000;

/// Parses a grid track list, `<track-list>` or `<auto-track-list>`:
/// `repeat(<integer>, …)` expands; one `repeat(auto-fill | auto-fit, …)`
/// may stand among tracks that are all `<fixed-size>`s, its own included.
///
/// An expansion stops at [`MAX_TRACKS`].
pub fn track_list<'i>(input: &mut Parser<'i>) -> ResultAt<'i, TrackList> {
	let mut list = TrackList { tracks: CssList::new(), repeat: None };
	// Counts the tracks an expansion leaves out, too.
	let mut all_fixed = true;
	loop {
		let state = input.state();
		let at_end = matches!(input.next(), Err(_) | Ok(Token::Delim('/')));
		input.reset(&state);
		if at_end {
			break;
		}
		let is_repeat = input
			.try_parse(|i| i.expect_function_matching("repeat"))
			.is_ok();
		if !is_repeat {
			let track = track_size(input)?;
			all_fixed &= track.is_fixed();
			list.tracks.push(track);
			continue;
		}
		let (count, inner) =
			input.parse_nested_block(|i| -> ResultAt<'i, (RepeatCount, Vec<TrackSize>)> {
				let count = match i.try_parse(|i| i.expect_ident_cloned()) {
					Ok(name) if name.eq_ignore_ascii_case("auto-fill") => {
						RepeatCount::Auto { fit: false }
					},
					Ok(name) if name.eq_ignore_ascii_case("auto-fit") => RepeatCount::Auto { fit: true },
					Ok(_) => return reject!("error.invalid_repeat"),
					Err(_) => RepeatCount::Times(usize::try_from(integer(i)?).unwrap_or(0)),
				};
				i.expect_comma()?;
				let mut inner = Vec::new();
				while !i.is_exhausted() {
					inner.push(track_size(i)?);
				}
				Ok((count, inner))
			})?;
		all_fixed &= inner.iter().all(TrackSize::is_fixed);
		match count {
			RepeatCount::Times(count) if count > 0 && !inner.is_empty() => {
				let tracks = count
					.saturating_mul(inner.len())
					.min(MAX_TRACKS.saturating_sub(list.tracks.len()));
				list
					.tracks
					.extend(inner.iter().cycle().take(tracks).cloned());
			},
			RepeatCount::Auto { fit } if list.repeat.is_none() && !inner.is_empty() => {
				let (Ok(start), Ok(end)) =
					(u16::try_from(list.tracks.len()), u16::try_from(list.tracks.len() + inner.len()))
				else {
					return reject!("error.invalid_repeat");
				};
				list.repeat = Some(AutoRepeat { fit, start, end });
				list.tracks.extend(inner);
			},
			_ => return reject!("error.invalid_repeat"),
		}
	}
	if list.tracks.is_empty() {
		return reject!("error.expected_a_track_list");
	}
	if list.repeat.is_some() && !all_fixed {
		return reject!("error.invalid_repeat");
	}
	Ok(list)
}

/// Maps a generic family name.
fn generic_family(name: &str) -> Option<GenericFamily> {
	let mut buf = [0u8; 64];
	Some(match crate::ascii_lower(name, &mut buf)? {
		"serif" => GenericFamily::Serif,
		"sans-serif" => GenericFamily::SansSerif,
		"monospace" => GenericFamily::Monospace,
		"cursive" => GenericFamily::Cursive,
		"fantasy" => GenericFamily::Fantasy,
		"system-ui" | "-apple-system" | "blinkmacsystemfont" => GenericFamily::SystemUi,
		"ui-monospace" => GenericFamily::UiMonospace,
		"ui-sans-serif" => GenericFamily::UiSansSerif,
		"ui-serif" => GenericFamily::UiSerif,
		"ui-rounded" => GenericFamily::UiRounded,
		_ => return None,
	})
}

/// Parses one `font-family` entry.
pub(crate) fn font_family<'i>(input: &mut Parser<'i>) -> ResultAt<'i, FontFamily> {
	if let Ok(s) = input.try_parse(|i| i.expect_string_cloned()) {
		return Ok(FontFamily::Named(s.as_ref().into()));
	}
	let first = input.expect_ident()?.clone();
	let Ok(second) = input.try_parse(|i| i.expect_ident_cloned()) else {
		if let Some(g) = generic_family(&first) {
			return Ok(FontFamily::Generic(g));
		}
		return Ok(FontFamily::Named(first.as_ref().into()));
	};
	let mut name = String::with_capacity(first.len() + 1 + second.len());
	name.push_str(&first);
	name.push(' ');
	name.push_str(&second);
	while let Ok(word) = input.try_parse(|i| i.expect_ident_cloned()) {
		name.push(' ');
		name.push_str(&word);
	}
	Ok(FontFamily::Named(name.into()))
}

/// Parses a `font-family` list.
pub fn font_families<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Vec<FontFamily>> {
	input.parse_comma_separated(font_family)
}

#[cfg(test)]
mod filter_tests {
	use super::*;

	#[test]
	fn filter_blur_math_clamps_negative_lengths_instead_of_discarding_the_list() {
		let Value::Filters(filters) = crate::parse_value(
			Property::Filter,
			"blur(calc(-2px)) drop-shadow(0 1px calc(1em - 2px))",
		)
		.unwrap() else {
			panic!("expected computed filter functions");
		};
		let [FilterFn::Blur(sigma), FilterFn::DropShadow(shadow)] = filters.as_slice() else {
			panic!("expected a blur followed by a shadow");
		};
		assert!(sigma.is_zero());
		let mut cx = LengthContext { em: 1.0, ..LengthContext::default() };
		assert_eq!(shadow.blur.resolve(&cx), 0.0);
		cx.em = 3.0;
		assert_eq!(shadow.blur.resolve(&cx), 1.0);
	}

	#[test]
	fn nested_font_lengths_measure_only_the_sources_they_use() {
		let mut cx = LengthContext {
			em:                20.0,
			rem:               10.0,
			percent_base:      80.0,
			viewport_width:    200.0,
			viewport_height:   100.0,
			viewport_vertical: true,
			line_height:       Some(32.0),
			root_line_height:  None,
		};
		let parse = |text| {
			let crate::Value::Length(length) = crate::parse_value(Property::Width, text).unwrap()
			else {
				panic!("expected a length");
			};
			length
		};
		let unavailable = || panic!("ordinary units should not request font metrics");
		assert_eq!(
			parse("calc(1em + 1rem + 1lh + 10vi + 10vb + 10vmin + 10vmax + 10%)").resolve_with(
				&cx,
				unavailable,
				unavailable
			),
			130.0
		);
		let mut current_reads = 0;
		let mut root_reads = 0;
		let length = parse("clamp(1px, calc(min(1ex, 2ch) + 1cap + 1ic + 2rlh), 100px)");
		let result = length.resolve_with(
			&cx,
			|| {
				current_reads += 1;
				FontLengthMetrics {
					x_height: Some(0.4),
					zero_advance: Some(0.3),
					ascent: Some(0.75),
					water_advance: Some(0.85),
					..FontLengthMetrics::default()
				}
			},
			|| {
				root_reads += 1;
				FontLengthMetrics { line_height: Some(1.5), ..FontLengthMetrics::default() }
			},
		);
		assert_eq!(result, 70.0);
		assert_eq!((current_reads, root_reads), (1, 1));
		cx.root_line_height = Some(25.0);
		assert_eq!(parse("max(1rem, 2rlh)").resolve_with(&cx, unavailable, unavailable), 50.0);
		assert_eq!(crate::lerp_length(&Length::Rem(2.0), &Length::Rem(4.0), 0.25), Length::Rem(2.5));
	}

	#[test]
	fn absolute_units_convert_to_css_pixels_in_lengths_and_math() {
		for unit in ["2.54cm", "25.4mm", "101.6Q", "1in", "72pt", "6pc"] {
			for (text, expected) in [(unit.to_owned(), 96.0), (format!("calc({unit} + 4px)"), 100.0)] {
				let value = crate::parse_value(Property::Width, &text).unwrap();
				let crate::Value::Length(Length::Px(px)) = value else {
					panic!("expected absolute CSS pixels for {text}");
				};
				assert!((px - expected).abs() < 0.0001, "{text}: {px}");
			}
		}
	}

	#[test]
	fn css_filter_angles_require_units_except_for_literal_zero() {
		for (text, expected) in [
			("hue-rotate(0)", 0.0),
			("hue-rotate(calc(100GRAD + .25turn))", 180.0),
			("hue-rotate(1.57079632679RAD)", 90.0),
		] {
			let Value::Filters(filters) = crate::parse_value(Property::Filter, text).unwrap() else {
				panic!("expected computed filter functions");
			};
			let [FilterFn::HueRotate(angle)] = filters.as_slice() else {
				panic!("expected a hue rotation");
			};
			assert!((angle - expected).abs() < 0.0001, "{text}: {angle}");
		}
		for text in ["hue-rotate(90)", "hue-rotate(calc(0))", "hue-rotate(90px)"] {
			assert!(crate::parse_value(Property::Filter, text).is_err(), "{text}");
		}
	}

	#[test]
	fn invalid_filter_lengths_reject_the_entire_list() {
		for invalid in [
			"blur(10%)",
			"blur(calc(2px + 10%))",
			"blur(calc(0% + 1px))",
			"blur(calc(2))",
			"blur(-1px)",
			"drop-shadow(0 10%)",
			"drop-shadow(1px 2px max(3px, 1%))",
			"drop-shadow(0 0 -1px)",
		] {
			let text = format!("grayscale(50%) {invalid}");
			assert!(crate::parse_value(Property::Filter, &text).is_err(), "{text}");
		}
		assert!(
			crate::parse_value(
				Property::Filter,
				"blur(0) blur(2mm) blur(calc(-1px)) drop-shadow(-1em 2px calc(1px + 1em) red)"
			)
			.is_ok()
		);
	}
}
