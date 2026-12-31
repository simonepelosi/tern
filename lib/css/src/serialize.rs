//! CSS text serialization: `Display` for typed values, selectors, media
//! queries and declarations.
//!
//! Output is valid CSS that the crate's own parsers read back to an equal
//! value. Some values only make sense under their property
//! ([`Value::Keywords`] separators, the `translate` / `rotate` / `scale`
//! property syntax, bare numbers [`Property::coerce`] gives a unit);
//! [`Value::css`] serializes for one property and is what round-trips. Plain
//! `Display` picks the common form (comma-separated keyword lists, transform
//! functions, unitless numbers) and agrees with [`Value::css`] wherever the
//! property does not matter.
//!
//! Forms are canonical rather than as written: defaults are omitted, side
//! and keyword shorthands are compacted, and values the parser normalizes
//! (`to bottom`, `left top`, `bold`, `step-start`) print in the stored form
//! (`linear-gradient(red, blue)`, `0% 0%`, `700`, `steps(1, jump-start)`).
//! Colors print as `#rrggbb` / `#rrggbbaa` when every channel is a byte the
//! hex parser produces exactly, else as `rgb(r g b / a)` with channels picked
//! to parse back to the identical `f32`s.
//!
//! What cannot round-trip: [`Op::Interpolated`] (a computed
//! mid-animation state with no CSS syntax; it prints as the pseudo-function
//! `-stencil-interpolate(<from>, <to>, <progress>)`), a never-matching
//! [`MediaQuery`] without a `prefers-contrast`,
//! `prefers-reduced-transparency` or `prefers-color-scheme` feature (the
//! reparsed query carries a contrast feature), and floats outside what decimal
//! text reaches (`NaN`, infinities other than `animation-iteration-count:
//! infinite`).

use std::fmt::{self, Display, Formatter};

use stencil_color::Rgba;

use crate::{
	AttrOp, AttrSelector, AutoRepeat, BgRepeat, BgSize, ColorStop, Combinator, Compound,
	ConicGradient, ContentItem, CssWide, DeclValue, Declaration, FilterFn, FitMode, FitTarget,
	FontFamily, GenericFamily, GradientInterpolation, GridLine, Image, InsetRect, Keyword, Length,
	LinearDirection, LinearGradient, MediaQuery, Nth, PaintFallback, Position, Property,
	PseudoClass, PseudoElement, RadialGradient, RadialShape, RadialSize, RepeatStyle, Scheme,
	ScrollAxis, Scroller, Selector, Shadow, StepPosition, Syntax, TextFit, Timeline, TimingFunction,
	TrackList, TrackSize, Transform, TransitionTarget, Value,
	parser::{serialize_identifier, serialize_string},
	transform::Op,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Items joined by a separator.
struct Sep<'a, T>(&'a [T], &'static str);

impl<T: Display> Display for Sep<'_, T> {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		for (i, item) in self.0.iter().enumerate() {
			if i > 0 {
				f.write_str(self.1)?;
			}
			write!(f, "{item}")?;
		}
		Ok(())
	}
}

/// An angle in degrees: `45deg`.
struct Deg(f32);

impl Display for Deg {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write!(f, "{}deg", self.0)
	}
}

/// A time in seconds: `0.3s`.
struct Secs(f32);

impl Display for Secs {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write!(f, "{}s", self.0)
	}
}

/// A quoted, escaped CSS string.
pub struct Quoted<'a>(pub &'a str);

impl Display for Quoted<'_> {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		serialize_string(self.0, f)
	}
}

/// An escaped CSS identifier.
struct Ident<'a>(&'a str);

impl Display for Ident<'_> {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		serialize_identifier(self.0, f)
	}
}

/// `url("…")`.
struct Url<'a>(&'a str);

impl Display for Url<'_> {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write!(f, "url({})", Quoted(self.0))
	}
}

/// One `animation-name` entry: an identifier, quoted where an identifier
/// would read as a keyword.
struct AnimationName<'a>(Option<&'a str>);

impl Display for AnimationName<'_> {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self.0 {
			None => f.write_str("none"),
			Some(name)
				if name.is_empty()
					|| ["none", "inherit", "initial", "unset", "default"]
						.iter()
						.any(|k| name.eq_ignore_ascii_case(k)) =>
			{
				write!(f, "{}", Quoted(name))
			},
			Some(name) => write!(f, "{}", Ident(name)),
		}
	}
}

/// One `animation-iteration-count` entry.
struct IterationCount(f32);

impl Display for IterationCount {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		if self.0 == f32::INFINITY {
			f.write_str("infinite")
		} else {
			write!(f, "{}", self.0)
		}
	}
}

/// 1–4 box-side values (top, right, bottom, left), compacted as CSS allows.
fn write_sides<T: Display + PartialEq>(
	f: &mut Formatter<'_>,
	[t, r, b, l]: [&T; 4],
) -> fmt::Result {
	if l != r {
		write!(f, "{t} {r} {b} {l}")
	} else if b != t {
		write!(f, "{t} {r} {b}")
	} else if r != t {
		write!(f, "{t} {r}")
	} else {
		write!(f, "{t}")
	}
}

// ---------------------------------------------------------------------------
// Colors
// ---------------------------------------------------------------------------

/// CSS text for a straight sRGB color: `#rrggbb` / `#rrggbbaa` when every
/// channel is exactly a byte over 255 (what the hex parser produces), else
/// `rgb(r g b / a)` whose parse yields the identical `f32` channels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssColor(pub Rgba);

/// The byte `k` with `k / 255 == c` exactly, as `Rgba8` converts.
fn exact_byte(c: f32) -> Option<u8> {
	let k = (c * 255.0).round();
	if !(0.0..=255.0).contains(&k) {
		return None;
	}
	// In range and integral, so the cast is exact.
	let byte = k as u8;
	(f32::from(byte) / 255.0 == c).then_some(byte)
}

/// One non-hex `rgb()` channel: a number `n` with `n / 255 == c` when one
/// exists near `c * 255`, else a percentage (our parser divides those in
/// `f64`, which lands on every `f32` exactly).
struct Channel(f32);

impl Display for Channel {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		let c = self.0;
		let mut up = c * 255.0;
		let mut down = up;
		for _ in 0..4 {
			if up / 255.0 == c {
				return write!(f, "{up}");
			}
			if down / 255.0 == c {
				return write!(f, "{down}");
			}
			up = up.next_up();
			down = down.next_down();
		}
		write!(f, "{}%", f64::from(c) * 100.0)
	}
}

impl Display for CssColor {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		let Rgba([r, g, b, a]) = self.0;
		if let (Some(rb), Some(gb), Some(bb), Some(ab)) =
			(exact_byte(r), exact_byte(g), exact_byte(b), exact_byte(a))
		{
			write!(f, "#{rb:02x}{gb:02x}{bb:02x}")?;
			if ab != 255 {
				write!(f, "{ab:02x}")?;
			}
			return Ok(());
		}
		write!(f, "rgb({} {} {}", Channel(r), Channel(g), Channel(b))?;
		if a != 1.0 {
			write!(f, " / {a}")?;
		}
		f.write_str(")")
	}
}

// ---------------------------------------------------------------------------
// Keywords and simple components
// ---------------------------------------------------------------------------

/// The keyword's CSS name.
impl Display for Keyword {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str(self.name())
	}
}

/// `inherit` / `initial` / `unset`.
impl Display for CssWide {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Inherit => "inherit",
			Self::Initial => "initial",
			Self::Unset => "unset",
		})
	}
}

/// `x y`.
impl Display for Position {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write!(f, "{} {}", self.x, self.y)
	}
}

/// `color [position]`.
impl Display for ColorStop {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write!(f, "{}", CssColor(self.color))?;
		match &self.position {
			Some(p) => write!(f, " {p}"),
			None => Ok(()),
		}
	}
}

/// `repeat`, `no-repeat`, `space` or `round`.
impl Display for RepeatStyle {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Repeat => "repeat",
			Self::NoRepeat => "no-repeat",
			Self::Space => "space",
			Self::Round => "round",
		})
	}
}

/// One layer: `repeat-x`, `repeat-y`, one keyword, or `x y`.
impl Display for BgRepeat {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match (self.x, self.y) {
			(x, y) if x == y => write!(f, "{x}"),
			(RepeatStyle::Repeat, RepeatStyle::NoRepeat) => f.write_str("repeat-x"),
			(RepeatStyle::NoRepeat, RepeatStyle::Repeat) => f.write_str("repeat-y"),
			(x, y) => write!(f, "{x} {y}"),
		}
	}
}

/// One layer: `cover`, `contain`, `auto`, `w`, `auto h` or `w h`.
impl Display for BgSize {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Cover => f.write_str("cover"),
			Self::Contain => f.write_str("contain"),
			Self::Explicit(None, None) => f.write_str("auto"),
			Self::Explicit(Some(w), None) => write!(f, "{w}"),
			Self::Explicit(None, Some(h)) => write!(f, "auto {h}"),
			Self::Explicit(Some(w), Some(h)) => write!(f, "{w} {h}"),
		}
	}
}

/// Writes a shadow; `drop` leaves out `inset` and the spread
/// (`drop-shadow()` takes neither).
fn write_shadow(s: &Shadow, drop: bool, f: &mut Formatter<'_>) -> fmt::Result {
	if s.inset && !drop {
		f.write_str("inset ")?;
	}
	write!(f, "{} {}", s.x, s.y)?;
	let spread = !drop && s.spread != Length::ZERO;
	if spread || s.blur != Length::ZERO {
		write!(f, " {}", s.blur)?;
	}
	if spread {
		write!(f, " {}", s.spread)?;
	}
	match s.color {
		Some(c) => write!(f, " {}", CssColor(c)),
		None => Ok(()),
	}
}

/// One `box-shadow`: `[inset] x y [blur [spread]] [color]` (no color is
/// `currentColor`).
impl Display for Shadow {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write_shadow(self, false, f)
	}
}

// ---------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------
fn gradient_interpolation(
	f: &mut Formatter<'_>,
	has_geometry: bool,
	interpolation: GradientInterpolation,
) -> fmt::Result {
	let linear = interpolation == GradientInterpolation::LinearSrgb;
	if linear {
		if has_geometry {
			f.write_str(" ")?;
		}
		f.write_str("in srgb-linear")?;
	}
	if has_geometry || linear {
		f.write_str(", ")?;
	}
	Ok(())
}

/// `[repeating-]linear-gradient(…)`; the default `to bottom` is omitted and
/// axis-aligned angles print as `to <side>`.
impl Display for LinearGradient {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		if self.repeating {
			f.write_str("repeating-")?;
		}
		f.write_str("linear-gradient(")?;
		match self.direction {
			LinearDirection::Angle(180.0) => {},
			LinearDirection::Angle(0.0) => f.write_str("to top")?,
			LinearDirection::Angle(90.0) => f.write_str("to right")?,
			LinearDirection::Angle(270.0) => f.write_str("to left")?,
			LinearDirection::Angle(a) => write!(f, "{}", Deg(a))?,
			LinearDirection::Corner { right, bottom } => write!(
				f,
				"to {} {}",
				if right { "right" } else { "left" },
				if bottom { "bottom" } else { "top" }
			)?,
		}
		gradient_interpolation(
			f,
			self.direction != LinearDirection::Angle(180.0),
			self.interpolation,
		)?;
		write!(f, "{})", Sep(&self.stops, ", "))
	}
}

/// `circle` or `ellipse`.
impl Display for RadialShape {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Circle => "circle",
			Self::Ellipse => "ellipse",
		})
	}
}

/// An extent keyword, a circle radius, or ellipse radii.
impl Display for RadialSize {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::ClosestSide => f.write_str("closest-side"),
			Self::ClosestCorner => f.write_str("closest-corner"),
			Self::FarthestSide => f.write_str("farthest-side"),
			Self::FarthestCorner => f.write_str("farthest-corner"),
			Self::Circle(r) => write!(f, "{r}"),
			Self::Ellipse(rx, ry) => write!(f, "{rx} {ry}"),
		}
	}
}

/// `[repeating-]radial-gradient(<shape> [<size>] [at <position>], …)`; the
/// default size and center are omitted.
impl Display for RadialGradient {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		if self.repeating {
			f.write_str("repeating-")?;
		}
		write!(f, "radial-gradient({}", self.shape)?;
		if self.size != RadialSize::FarthestCorner {
			write!(f, " {}", self.size)?;
		}
		if self.position != Position::center() {
			write!(f, " at {}", self.position)?;
		}
		gradient_interpolation(f, true, self.interpolation)?;
		write!(f, "{})", Sep(&self.stops, ", "))
	}
}

/// `[repeating-]conic-gradient([from <angle>] [at <position>], …)`; a zero
/// `from` and the center are omitted.
impl Display for ConicGradient {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		if self.repeating {
			f.write_str("repeating-")?;
		}
		f.write_str("conic-gradient(")?;
		let from = self.from != 0.0;
		let at = self.position != Position::center();
		if from {
			write!(f, "from {}", Deg(self.from))?;
		}
		if at {
			write!(f, "{}at {}", if from { " " } else { "" }, self.position)?;
		}
		gradient_interpolation(f, from || at, self.interpolation)?;
		write!(f, "{})", Sep(&self.stops, ", "))
	}
}

/// `none`, `url(…)` or an image function.
impl Display for Image {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::None => f.write_str("none"),
			Self::Url(u) => write!(f, "{}", Url(u)),
			Self::Linear(g) => write!(f, "{g}"),
			Self::Radial(g) => write!(f, "{g}"),
			Self::Conic(g) => write!(f, "{g}"),
			Self::Registered { id, args } => write!(f, "{}({})", id.name(), Sep(args, " ")),
			Self::Paint { source, args } => {
				f.write_str("paint(")?;
				f.write_str(source.name())?;
				for arg in args.iter() {
					write!(f, ", {arg}")?;
				}
				f.write_str(")")
			},
		}
	}
}

// ---------------------------------------------------------------------------
// Transforms, filters, easing
// ---------------------------------------------------------------------------

/// The most specific transform function that parses back to this primitive
/// (`translateX(10px)`, `scale(2)`, `rotate(45deg)`, `matrix(…)` for 2D
/// matrices). [`Op::Interpolated`] has no CSS form and prints as
/// `-stencil-interpolate(<from>, <to>, <progress>)`, which does not parse.
impl Display for Op {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		let zero = |l: &Length| *l == Length::ZERO;
		match self {
			Self::Translate(x, y, z) if zero(z) => match (zero(x), zero(y)) {
				(false, true) => write!(f, "translateX({x})"),
				(true, false) => write!(f, "translateY({y})"),
				_ => write!(f, "translate({x}, {y})"),
			},
			Self::Translate(x, y, z) if zero(x) && zero(y) => write!(f, "translateZ({z})"),
			Self::Translate(x, y, z) => write!(f, "translate3d({x}, {y}, {z})"),
			&Self::Scale(x, y, 1.0) => match (x, y) {
				(x, y) if x == y => write!(f, "scale({x})"),
				(x, 1.0) => write!(f, "scaleX({x})"),
				(1.0, y) => write!(f, "scaleY({y})"),
				(x, y) => write!(f, "scale({x}, {y})"),
			},
			&Self::Scale(1.0, 1.0, z) => write!(f, "scaleZ({z})"),
			Self::Scale(x, y, z) => write!(f, "scale3d({x}, {y}, {z})"),
			&Self::Rotate { x, y, z, angle } => match [x, y, z] {
				[0.0, 0.0, 1.0] => write!(f, "rotate({})", Deg(angle)),
				[1.0, 0.0, 0.0] => write!(f, "rotateX({})", Deg(angle)),
				[0.0, 1.0, 0.0] => write!(f, "rotateY({})", Deg(angle)),
				_ => write!(f, "rotate3d({x}, {y}, {z}, {})", Deg(angle)),
			},
			&Self::Skew(skew) if skew.y == 0.0 => write!(f, "skewX({})", Deg(skew.x)),
			&Self::Skew(skew) if skew.x == 0.0 => write!(f, "skewY({})", Deg(skew.y)),
			&Self::Skew(skew) => write!(f, "skew({}, {})", Deg(skew.x), Deg(skew.y)),
			Self::Perspective(None) => f.write_str("perspective(none)"),
			Self::Perspective(Some(d)) => write!(f, "perspective({d})"),
			Self::Matrix(m) => {
				let c = m.to_cols_array();
				let planar = [c[2], c[3], c[6], c[7], c[8], c[9], c[11], c[14]] == [0.0; 8]
					&& c[10] == 1.0
					&& c[15] == 1.0;
				if planar {
					write!(f, "matrix({}, {}, {}, {}, {}, {})", c[0], c[1], c[4], c[5], c[12], c[13])
				} else {
					write!(f, "matrix3d({})", Sep(&c, ", "))
				}
			},
			Self::Interpolated { from, to, start, progress } => {
				f.write_str("-stencil-interpolate(")?;
				write_transform_suffix(from, *start, f)?;
				f.write_str(", ")?;
				write_transform_suffix(to, *start, f)?;
				write!(f, ", {progress})")
			},
		}
	}
}

/// Writes a function list, `none` when empty.
fn write_list<T: Display>(items: &[T], sep: &'static str, f: &mut Formatter<'_>) -> fmt::Result {
	if items.is_empty() {
		f.write_str("none")
	} else {
		write!(f, "{}", Sep(items, sep))
	}
}

/// The filter function (`blur(4px)`, `drop-shadow(1px 2px red)`, `url(…)`,
/// a registered one as `name(args…)`).
impl Display for FilterFn {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Registered { id, args } => write!(f, "{}({})", id.name(), Sep(args, " ")),
			Self::Blur(l) => write!(f, "blur({l})"),
			Self::Brightness(n) => write!(f, "brightness({n})"),
			Self::Contrast(n) => write!(f, "contrast({n})"),
			Self::Grayscale(n) => write!(f, "grayscale({n})"),
			Self::HueRotate(a) => write!(f, "hue-rotate({})", Deg(*a)),
			Self::Invert(n) => write!(f, "invert({n})"),
			Self::Opacity(n) => write!(f, "opacity({n})"),
			Self::Saturate(n) => write!(f, "saturate({n})"),
			Self::Sepia(n) => write!(f, "sepia({n})"),
			Self::DropShadow(s) => {
				f.write_str("drop-shadow(")?;
				write_shadow(s, true, f)?;
				f.write_str(")")
			},
			Self::Url(u) => write!(f, "{}", Url(u)),
			Self::Glass(g) => write!(f, "glass({g})"),
		}
	}
}

/// `frost [formed][, tint]`: the frost as its keyword where it has one, a
/// full formation left out (`regular` for the default).
impl Display for crate::values::Glass {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		let keyword = [(0.0, "clear"), (0.5, "regular"), (1.0, "frosted")]
			.into_iter()
			.find_map(|(frost, name)| (frost == self.frost).then_some(name));
		match keyword {
			Some(name) => f.write_str(name)?,
			None => write!(f, "{}", self.frost)?,
		}
		if self.formed < 1.0 {
			write!(f, " {}%", self.formed * 100.0)?;
		}
		if let Some(tint) = self.tint {
			write!(f, ", {}", CssColor(tint))?;
		}
		Ok(())
	}
}

/// `jump-start`, `jump-end`, `jump-none` or `jump-both`.
impl Display for StepPosition {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::JumpStart => "jump-start",
			Self::JumpEnd => "jump-end",
			Self::JumpNone => "jump-none",
			Self::JumpBoth => "jump-both",
		})
	}
}

/// `linear`, a named ease when the curve is one, `cubic-bezier(…)`,
/// `steps(n[, position])` or `spring(duration, bounce)`.
impl Display for TimingFunction {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match *self {
			Self::Linear => f.write_str("linear"),
			Self::EASE => f.write_str("ease"),
			Self::EASE_IN => f.write_str("ease-in"),
			Self::EASE_OUT => f.write_str("ease-out"),
			Self::EASE_IN_OUT => f.write_str("ease-in-out"),
			Self::CubicBezier(x1, y1, x2, y2) => write!(f, "cubic-bezier({x1}, {y1}, {x2}, {y2})"),
			Self::Steps(n, StepPosition::JumpEnd) => write!(f, "steps({n})"),
			Self::Steps(n, position) => write!(f, "steps({n}, {position})"),
			Self::Spring { duration, bounce } => write!(f, "spring({}, {bounce})", Secs(duration)),
		}
	}
}

// ---------------------------------------------------------------------------
// Other components
// ---------------------------------------------------------------------------

/// `inset(<sides> [round <radii>])`.
impl Display for InsetRect {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str("inset(")?;
		write_sides(f, [&self.top, &self.right, &self.bottom, &self.left])?;
		if self.radii != Self::SQUARE {
			let [(h0, v0), (h1, v1), (h2, v2), (h3, v3)] = &self.radii;
			f.write_str(" round ")?;
			write_sides(f, [h0, h1, h2, h3])?;
			if [h0, h1, h2, h3] != [v0, v1, v2, v3] {
				f.write_str(" / ")?;
				write_sides(f, [v0, v1, v2, v3])?;
			}
		}
		f.write_str(")")
	}
}

impl Display for crate::ShapeRadius {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::ClosestSide => f.write_str("closest-side"),
			Self::FarthestSide => f.write_str("farthest-side"),
			Self::Length(l) => write!(f, "{l}"),
		}
	}
}

impl Display for crate::ClipPath {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		use stencil_path::FillRule;

		use crate::{ClipBox as B, ClipShape as S};

		if let Some(shape) = &self.shape {
			match shape {
				S::Inset(rect) => write!(f, "{rect}")?,
				S::Circle(r, p) => write!(f, "circle({r} at {p})")?,
				S::Ellipse(x, y, p) => write!(f, "ellipse({x} {y} at {p})")?,
				S::Polygon(rule, points) => {
					f.write_str("polygon(")?;
					if *rule == FillRule::EvenOdd {
						f.write_str("evenodd, ")?;
					}
					for (i, (x, y)) in points.iter().enumerate() {
						if i != 0 {
							f.write_str(", ")?;
						}
						write!(f, "{x} {y}")?;
					}
					f.write_str(")")?;
				},
				S::Path(rule, data) => {
					f.write_str("path(")?;
					if *rule == FillRule::EvenOdd {
						f.write_str("evenodd, ")?;
					}
					write!(f, "\"{data}\")")?;
				},
			}
			if self.reference == B::Border {
				return Ok(());
			}
			f.write_str(" ")?;
		}
		f.write_str(match self.reference {
			B::Border => "border-box",
			B::Padding => "padding-box",
			B::Content => "content-box",
			B::Margin => "margin-box",
			B::Fill => "fill-box",
			B::Stroke => "stroke-box",
			B::View => "view-box",
		})
	}
}

/// A length, `<n>fr`, a sizing keyword or `minmax(min, max)`.
impl Display for TrackSize {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Length(l) => write!(f, "{l}"),
			Self::Fr(n) => write!(f, "{n}fr"),
			Self::Auto => f.write_str("auto"),
			Self::MinContent => f.write_str("min-content"),
			Self::MaxContent => f.write_str("max-content"),
			Self::MinMax(min, max) => write!(f, "minmax({min}, {max})"),
			Self::FitContent(limit) => write!(f, "fit-content({limit})"),
		}
	}
}

/// The tracks, space-separated (`none` for none), the auto repetition's
/// inside its `repeat(auto-fill | auto-fit, …)`.
impl Display for TrackList {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		let Some(AutoRepeat { fit, start, end }) = self.repeat else {
			return write_list(&self.tracks, " ", f);
		};
		let (before, rest) = self.tracks.split_at(usize::from(start));
		let (repeated, after) = rest.split_at(usize::from(end - start));
		for track in before {
			write!(f, "{track} ")?;
		}
		let count = if fit { "auto-fit" } else { "auto-fill" };
		write!(f, "repeat({count}, {})", Sep(repeated, " "))?;
		for track in after {
			write!(f, " {track}")?;
		}
		Ok(())
	}
}

/// `auto`, a line number or `span n`.
impl Display for GridLine {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Auto => f.write_str("auto"),
			Self::Line(n) => write!(f, "{n}"),
			Self::Span(n) => write!(f, "span {n}"),
		}
	}
}

/// The generic family keyword.
impl Display for GenericFamily {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Serif => "serif",
			Self::SansSerif => "sans-serif",
			Self::Monospace => "monospace",
			Self::Cursive => "cursive",
			Self::Fantasy => "fantasy",
			Self::SystemUi => "system-ui",
			Self::UiMonospace => "ui-monospace",
			Self::UiSansSerif => "ui-sans-serif",
			Self::UiSerif => "ui-serif",
			Self::UiRounded => "ui-rounded",
		})
	}
}

/// A quoted family name (so it never reads as a generic) or a generic
/// keyword.
impl Display for FontFamily {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Named(name) => write!(f, "{}", Quoted(name)),
			Self::Generic(g) => write!(f, "{g}"),
		}
	}
}

/// A quoted string or `attr(name)`.
impl Display for ContentItem {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Str(s) => write!(f, "{}", Quoted(s)),
			Self::Attr(name) => write!(f, "attr({})", Ident(name)),
		}
	}
}

/// `auto`, `none`, a `<dashed-ident>` or `scroll()`.
impl Display for Timeline {
	/// `scroll()` omits its default `nearest` and `block`.
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Auto => f.write_str("auto"),
			Self::None => f.write_str("none"),
			Self::Named(name) => write!(f, "{}", Ident(name)),
			Self::Scroll(scroller, axis) => {
				let scroller = match scroller {
					Scroller::Nearest => None,
					Scroller::Root => Some("root"),
					Scroller::Itself => Some("self"),
				};
				let axis = match axis {
					ScrollAxis::Block => None,
					ScrollAxis::Inline => Some("inline"),
					ScrollAxis::X => Some("x"),
					ScrollAxis::Y => Some("y"),
				};
				let words: Vec<&str> = scroller.into_iter().chain(axis).collect();
				write!(f, "scroll({})", words.join(" "))
			},
		}
	}
}

/// One `animation-range` entry: `normal`, the start alone (its end
/// `normal`), or both edges.
struct Range<'a>(&'a [Option<Length>; 2]);

impl Display for Range<'_> {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self.0 {
			[None, None] => f.write_str("normal"),
			[Some(start), None] => write!(f, "{start}"),
			[None, Some(end)] => write!(f, "normal {end}"),
			[Some(start), Some(end)] => write!(f, "{start} {end}"),
		}
	}
}

/// `all`, `none`, a property name or the unknown identifier.
impl Display for TransitionTarget {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::All => f.write_str("all"),
			Self::None => f.write_str("none"),
			Self::Property(p) => f.write_str(p.name()),
			Self::Unknown(name) => write!(f, "{}", Ident(name)),
		}
	}
}

// ---------------------------------------------------------------------------
// Native extensions
// ---------------------------------------------------------------------------

/// `text-fit` in grammar order; the default `consistent` is omitted.
impl Display for TextFit {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str(match self.mode {
			None => "none",
			Some(FitMode::Grow) => "grow",
			Some(FitMode::Shrink) => "shrink",
		})?;
		match self.target {
			FitTarget::Consistent => {},
			FitTarget::PerLine => f.write_str(" per-line")?,
			FitTarget::PerLineAll => f.write_str(" per-line-all")?,
		}
		if let Some(limit) = self.limit {
			write!(f, " {}%", limit * 100.0)?;
		}
		Ok(())
	}
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

impl Value {
	/// CSS text for this value as `property`'s parser reads it:
	/// `parse_value(property, &v.css(property).to_string())` yields `v` again
	/// for every value that property's parser produces. Differs from plain
	/// `Display` for keyword lists (space-separated where the property takes
	/// a set), the `translate` / `rotate` / `scale` properties and bare
	/// numbers the property gives a unit ([`Property::coerce`]).
	#[must_use]
	pub fn css(&self, property: Property) -> impl Display + '_ {
		fmt::from_fn(move |f| write_value(self, Some(property), f))
	}
}

impl Property {
	/// CSS text of this shorthand from `values`, its longhands' values in
	/// [`Property::longhands`] order, as CSSOM serializes a computed
	/// shorthand: a two-value `a [b]` shorthand (`gap`, `overflow`,
	/// `overscroll-behavior`, `place-items`, `place-content`,
	/// `contain-intrinsic-size`) writes one value when both are equal
	/// (Chrome's `overscroll-behavior: none none` reads back `none`); `grid`
	/// writes the one of its forms the values fit ([`write_grid`]),
	/// `text-box` its shortest form ([`write_text_box`]), `font-variant` omits
	/// reset values ([`write_font_variant`]), and `marker` writes a single
	/// shared value or nothing if the longhands differ. The others write
	/// every longhand's value, space-separated.
	#[must_use]
	pub fn shorthand_css<'v>(self, values: &'v [&'v Value]) -> impl Display + 'v {
		fmt::from_fn(move |f| {
			if let (Self::Grid, &[rows, columns, flow, auto_rows, auto_columns]) = (self, values) {
				return write_grid([rows, columns, flow, auto_rows, auto_columns], f);
			}
			if let (Self::TextBox, &[trim, edge]) = (self, values) {
				return write_text_box(trim, edge, f);
			}
			if self == Self::FontVariant
				&& let &[ligatures, caps, numeric, emoji] = values
			{
				return write_font_variant([ligatures, caps, numeric, emoji], f);
			}
			if let (Self::Marker, &[start, mid, end]) = (self, values) {
				return if start == mid && mid == end {
					write!(f, "{}", start.css(Self::MarkerStart))
				} else {
					Ok(())
				};
			}
			if matches!(self, Self::BorderInline | Self::BorderBlock)
				&& let &[w1, w2, s1, s2, c1, c2] = values
			{
				return if w1 == w2 && s1 == s2 && c1 == c2 {
					write!(
						f,
						"{} {} {}",
						w1.css(self.longhands()[0]),
						s1.css(self.longhands()[2]),
						c1.css(self.longhands()[4])
					)
				} else {
					Ok(())
				};
			}
			let pair = matches!(
				self,
				Self::Gap
					| Self::PlaceItems
					| Self::PlaceContent
					| Self::Overflow
					| Self::OverscrollBehavior
					| Self::ContainIntrinsicSize
					| Self::MarginInline
					| Self::MarginBlock
					| Self::PaddingInline
					| Self::PaddingBlock
					| Self::InsetInline
					| Self::InsetBlock
					| Self::ScrollPaddingInline
					| Self::ScrollPaddingBlock
					| Self::BorderInlineWidth
					| Self::BorderBlockWidth
					| Self::BorderInlineStyle
					| Self::BorderBlockStyle
					| Self::BorderInlineColor
					| Self::BorderBlockColor
			);
			let count = match values {
				[a, b] if pair && a == b => 1,
				_ => values.len(),
			};
			for (i, (&long, value)) in self.longhands().iter().zip(values).take(count).enumerate() {
				if i > 0 {
					f.write_str(" ")?;
				}
				write!(f, "{}", value.css(long))?;
			}
			Ok(())
		})
	}
}

/// `font-variant` omits initial operands. The `none` keyword cannot be
/// combined with another operand.
fn write_font_variant(values: [&Value; 4], f: &mut Formatter<'_>) -> fmt::Result {
	let normal = &Value::Keyword(Keyword::Normal);
	let [ligatures, other @ ..] = values;
	if let Value::Wide(wide) = ligatures {
		return if other.iter().all(|&value| value == ligatures) {
			write!(f, "{wide}")
		} else {
			Ok(())
		};
	}
	if other.iter().any(|value| matches!(value, Value::Wide(_))) {
		return Ok(());
	}
	if *ligatures == Value::Keyword(Keyword::None) {
		return if other.iter().all(|&value| value == normal) {
			f.write_str("none")
		} else {
			Ok(())
		};
	}
	let mut first = true;
	for (value, &property) in values.into_iter().zip(Property::FontVariant.longhands()) {
		if value == normal {
			continue;
		}
		if !first {
			f.write_str(" ")?;
		}
		write!(f, "{}", value.css(property))?;
		first = false;
	}
	if first { f.write_str("normal") } else { Ok(()) }
}

/// The `text-box` shorthand from its trim and edge, shortest first as
/// Chrome serializes it: `normal` for `none auto`, the edge alone when it
/// trims both sides, the trim alone when the edge is `auto`.
fn write_text_box(trim: &Value, edge: &Value, f: &mut fmt::Formatter<'_>) -> fmt::Result {
	let (trim_css, edge_css) = (trim.css(Property::TextBoxTrim), edge.css(Property::TextBoxEdge));
	match (trim, edge) {
		(Value::Keyword(Keyword::None), Value::Keyword(Keyword::Auto)) => f.write_str("normal"),
		(_, Value::Keyword(Keyword::Auto)) => write!(f, "{trim_css}"),
		(Value::Keyword(Keyword::TrimBoth), _) => write!(f, "{edge_css}"),
		_ => write!(f, "{trim_css} {edge_css}"),
	}
}

/// The `grid` shorthand from `[rows, columns, flow, auto rows, auto
/// columns]`, as Chrome serializes it (fixture `grid-shorthand.html`): the
/// `grid-template` form (`none` when both lists are) under the initial
/// auto-flow, `auto-flow dense? <auto-rows>? / <columns>` for row flow
/// without row templates, `<rows> / auto-flow dense? <auto-columns>?` for
/// column flow without column templates, else nothing (no form fits).
fn write_grid(values: [&Value; 5], f: &mut Formatter<'_>) -> fmt::Result {
	let [rows, columns, flow, auto_rows, auto_columns] = values;
	let none = |v: &Value| matches!(v, Value::Keyword(Keyword::None));
	let auto =
		|v: &Value| matches!(v, Value::GridTracks(list) if list.tracks[..] == [TrackSize::Auto]);
	let tracks = |v: &Value, p| v.css(p).to_string();
	let (column, dense) = match flow {
		Value::Keyword(Keyword::Row) => (false, false),
		Value::Keyword(Keyword::Dense) => (false, true),
		Value::Keyword(Keyword::Column) => (true, false),
		_ => (true, true),
	};
	let auto_flow = |list: &Value, p| {
		let mut text = String::from("auto-flow");
		if dense {
			text.push_str(" dense");
		}
		if !auto(list) {
			text.push(' ');
			text.push_str(&tracks(list, p));
		}
		text
	};
	let (r, c) = (Property::GridTemplateRows, Property::GridTemplateColumns);
	if !column && !dense && auto(auto_rows) && auto(auto_columns) {
		if none(rows) && none(columns) {
			return f.write_str("none");
		}
		return write!(f, "{} / {}", tracks(rows, r), tracks(columns, c));
	}
	if !column && none(rows) && auto(auto_columns) {
		let auto_flow = auto_flow(auto_rows, Property::GridAutoRows);
		return write!(f, "{auto_flow} / {}", tracks(columns, c));
	}
	if column && none(columns) && auto(auto_rows) {
		let auto_flow = auto_flow(auto_columns, Property::GridAutoColumns);
		return write!(f, "{} / {auto_flow}", tracks(rows, r));
	}
	Ok(())
}

/// CSS text in the most common form (see [`Value::css`] for the
/// property-exact one).
impl Display for Value {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write_value(self, None, f)
	}
}

/// A bare number as `property` stores it (e.g. `10px` for `width`).
fn write_number(n: f32, property: Option<Property>, f: &mut Formatter<'_>) -> fmt::Result {
	if matches!(property.and_then(Property::syntax), Some(Syntax::Angle)) {
		return write!(f, "{}", Deg(n));
	}
	match property.and_then(|p| p.number_value(n)) {
		Some(Value::Number(n)) => write!(f, "{n}"),
		None => write!(f, "{n}"),
		Some(Value::Integer(i)) => write!(f, "{i}"),
		Some(other) => write_value(&other, None, f),
	}
}

/// Serializes `value`, following `property`'s grammar when given.
fn write_value(value: &Value, property: Option<Property>, f: &mut Formatter<'_>) -> fmt::Result {
	use Property as P;
	match value {
		Value::CaretAnimation(None) => f.write_str("auto"),
		Value::CaretAnimation(Some(t)) => match t {
			[0.5, 0.5, 0.0] => f.write_str("blink"),
			[0.68, 0.32, 0.07] => f.write_str("breathe"),
			[0.5, 0.0, 0.0] => f.write_str("steady"),
			&[on, off, fade] => write!(f, "caret({}, {}, {})", Secs(on), Secs(off), Secs(fade)),
		},
		Value::Time(t) => write!(f, "{}", Secs(*t)),
		Value::LengthPair([a, b]) => write!(f, "{a} {b}"),
		Value::NumberPair(pair) => write!(f, "{} {}", pair.x, pair.y),
		Value::TextFit(fit) => write!(f, "{fit}"),
		Value::SvgPath(path) => write!(f, "path(\"{path}\")"),
		Value::Native(v) => write!(f, "{v}"),
		Value::Wide(w) => write!(f, "{w}"),
		Value::Keyword(k) => write!(f, "{k}"),
		Value::Length(l) => write!(f, "{l}"),
		Value::Number(n) if property == Some(P::CornerShape) => write!(f, "superellipse({n})"),
		Value::Number(n) => write_number(*n, property, f),
		Value::Integer(i) => match property {
			Some(P::ZIndex | P::Order | P::LineClamp) | None => write!(f, "{i}"),
			Some(_) => write_number(*i as f32, property, f),
		},
		Value::Percentage(p) => write!(f, "{p}%"),
		Value::Color(c) => write!(f, "{}", CssColor(*c)),
		Value::Url(u) => write!(f, "{}", Url(u)),
		Value::PaintUrl(paint) => {
			let (url, fallback) = paint.as_ref();
			write!(f, "{} ", Url(url))?;
			match fallback {
				PaintFallback::None => f.write_str(Keyword::None.name()),
				PaintFallback::CurrentColor => f.write_str(Keyword::CurrentColor.name()),
				PaintFallback::Color(c) => write!(f, "{}", CssColor(*c)),
			}
		},
		Value::Position(p) => write!(f, "{p}"),
		Value::Remembered(None) => f.write_str("auto none"),
		Value::Remembered(Some(l)) => write!(f, "auto {l}"),
		Value::Radius(h, v) if h == v => write!(f, "{h}"),
		Value::Radius(h, v) => write!(f, "{h} {v}"),
		Value::Images(list) => write!(f, "{}", Sep(list, ", ")),
		Value::Positions(list) => write!(f, "{}", Sep(list, ", ")),
		Value::Sizes(list) => write!(f, "{}", Sep(list, ", ")),
		Value::Repeats(list) => write!(f, "{}", Sep(list, ", ")),
		Value::Keywords(list) => {
			let sep = match property {
				Some(
					P::TextDecorationLine
					| P::Contain
					| P::TouchAction
					| P::ColorScheme
					| P::FontVariantNumeric
					| P::ScrollSnapType
					| P::ScrollSnapAlign
					| P::GridAutoFlow
					| P::TextBoxEdge
					| P::PaintOrder
					| P::AlignContent
					| P::JustifyContent,
				) => " ",
				_ => ", ",
			};
			write!(f, "{}", Sep(list, sep))
		},
		Value::Shadows(list) => write_list(list, ", ", f),
		Value::Transforms(list) => write_transforms(list, property, f),
		Value::Filters(list) => write_list(list, " ", f),
		Value::Timings(list) => write!(f, "{}", Sep(list, ", ")),
		Value::Times(list) => {
			for (i, t) in list.iter().enumerate() {
				if i > 0 {
					f.write_str(", ")?;
				}
				write!(f, "{}", Secs(*t))?;
			}
			Ok(())
		},
		Value::TransitionProperties(list) => write!(f, "{}", Sep(list, ", ")),
		Value::AnimationNames(list) => {
			for (i, name) in list.iter().enumerate() {
				if i > 0 {
					f.write_str(", ")?;
				}
				write!(f, "{}", AnimationName(name.as_deref()))?;
			}
			Ok(())
		},
		Value::IterationCounts(list) => {
			for (i, n) in list.iter().enumerate() {
				if i > 0 {
					f.write_str(", ")?;
				}
				write!(f, "{}", IterationCount(*n))?;
			}
			Ok(())
		},
		Value::Timelines(list) => write!(f, "{}", Sep(list, ", ")),
		Value::Ranges(list) => {
			for (i, range) in list.iter().enumerate() {
				if i > 0 {
					f.write_str(", ")?;
				}
				write!(f, "{}", Range(range))?;
			}
			Ok(())
		},
		Value::GridTracks(list) => write!(f, "{list}"),
		Value::GridPlacement(start, GridLine::Auto) => write!(f, "{start}"),
		Value::GridPlacement(start, end) => write!(f, "{start} / {end}"),
		Value::FontFamilies(list) => write!(f, "{}", Sep(list, ", ")),
		Value::FontLigatures(ligatures) => {
			let mut keywords = ligatures.keywords();
			let Some(first) = keywords.next() else {
				return f.write_str("normal");
			};
			write!(f, "{first}")?;
			for keyword in keywords {
				write!(f, " {keyword}")?;
			}
			Ok(())
		},
		Value::FontOblique(angle) => write!(f, "oblique {}", Deg(*angle)),
		Value::FontVariations(list) => {
			for (i, (tag, value)) in list.iter().enumerate() {
				if i != 0 {
					f.write_str(", ")?;
				}
				let tag = str::from_utf8(tag).map_err(|_| fmt::Error)?;
				write!(f, "{} {value}", Quoted(tag))?;
			}
			Ok(())
		},
		Value::Content(list) => write!(f, "{}", Sep(list, " ")),
		Value::Dashes(list) => write_list(list, ", ", f),
		Value::ClipPath(clip) => write!(f, "{clip}"),
		Value::Idents(list) => {
			for (i, name) in list.iter().enumerate() {
				if i > 0 {
					f.write_str(", ")?;
				}
				write!(f, "{}", Ident(name))?;
			}
			Ok(())
		},
		Value::Colors(list) => {
			for (i, c) in list.iter().enumerate() {
				if i > 0 {
					f.write_str(" ")?;
				}
				write!(f, "{}", CssColor(*c))?;
			}
			Ok(())
		},
		Value::Str(s) => write!(f, "{}", Quoted(s)),
		Value::Ident(name) => write!(f, "{}", Ident(name)),
	}
}

fn write_transform_suffix(list: &Transform, start: usize, f: &mut Formatter<'_>) -> fmt::Result {
	let mut ops = list.iter().skip(start);
	let Some(first) = ops.next() else {
		return f.write_str("none");
	};
	write!(f, "{first}")?;
	for op in ops {
		write!(f, " {op}")?;
	}
	Ok(())
}

/// A transform list, in the `translate` / `rotate` / `scale` property syntax
/// for those properties.
fn write_transforms(
	list: &Transform,
	property: Option<Property>,
	f: &mut Formatter<'_>,
) -> fmt::Result {
	if !matches!(property, Some(Property::Translate | Property::Rotate | Property::Scale)) {
		return write_transform_suffix(list, 0, f);
	}
	match (property, list.single().as_deref()) {
		(Some(Property::Translate), Some(Op::Translate(x, y, z))) => {
			write!(f, "{x}")?;
			if *z != Length::ZERO {
				write!(f, " {y} {z}")
			} else if *y != Length::ZERO {
				write!(f, " {y}")
			} else {
				Ok(())
			}
		},
		(Some(Property::Rotate), Some(&Op::Rotate { x, y, z, angle })) => match [x, y, z] {
			[0.0, 0.0, 1.0] => write!(f, "{}", Deg(angle)),
			[1.0, 0.0, 0.0] => write!(f, "x {}", Deg(angle)),
			[0.0, 1.0, 0.0] => write!(f, "y {}", Deg(angle)),
			_ => write!(f, "{x} {y} {z} {}", Deg(angle)),
		},
		(Some(Property::Scale), Some(&Op::Scale(x, y, z))) => {
			if z != 1.0 {
				write!(f, "{x} {y} {z}")
			} else if y != x {
				write!(f, "{x} {y}")
			} else {
				write!(f, "{x}")
			}
		},
		_ => write_transform_suffix(list, 0, f),
	}
}

/// The value text: a typed value in its common form, or the raw text.
impl Display for DeclValue {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Value(v) => write!(f, "{v}"),
			Self::Unresolved(raw) => f.write_str(raw),
			Self::Bound(binding) => Display::fmt(binding, f),
			Self::Custom { value, .. } => f.write_str(value),
		}
	}
}

/// `property: value [!important]`; custom properties print their `--name`.
impl Display for Declaration {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match &self.value {
			DeclValue::Custom { name, value } => write!(f, "{}: {value}", Ident(name))?,
			DeclValue::Value(v) => write!(f, "{}: {}", self.property.name(), v.css(self.property))?,
			value => write!(f, "{}: {value}", self.property.name())?,
		}
		if self.important {
			f.write_str(" !important")?;
		}
		Ok(())
	}
}

// ---------------------------------------------------------------------------
// Selectors and media queries
// ---------------------------------------------------------------------------

/// The text joining two compounds: ` `, ` > `, ` + ` or ` ~ `.
impl Display for Combinator {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Descendant => " ",
			Self::Part => "::part",
			Self::Child => " > ",
			Self::NextSibling => " + ",
			Self::SubsequentSibling => " ~ ",
		})
	}
}

/// The operator (empty for [`AttrOp::Exists`]).
impl Display for AttrOp {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Exists => "",
			Self::Equals => "=",
			Self::Includes => "~=",
			Self::DashMatch => "|=",
			Self::Prefix => "^=",
			Self::Suffix => "$=",
			Self::Substring => "*=",
		})
	}
}

/// `[name]` or `[name op "value"[ i]]`.
impl Display for AttrSelector {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write!(f, "[{}", Ident(&self.name))?;
		if self.op != AttrOp::Exists {
			write!(f, "{}{}", self.op, Quoted(&self.value))?;
			if self.case_insensitive {
				f.write_str(" i")?;
			}
		}
		f.write_str("]")
	}
}

/// `An+B`: `3`, `2n+1`, `-n+3`, `n`.
impl Display for Nth {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match self.a {
			0 => return write!(f, "{}", self.b),
			1 => f.write_str("n")?,
			-1 => f.write_str("-n")?,
			a => write!(f, "{a}n")?,
		}
		match self.b {
			0 => Ok(()),
			b if b > 0 => write!(f, "+{b}"),
			b => write!(f, "{b}"),
		}
	}
}

/// `::name`.
impl Display for PseudoElement {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		let text = match self {
			Self::Before => "::before",
			Self::After => "::after",
			Self::Placeholder => "::placeholder",
			Self::Selection => "::selection",
			Self::Marker => "::marker",
			Self::WebkitScrollbar => "::-webkit-scrollbar",
			Self::SpellingError => "::spelling-error",
			Self::Highlight(name) => {
				f.write_str("::highlight(")?;
				name.with_name(|text| serialize_identifier(text, f))?;
				")"
			},
		};
		f.write_str(text)
	}
}

/// `:name` or `:name(args)`.
impl Display for PseudoClass {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		/// `:name(An+B[ of compounds])`.
		fn nth(f: &mut Formatter<'_>, name: &str, nth: Nth, of: Option<&[Compound]>) -> fmt::Result {
			write!(f, ":{name}({nth}")?;
			if let Some(list) = of {
				write!(f, " of {}", Sep(list, ", "))?;
			}
			f.write_str(")")
		}
		match self {
			Self::Hover => f.write_str(":hover"),
			Self::Active => f.write_str(":active"),
			Self::Focus => f.write_str(":focus"),
			Self::FocusVisible => f.write_str(":focus-visible"),
			Self::FocusWithin => f.write_str(":focus-within"),
			Self::FirstChild => f.write_str(":first-child"),
			Self::LastChild => f.write_str(":last-child"),
			Self::OnlyChild => f.write_str(":only-child"),
			Self::NthChild(n, of) => nth(f, "nth-child", *n, of.as_deref()),
			Self::NthLastChild(n, of) => nth(f, "nth-last-child", *n, of.as_deref()),
			Self::NthOfType(Nth::FIRST) => f.write_str(":first-of-type"),
			Self::NthOfType(n) => nth(f, "nth-of-type", *n, None),
			Self::NthLastOfType(Nth::FIRST) => f.write_str(":last-of-type"),
			Self::NthLastOfType(n) => nth(f, "nth-last-of-type", *n, None),
			Self::Root => f.write_str(":root"),
			Self::Host => f.write_str(":host"),
			Self::Scope => f.write_str(":scope"),
			Self::Empty => f.write_str(":empty"),
			Self::Checked => f.write_str(":checked"),
			Self::BackdropDark => f.write_str(":-stencil-backdrop-dark"),
			Self::BackdropLight => f.write_str(":-stencil-backdrop-light"),
			Self::BackdropBusy => f.write_str(":-stencil-backdrop-busy"),
			Self::Disabled => f.write_str(":disabled"),
			Self::Not(list) => write!(f, ":not({})", Sep(list, ", ")),
			Self::Is(list) => write!(f, ":is({})", Sep(list, ", ")),
			Self::Where(list) => write!(f, ":where({})", Sep(list, ", ")),
			Self::Has(list) => {
				f.write_str(":has(")?;
				for (i, selector) in list.iter().enumerate() {
					if i > 0 {
						f.write_str(", ")?;
					}
					// The link to the anchor; a descendant step goes unwritten.
					match selector.parts.first() {
						Some((Combinator::Child, _)) => f.write_str("> ")?,
						Some((Combinator::NextSibling, _)) => f.write_str("+ ")?,
						Some((Combinator::SubsequentSibling, _)) => f.write_str("~ ")?,
						_ => {},
					}
					write!(f, "{selector}")?;
				}
				f.write_str(")")
			},
		}
	}
}

/// `tag#id.class[attr]:pseudo`, or `*` when unconstrained.
impl Display for Compound {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		if self.is_universal() {
			return f.write_str("*");
		}
		if let Some(tag) = &self.tag {
			write!(f, "{}", Ident(tag))?;
		}
		if let Some(id) = &self.id {
			write!(f, "#{}", Ident(id))?;
		}
		for class in &self.classes {
			write!(f, ".{}", Ident(class))?;
		}
		for attr in &self.attrs {
			write!(f, "{attr}")?;
		}
		for pseudo in &self.pseudo {
			write!(f, "{pseudo}")?;
		}
		Ok(())
	}
}

/// Compounds joined by their combinators, then the pseudo-element
/// (`a > b.c + d::before`; a bare pseudo-element drops the `*`).
impl Display for Selector {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		let last = self.parts.len().saturating_sub(1);
		for (i, (combinator, compound)) in self.parts.iter().enumerate() {
			if *combinator == Combinator::Part
				&& let Some(part) = compound.attrs.first()
			{
				write!(f, "::part({})", part.value)?;
				for state in &compound.pseudo {
					write!(f, "{state}")?;
				}
				continue;
			}
			if i > 0 {
				write!(f, "{combinator}")?;
			}
			if !(i == last && self.pseudo_element.is_some() && compound.is_universal()) {
				write!(f, "{compound}")?;
			}
		}
		match self.pseudo_element {
			Some(pe) => write!(f, "{pe}"),
			None => Ok(()),
		}
	}
}

/// The `@media` prelude: features joined by `and`, `all` when there are
/// none. A never-matching query adds the opposite of its `prefers-contrast`
/// (else `prefers-reduced-transparency` or `prefers-color-scheme`) feature.
/// Without any, it prints contradictory contrast conditions.
impl Display for MediaQuery {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		let mut first = true;
		let mut feature = |f: &mut Formatter<'_>, args: fmt::Arguments<'_>| -> fmt::Result {
			if !first {
				f.write_str(" and ")?;
			}
			first = false;
			f.write_fmt(args)
		};
		let transparency = |reduce: bool| if reduce { "reduce" } else { "no-preference" };
		let contrast = |more: bool| if more { "more" } else { "no-preference" };
		if let Some(w) = self.max_width {
			feature(f, format_args!("(max-width: {w}px)"))?;
		}
		if let Some(h) = self.max_height {
			feature(f, format_args!("(max-height: {h}px)"))?;
		}
		if self.reduced_motion {
			feature(f, format_args!("(prefers-reduced-motion: reduce)"))?;
		}
		if let Some(t) = self.reduced_transparency {
			feature(f, format_args!("(prefers-reduced-transparency: {})", transparency(t)))?;
		}
		if let Some(c) = self.increased_contrast {
			feature(f, format_args!("(prefers-contrast: {})", contrast(c)))?;
		}
		let scheme = |dark: bool| if dark { "dark" } else { "light" };
		if let Some(s) = self.color_scheme {
			feature(f, format_args!("(prefers-color-scheme: {})", scheme(s == Scheme::Dark)))?;
		}
		if self.never_matches {
			match (self.increased_contrast, self.reduced_transparency, self.color_scheme) {
				(Some(c), ..) => feature(f, format_args!("(prefers-contrast: {})", contrast(!c))),
				(None, Some(t), _) => {
					feature(f, format_args!("(prefers-reduced-transparency: {})", transparency(!t)))
				},
				(None, None, Some(s)) => {
					feature(f, format_args!("(prefers-color-scheme: {})", scheme(s != Scheme::Dark)))
				},
				(None, None, None) => feature(
					f,
					format_args!("(prefers-contrast: more) and (prefers-contrast: no-preference)"),
				),
			}?;
		}
		if first {
			f.write_str("all")?;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{parse_inline, parse_selectors, parse_stylesheet, parse_value};

	/// Parses `text`, serializes for `property`, reparses and compares; also
	/// checks plain `Display` agrees where the property cannot matter.
	#[track_caller]
	fn round_trip(property: Property, text: &str) -> String {
		let v1 = parse_value(property, text).unwrap_or_else(|e| panic!("{text}: {e}"));
		let out = v1.css(property).to_string();
		let v2 = parse_value(property, &out)
			.unwrap_or_else(|e| panic!("{}: {text} -> {out}: {e}", property.name()));
		assert_eq!(v1, v2, "{}: {text} -> {out}", property.name());
		let property_free = !matches!(
			v1,
			Value::Keywords(_) | Value::Transforms(_) | Value::Number(_) | Value::Integer(_)
		);
		if property_free {
			assert_eq!(v1.to_string(), out, "{}: {text}", property.name());
		}
		out
	}

	/// Round-trips every text for one property.
	#[track_caller]
	fn all(property: Property, texts: &[&str]) {
		for text in texts {
			round_trip(property, text);
		}
	}

	#[test]
	fn initial_values_round_trip() {
		for &p in Property::BUILTIN_LONGHANDS {
			if let Some(css) = p.initial_css()
				&& parse_value(p, css).is_ok()
			{
				round_trip(p, css);
			}
		}
	}

	#[test]
	fn wide_keywords_and_keywords() {
		for p in [Property::Color, Property::Width, Property::Display] {
			all(p, &["inherit", "initial", "unset"]);
		}
		all(Property::Display, &["block", "inline-flex", "-webkit-box", "none"]);
		all(Property::Cursor, &["not-allowed", "nwse-resize"]);
		assert_eq!(Value::Wide(CssWide::Unset).to_string(), "unset");
		assert_eq!(Value::Keyword(Keyword::FlexStart).to_string(), "flex-start");
	}

	#[test]
	fn lengths_and_calc() {
		all(Property::Width, &[
			"10px",
			"50%",
			"12.5%",
			"33.3333%",
			"2em",
			"4ch",
			"10vw",
			"5vh",
			"-0.75px",
			"0",
			"auto",
			"min-content",
			"calc(100% - 20px)",
			"calc((1em + 2px) * 3)",
			"calc(80ch - 1em)",
			"2rem",
			"3ex",
			"4cap",
			"5ic",
			"6lh",
			"7rlh",
			"8vi",
			"9vb",
			"10vmin",
			"11vmax",
			"clamp(1rem, calc(max(2ex, min(5ch, 4cap)) + 1rlh), 25vmin)",
			"calc(100% - (10px + 2em))",
			"calc(100% - (10px - 2em))",
			"calc(2em * (3 / 4px))",
			"calc(10px + 2em * 3 - 5%)",
			"min(10px, 5%)",
			"max(1em, 10px, 2vw)",
			"clamp(10px, 5vw, 40px)",
			"calc(min(10px, 5%) + 1em)",
		]);
		all(Property::Top, &["auto", "-10px"]);
		all(Property::MaxWidth, &["none", "100vw"]);
		all(Property::BorderTopWidth, &["thin", "medium", "thick", "2px"]);
		all(Property::StrokeWidth, &["2", "1.5px"]);
		all(Property::VerticalAlign, &["middle", "-2px"]);
		all(Property::RowGap, &["normal", "1em"]);
		all(Property::Perspective, &["none", "800px"]);
		all(Property::FontSize, &["13px", "1.25em", "calc(1em + 1vw)"]);
	}

	#[test]
	fn calc_limits_arithmetic_across_groups_and_precedence() {
		for step in [" + 1%", " - 1%", " * 1", " / 1"] {
			let text = format!("calc(1px{})", step.repeat(512));
			assert!(parse_value(Property::Width, &text).is_err(), "{step}");
		}

		let tail = " + 1%".repeat(511);
		round_trip(Property::Width, &format!("calc(1px{tail})"));
		for text in [
			format!("calc((1px{tail}) + 1%)"),
			format!("calc(calc(1px{tail}) + 1%)"),
			format!("calc(1px * 1{tail})"),
		] {
			assert!(parse_value(Property::Width, &text).is_err(), "{text}");
		}
	}

	#[test]
	fn numbers_integers_and_coercion() {
		all(Property::Opacity, &["0.5", "50%", "1", "0"]);
		all(Property::FlexGrow, &["2", "0.25"]);
		all(Property::LineHeight, &["1.5", "normal", "20px", "1.2em"]);
		all(Property::FontWeight, &["bold", "normal", "350", "bolder", "lighter"]);
		all(Property::ZIndex, &["-3", "auto", "10"]);
		all(Property::Order, &["2"]);
		all(Property::LineClamp, &["3", "none"]);
		all(Property::TextFit, &[
			"none",
			"grow",
			"shrink",
			"grow per-line",
			"shrink per-line-all",
			"grow 300%",
			"shrink per-line 50%",
		]);
		assert_eq!(
			parse_value(Property::TextFit, "grow consistent")
				.expect("parses")
				.to_string(),
			"grow"
		);
		assert!(parse_value(Property::TextFit, "per-line grow").is_err(), "order is fixed");
		assert!(parse_value(Property::TextFit, "shrink -5%").is_err());
		all(Property::Zoom, &["normal", "150%", "0.5"]);
		all(Property::TabSize, &["4", "20px"]);
		assert_eq!(Value::Number(10.0).css(Property::Width).to_string(), "10px");
		assert_eq!(
			Value::Integer(4)
				.css(Property::BorderTopLeftRadius)
				.to_string(),
			"4px"
		);
		assert_eq!(Value::Integer(4).css(Property::ZIndex).to_string(), "4");
		assert_eq!(
			Value::Number(2.0)
				.css(Property::StrokeDasharray)
				.to_string(),
			"2px"
		);
		assert_eq!(Value::Percentage(12.5).to_string(), "12.5%");
	}

	#[test]
	fn colors() {
		all(Property::Color, &[
			"#ff0000",
			"#abc",
			"#12345680",
			"red",
			"rebeccapurple",
			"transparent",
			"currentColor",
			"rgb(10 20 30 / 0.5)",
			"rgba(10, 20, 30, 0.3)",
			"rgb(12.5 100.25 3)",
			"rgb(10% 33.3% 66.7%)",
			"hsl(120 50% 50%)",
			"hsl(200deg 30% 40% / 0.7)",
			"hsla(10, 80%, 33%, 0.25)",
			"oklch(0.7 0.1 200)",
			"oklch(0.5 0.2 30 / 40%)",
			"oklab(0.5 0.1 -0.1)",
			"color-mix(in oklch, red 30%, blue)",
			"color-mix(in srgb, #fff, #000 25%)",
			"rgb(from #336699 r g b / 50%)",
			"hsl(from red calc(h + 30) s l)",
		]);
		all(Property::CaretColor, &["auto", "#00ff00"]);
		all(Property::AccentColor, &["auto", "#3d6fff"]);
		assert_eq!(CssColor(Rgba::new(1.0, 0.0, 0.0, 1.0)).to_string(), "#ff0000");
		assert_eq!(CssColor(Rgba::new(0.0, 0.0, 0.0, 0.5)).to_string(), "rgb(0 0 0 / 0.5)");
		assert_eq!(CssColor(Rgba::TRANSPARENT).to_string(), "#00000000");
		// Every f32 channel parses back bit-identically.
		for c in [0.1_f32, 0.333_333_34, 0.999_999_9, 1e-7, 0.5, 0.123_456_79] {
			let text = format!("color: {}", CssColor(Rgba::new(c, 1.0 - c, c / 3.0, 1.0)));
			let mut errors = Vec::new();
			let decls = parse_inline(&text, Some(&mut errors));
			assert!(errors.is_empty(), "{text}: {errors:?}");
			assert_eq!(
				decls[0].value,
				DeclValue::Value(Value::Color(Rgba::new(c, 1.0 - c, c / 3.0, 1.0))),
				"{text}"
			);
		}
	}

	#[test]
	fn positions_and_radii() {
		all(Property::TransformOrigin, &["left top", "center", "10px 20px", "right 30%", "bottom"]);
		all(Property::PerspectiveOrigin, &["25% 75%"]);
		all(Property::TransformBox, &[
			"content-box",
			"border-box",
			"fill-box",
			"stroke-box",
			"view-box",
		]);
		all(Property::ObjectPosition, &["top", "10% -30px", "bottom 10% right 20px"]);
		for bad in ["left right", "bottom 10%", "bottom 10% top 20%", "right top 5px"] {
			assert!(parse_value(Property::ObjectPosition, bad).is_err(), "{bad}");
		}
		all(Property::BackgroundPosition, &[
			"left top, right 10px bottom 20px, center, 10px 30%",
			"calc(100% - 4px) 0",
		]);
		all(Property::MaskPosition, &["center"]);
		all(Property::BorderTopLeftRadius, &["10px", "10px 20%", "50%"]);
		all(Property::CornerShape, &[
			"round",
			"squircle",
			"continuous",
			"superellipse(3)",
			"superellipse(1.5)",
			"superellipse(-1)",
		]);
		for bad in ["superellipse()", "superellipse(2px)", "bevel", "round round", "2"] {
			assert!(parse_value(Property::CornerShape, bad).is_err(), "{bad}");
		}
		all(Property::StencilRim, &[
			"none",
			"linear-gradient(180deg, #ffffff, rgb(255 255 255 / 0.3) 140px, rgb(255 255 255 / 0.55))",
		]);
		assert!(parse_value(Property::StencilRim, "none, none").is_err());
		all(Property::StencilRimWidth, &["hairline", "1px", "0.5px"]);
		for bad in ["50%", "-1px", "thin"] {
			assert!(parse_value(Property::StencilRimWidth, bad).is_err(), "{bad}");
		}
	}

	#[test]
	fn images_and_layers() {
		all(Property::BackgroundImage, &[
			"none",
			"url(a.png)",
			"url(\"data:image/png;base64,AAA=\")",
			"url('quote\"d.png')",
			"linear-gradient(red, blue)",
			"linear-gradient(45deg, red 10%, blue 20% 40%, #0f0)",
			"linear-gradient(to right bottom, red, blue)",
			"linear-gradient(to right in srgb-linear, red, blue)",
			"linear-gradient(in srgb-linear, black, white)",
			"repeating-radial-gradient(in srgb-linear circle, red 20%, blue 60%)",
			"radial-gradient(circle at center in srgb-linear, red, blue)",
			"conic-gradient(from 25deg at 20% 30% in srgb-linear, red, blue)",
			"linear-gradient(to left top, red, blue)",
			"linear-gradient(to left, red, blue)",
			"linear-gradient(to top, red, blue)",
			"linear-gradient(to right, red, blue)",
			"linear-gradient(0.25turn, red, blue)",
			"repeating-linear-gradient(to top, rgb(0 0 0 / 0.5) 0px, transparent 10px)",
			"radial-gradient(red, blue)",
			"radial-gradient(circle, red, blue)",
			"radial-gradient(20px, red, blue)",
			"radial-gradient(circle 20px at 10px 20px, red, blue)",
			"radial-gradient(ellipse 10px 20% at left top, red, blue)",
			"radial-gradient(closest-side, red, blue)",
			"radial-gradient(circle closest-corner at 10% 10%, red, blue)",
			"repeating-radial-gradient(farthest-side at 30% 40%, red, blue 10px)",
			"conic-gradient(red, blue)",
			"conic-gradient(from 45deg, red 0 25%, blue 90deg 50%, #0f0)",
			"conic-gradient(at 10px 30%, red, blue)",
			"conic-gradient(from 0.5turn at left top, red, blue)",
			"repeating-conic-gradient(red 0 10%, blue 10% 20%)",
			"linear-gradient(red, blue), url(x.svg), none",
		]);
		all(Property::MaskImage, &[
			"linear-gradient(black, transparent)",
			"conic-gradient(from 90deg, black, transparent)",
		]);
		let image = |text| parse_value(Property::BackgroundImage, text);
		assert_ne!(
			image("linear-gradient(in srgb-linear, red, blue)").expect("parses"),
			image("linear-gradient(in srgb, red, blue)").expect("parses"),
		);
		assert_eq!(
			image("conic-gradient(red 90deg, blue 0.5turn)").expect("parses"),
			image("conic-gradient(red 25%, blue 50%)").expect("parses"),
			"angle stops are fractions of a turn"
		);
		assert_eq!(
			image("conic-gradient(from calc(7 * 6deg - 0.5turn), red, blue)").expect("parses"),
			image("conic-gradient(from -138deg, red, blue)").expect("parses"),
			"math over angles folds at parse time"
		);
		for bad in [
			"conic-gradient(red 10px, blue)",
			"conic-gradient(from 10%, red, blue)",
			"conic-gradient(from 90deg red, blue)",
			"conic-gradient(from calc(6deg + 2), red, blue)",
			"conic-gradient(from calc(7 * 6), red, blue)",
		] {
			assert!(image(bad).is_err(), "{bad} should be rejected");
		}
		all(Property::ListStyleImage, &["url(x.png)", "none", "linear-gradient(red, blue)"]);
		all(Property::BackgroundSize, &[
			"cover, contain, auto, 10px, auto 20px, 10px 50%",
			"auto auto",
		]);
		all(Property::MaskSize, &["contain"]);
		all(Property::BackgroundRepeat, &[
			"repeat-x, repeat-y, no-repeat, space round, repeat",
			"repeat no-repeat",
		]);
		all(Property::MaskRepeat, &["no-repeat"]);
	}

	#[test]
	fn scroll_driven_animation_values() {
		all(Property::AnimationTimeline, &[
			"auto",
			"none, --pane",
			"scroll()",
			"scroll(root)",
			"scroll(self x)",
			"scroll(inline), auto",
		]);
		assert_eq!(round_trip(Property::AnimationTimeline, "scroll(block nearest)"), "scroll()");
		assert_eq!(round_trip(Property::AnimationTimeline, "scroll(y root)"), "scroll(root y)");
		all(Property::AnimationRange, &["normal", "0px 64px", "10%", "normal 2em, 0px 50%"]);
		assert_eq!(round_trip(Property::AnimationRange, "8px normal"), "8px");
		all(Property::ScrollTimelineName, &["none", "--pane", "--a, --b"]);
		all(Property::ScrollTimelineAxis, &["block", "x, inline"]);
		all(Property::TimelineScope, &["none", "all", "--pane"]);
		for bad in ["scroll(root self)", "scroll(x y)", "pane", "--a --b"] {
			assert!(parse_value(Property::AnimationTimeline, bad).is_err(), "{bad}");
		}
		assert!(parse_value(Property::ScrollTimelineName, "pane").is_err());
		assert!(parse_value(Property::AnimationRange, "0px 1px 2px").is_err());
	}

	#[test]
	fn keyword_lists() {
		all(Property::BackgroundClip, &["border-box, text", "padding-box"]);
		all(Property::BackgroundOrigin, &["content-box, border-box"]);
		all(Property::MaskClip, &["no-clip"]);
		all(Property::MaskComposite, &["add, exclude"]);
		all(Property::MaskMode, &["alpha, luminance"]);
		all(Property::AnimationDirection, &["normal, alternate-reverse"]);
		all(Property::AnimationFillMode, &["both, forwards"]);
		all(Property::AnimationPlayState, &["paused, running"]);
		all(Property::TextDecorationLine, &["underline line-through", "none", "overline"]);
		all(Property::Contain, &[
			"none",
			"strict",
			"content",
			"inline-size",
			"size layout paint",
			"style paint",
		]);
		assert!(parse_value(Property::Contain, "size inline-size").is_err());
		assert!(parse_value(Property::Contain, "paint paint").is_err());
		all(Property::TouchAction, &["pan-x pan-y", "manipulation", "pinch-zoom"]);
		all(Property::ColorScheme, &["light dark", "normal", "dark"]);
		all(Property::FontVariantNumeric, &["tabular-nums slashed-zero", "normal"]);
		all(Property::ScrollSnapType, &["x mandatory", "both", "none"]);
		all(Property::ScrollSnapAlign, &["start center", "end"]);
	}

	#[test]
	fn font_variant_ligatures_round_trips_and_controls_only_selected_features() {
		let property = Property::FontVariantLigatures;
		all(property, &[
			"normal",
			"none",
			"no-common-ligatures no-discretionary-ligatures no-historical-ligatures no-contextual",
		]);
		let source = "No-Contextual historical-ligatures no-discretionary-ligatures common-ligatures";
		assert_eq!(
			round_trip(property, source),
			"common-ligatures no-discretionary-ligatures historical-ligatures no-contextual"
		);
		let mixed = parse_value(property, source).unwrap().ligatures();
		assert_eq!(crate::Ligatures::from_bits(mixed.bits()), mixed);
		assert!(mixed.features().eq([
			(*b"liga", 1),
			(*b"clig", 1),
			(*b"dlig", 0),
			(*b"hlig", 1),
			(*b"calt", 0),
		]));

		let normal = parse_value(property, "normal").unwrap().ligatures();
		let none = parse_value(property, "none").unwrap().ligatures();
		let common = parse_value(property, "common-ligatures")
			.unwrap()
			.ligatures();
		assert!(normal.features().next().is_none());
		assert!(none.features().eq([
			(*b"liga", 0),
			(*b"clig", 0),
			(*b"dlig", 0),
			(*b"hlig", 0),
			(*b"calt", 0),
		]));
		assert!(common.with_defaults(none).features().eq([
			(*b"liga", 1),
			(*b"clig", 1),
			(*b"dlig", 0),
			(*b"hlig", 0),
			(*b"calt", 0),
		]));
	}

	#[test]
	fn font_variant_ligatures_rejects_repeated_or_mixed_exclusive_operands() {
		for property in [Property::FontVariantLigatures, Property::FontVariant] {
			for source in [
				"common-ligatures COMMON-LIGATURES",
				"common-ligatures no-common-ligatures",
				"no-discretionary-ligatures discretionary-ligatures",
				"historical-ligatures no-historical-ligatures",
				"no-contextual contextual",
				"normal contextual",
				"common-ligatures none",
			] {
				assert!(crate::parse_expanded(property, source).is_err(), "{property:?}: {source}");
			}
		}
		assert!(crate::parse_expanded(Property::FontVariant, "none small-caps").is_err());
	}

	#[test]
	fn font_variant_shorthand_omits_reset_operands() {
		let property = Property::FontVariant;
		for (source, expected) in [
			("normal", "normal"),
			("none", "none"),
			("small-caps", "small-caps"),
			("tabular-nums slashed-zero", "tabular-nums slashed-zero"),
			("tabular-nums small-caps slashed-zero", "small-caps tabular-nums slashed-zero"),
			(
				"tabular-nums emoji no-contextual small-caps common-ligatures",
				"common-ligatures no-contextual small-caps tabular-nums emoji",
			),
			(
				"small-caps no-common-ligatures no-discretionary-ligatures no-historical-ligatures \
				 no-contextual",
				"no-common-ligatures no-discretionary-ligatures no-historical-ligatures no-contextual \
				 small-caps",
			),
			("inherit", "inherit"),
		] {
			let expanded = crate::parse_expanded(property, source).unwrap();
			let [(_, ligatures), (_, caps), (_, numeric), (_, emoji)] = expanded.as_slice() else {
				panic!("expected the four font-variant longhands");
			};
			let css = property
				.shorthand_css(&[ligatures, caps, numeric, emoji])
				.to_string();
			assert_eq!(css, expected, "{source}");
			assert_eq!(crate::parse_expanded(property, &css).unwrap(), expanded);
			if source == "none" {
				assert_eq!(ligatures.ligatures(), crate::Ligatures::NONE);
			}
		}
		let none = Value::Keyword(Keyword::None);
		let caps = Value::Keyword(Keyword::SmallCaps);
		let normal = Value::Keyword(Keyword::Normal);
		assert_eq!(
			property
				.shorthand_css(&[&none, &caps, &normal, &normal])
				.to_string(),
			""
		);
	}

	#[test]
	fn font_shorthand_resets_ligatures() {
		let declarations = parse_inline("font-variant-ligatures: none; font: 16px serif", None);
		let ligatures = declarations
			.iter()
			.rev()
			.find(|declaration| declaration.property == Property::FontVariantLigatures)
			.unwrap();
		assert!(matches!(&ligatures.value, DeclValue::Value(Value::Keyword(Keyword::Normal))));
	}

	#[test]
	fn text_box_family() {
		use Keyword as K;
		let kw = Value::Keyword;
		let (trim, edge) = (Property::TextBoxTrim, Property::TextBoxEdge);
		all(trim, &["none", "trim-start", "trim-end", "trim-both"]);
		all(edge, &["auto", "text", "cap alphabetic", "ex", "ideographic", "ideographic-ink text"]);
		// A lone over edge implies its own under keyword where one exists, else
		// `text`: the implied pair serializes as the lone keyword.
		assert_eq!(parse_value(edge, "cap text").ok(), Some(kw(K::Cap)));
		assert_eq!(parse_value(edge, "text text").ok(), Some(kw(K::Text)));
		assert_eq!(parse_value(edge, "ideographic ideographic").ok(), Some(kw(K::Ideographic)));
		assert_eq!(
			parse_value(edge, "text alphabetic").ok(),
			Some(Value::Keywords([K::Text, K::Alphabetic].into()))
		);
		for (property, bad) in [
			(trim, "trim-start trim-end"),
			(trim, "auto"),
			(edge, "alphabetic"),
			(edge, "cap cap"),
			(edge, "text alphabetic text"),
			(edge, "auto text"),
			(edge, "none"),
		] {
			assert!(parse_value(property, bad).is_err(), "{}: {bad} parsed", property.name());
		}
		let expanded = |text: &str| crate::parse_expanded(Property::TextBox, text).ok();
		let pair = |t, e: Value| Some(vec![(trim, kw(t)), (edge, e)]);
		assert_eq!(expanded("normal"), pair(K::None, kw(K::Auto)));
		// A trim alone keeps the edge `auto`; an edge alone trims both sides.
		assert_eq!(expanded("trim-start"), pair(K::TrimStart, kw(K::Auto)));
		assert_eq!(
			expanded("cap alphabetic"),
			pair(K::TrimBoth, Value::Keywords([K::Cap, K::Alphabetic].into()))
		);
		assert_eq!(expanded("ex"), pair(K::TrimBoth, kw(K::Ex)));
		assert_eq!(expanded("trim-end text"), pair(K::TrimEnd, kw(K::Text)));
		assert_eq!(expanded("cap trim-both"), pair(K::TrimBoth, kw(K::Cap)));
		for bad in [
			"",
			"normal trim-both",
			"trim-start trim-end",
			"cap ex",
			"text cap",
			"alphabetic",
			"trim-both cap,",
		] {
			assert_eq!(expanded(bad), None, "{bad} parsed");
		}
		// Serialized shortest first, and read back the same.
		for (text, css) in [
			("normal", "normal"),
			("none auto", "normal"),
			("trim-both", "trim-both"),
			("trim-both cap alphabetic", "cap alphabetic"),
			("trim-start", "trim-start"),
			("trim-end ex", "trim-end ex"),
			("none text", "none text"),
		] {
			let values: Vec<Value> = expanded(text)
				.unwrap()
				.into_iter()
				.map(|(_, v)| v)
				.collect();
			let refs: Vec<&Value> = values.iter().collect();
			let out = Property::TextBox.shorthand_css(&refs).to_string();
			assert_eq!(out, css, "{text}");
			assert_eq!(expanded(&out), expanded(text), "{text} -> {out}");
		}
	}

	#[test]
	fn content_alignment_overflow_position() {
		all(Property::AlignContent, &["center", "safe center", "unsafe end", "space-between"]);
		all(Property::JustifyContent, &["safe flex-start", "unsafe right"]);
		for bad in ["safe", "safe space-between", "center safe", "safe unsafe center"] {
			assert!(parse_value(Property::AlignContent, bad).is_err(), "{bad} parsed");
		}
	}

	#[test]
	fn overscroll_behavior_family() {
		let kw = Value::Keyword;
		let (auto, contain, none) = (Keyword::Auto, Keyword::Contain, Keyword::None);
		for p in [Property::OverscrollBehaviorX, Property::OverscrollBehaviorY] {
			all(p, &["auto", "contain", "none"]);
			for bad in ["contain none", "hidden", "1px", ""] {
				assert!(parse_value(p, bad).is_err(), "{}: {bad}", p.name());
			}
		}
		let expanded = |p: Property, text: &str| crate::parse_expanded(p, text).ok();
		let (x, y) = (Property::OverscrollBehaviorX, Property::OverscrollBehaviorY);
		// One keyword sets both axes; two set x then y.
		assert_eq!(
			expanded(Property::OverscrollBehavior, "contain"),
			Some(vec![(x, kw(contain)), (y, kw(contain))])
		);
		assert_eq!(
			expanded(Property::OverscrollBehavior, "auto none"),
			Some(vec![(x, kw(auto)), (y, kw(none))])
		);
		// Chrome rejects three keywords and any other word (cssom.html).
		for bad in ["contain none auto", "hidden", "contain, none"] {
			assert_eq!(expanded(Property::OverscrollBehavior, bad), None, "{bad}");
		}
		// Logical declarations keep their own IDs until cascade knows the axes.
		let oi = Property::OverscrollBehaviorInline;
		let ob = Property::OverscrollBehaviorBlock;
		assert_eq!(expanded(oi, "none"), Some(vec![(oi, kw(none))]));
		assert_eq!(expanded(ob, "contain"), Some(vec![(ob, kw(contain))]));
		assert_eq!(expanded(ob, "contain none"), None);
		let px = |v| Value::Length(Length::Px(v));
		assert_eq!(
			expanded(Property::PaddingInline, "18px"),
			Some(vec![
				(Property::PaddingInlineStart, px(18.0)),
				(Property::PaddingInlineEnd, px(18.0))
			])
		);
		assert_eq!(
			expanded(Property::InsetBlock, "1px 2px"),
			Some(vec![(Property::InsetBlockStart, px(1.0)), (Property::InsetBlockEnd, px(2.0))])
		);
		assert_eq!(expanded(Property::PaddingInline, "1px 2px 3px"), None);
		assert_eq!(expanded(Property::PaddingInline, "-1px"), None);
		assert!(parse_value(Property::PaddingLeft, "-1px").is_err());
		assert!(parse_value(Property::OutlineOffset, "-1px").is_ok());
		all(Property::WordSpacing, &["normal", "2px", "-0.5em"]);
		assert!(parse_value(Property::WordSpacing, "auto").is_err());
		for (p, text) in [
			(Property::PaddingInline, "18px"),
			(Property::MarginBlock, "1px auto"),
			(Property::InsetInline, "auto 0px"),
		] {
			let values: Vec<Value> = expanded(p, text)
				.unwrap()
				.into_iter()
				.map(|(_, v)| v)
				.collect();
			let refs: Vec<&Value> = values.iter().collect();
			assert_eq!(p.shorthand_css(&refs).to_string(), text);
		}
		// Serialized as Chrome serializes it: one keyword when both axes agree.
		let text = |a, b| {
			Property::OverscrollBehavior
				.shorthand_css(&[&kw(a), &kw(b)])
				.to_string()
		};
		assert_eq!(text(none, none), "none");
		assert_eq!(text(contain, auto), "contain auto");
		assert_eq!(text(auto, contain), "auto contain");
	}

	#[test]
	fn shadows() {
		all(Property::BoxShadow, &[
			"none",
			"0 1px 2px red",
			"inset 0 0 0 1px rgb(0 0 0 / 0.1), 0 10px 20px -5px #0008",
			"1px 2px",
			"2px 3px 4px currentcolor",
			"1em 2px 0 3px blue",
			"red 1px 1px inset",
		]);
	}

	#[test]
	fn transforms() {
		all(Property::Transform, &[
			"none",
			"translateX(10px) translateY(20%) translateZ(5px) translate(1px, 2px) translate3d(1px, \
			 2px, 3px) translate(10px) translate(0, 0) translate3d(0, 0, 0em)",
			"scale(2) scale(1, 2) scaleX(3) scaleY(0.5) scaleZ(2) scale3d(1, 2, 3) scale(50%) \
			 scale(2, 3)",
			"rotate(45deg) rotateX(1rad) rotateY(10grad) rotateZ(0.25turn) rotate3d(1, 1, 0, 30deg) \
			 rotate(0)",
			"skew(10deg) skew(10deg, 20deg) skewX(5deg) skewY(6deg) skew(0)",
			"perspective(100px) perspective(none)",
			"matrix(1, 2, 3, 4, 5, 6) matrix3d(1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 10, 20, 30, 1)",
			"matrix3d(1, 0, 0, 0.001, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1)",
			"translate(calc(100% - 10px), 0)",
		]);
		all(Property::Translate, &["none", "10px", "10px 20%", "10px 20px 30px", "0 0 1em"]);
		all(Property::Rotate, &["none", "45deg", "x 30deg", "y 10deg", "1 2 3 10deg", "z 1turn"]);
		all(Property::Scale, &["none", "2", "1 2", "1 2 3", "50%", "2 2 1"]);
		let from =
			Transform::from([Transform::rotate(0.0), Transform::translate_x(Length::Percent(50.0))]);
		let to = Transform::from([Transform::rotate(90.0), Transform::scale(2.0)]);
		let interpolated = Value::from(crate::lerp_transforms(&from, &to, 0.5));
		assert_eq!(
			interpolated.to_string(),
			"rotate(45deg) -stencil-interpolate(translateX(50%), scale(2), 0.5)"
		);
	}

	#[test]
	fn filters() {
		all(Property::Filter, &[
			"none",
			"blur(4px) brightness(1.2) contrast(50%) grayscale(1) hue-rotate(90deg) invert(0.5) \
			 opacity(0.3) saturate(2) sepia(1)",
			"drop-shadow(1px 2px 3px red) drop-shadow(0 0 blue) drop-shadow(1px 1px)",
			"url(#f) blur()",
			"brightness() hue-rotate()",
		]);
	}

	#[test]
	fn timing_and_animation_lists() {
		all(Property::TransitionTimingFunction, &[
			"linear, ease, ease-in, ease-out, ease-in-out, step-start, step-end",
			"cubic-bezier(0.1, -0.5, 0.9, 1.5), cubic-bezier(0.25, 0.1, 0.25, 1)",
			"steps(4), steps(3, jump-none), steps(2, start), steps(5, jump-both), steps(2, end)",
			"spring(0.5s, 0.2), spring(300ms, -0.3)",
		]);
		all(Property::AnimationTimingFunction, &["ease"]);
		all(Property::TransitionDuration, &["0.3s, 150ms, 0s, calc(2 * 30ms)"]);
		all(Property::AnimationDelay, &["-1s", "2.5s"]);
		all(Property::TransitionProperty, &[
			"all",
			"none",
			"opacity, transform, -webkit-mask-image, foo-bar",
			"background-color",
		]);
		all(Property::AnimationName, &[
			"none",
			"fade, slide-in",
			"\"none\"",
			"'my anim'",
			"\"\"",
			"Fade2",
		]);
		all(Property::AnimationIterationCount, &["infinite, 2, 0.5", "1"]);
	}

	#[test]
	fn grid() {
		all(Property::GridTemplateColumns, &[
			"none",
			"1fr 2fr auto",
			"repeat(3, 1fr)",
			"minmax(100px, 1fr) 20% min-content max-content",
			"minmax(auto, max-content) 0.5fr",
		]);
		all(Property::GridColumn, &["1 / 3", "span 2", "auto", "-1", "2 / span 3", "auto / -1"]);
		all(Property::GridRow, &["span 1 / auto"]);
	}

	/// The grid auto family and the `grid` shorthand, as Chrome parses and
	/// serializes them (fixtures `cssom.html`, `track-grammar.html`,
	/// `grid-shorthand.html`).
	#[test]
	fn grid_auto_family_and_grid_shorthand() {
		for p in [Property::GridAutoRows, Property::GridAutoColumns] {
			all(p, &[
				"auto",
				"10px 20px 30px",
				"minmax(10px, 1fr) fit-content(20%) 2fr",
				"min-content max-content",
				"25%",
				"0fr",
				"minmax(auto, auto)",
			]);
			for bad in [
				"none",
				"repeat(2, 10px)",
				"10px / 20px",
				"-10px",
				"-1fr",
				"minmax(1fr, 10px)",
				"minmax(10px, minmax(1px, 2px))",
				"minmax(10px, fit-content(10px))",
				"fit-content(1fr)",
				"fit-content(auto)",
				"fit-content(-5px)",
			] {
				assert!(parse_value(p, bad).is_err(), "{}: {bad}", p.name());
			}
		}
		// The template lists share the stricter `<track-size>`.
		all(Property::GridTemplateRows, &["fit-content(20px) 10px", "repeat(2, fit-content(5%))"]);
		for bad in ["minmax(1fr, 10px)", "-10px", "minmax(10px, minmax(1px, 2px))"] {
			assert!(parse_value(Property::GridTemplateRows, bad).is_err(), "{bad}");
		}
		// One `repeat(auto-fill | auto-fit, …)` among `<fixed-size>`s, the
		// template lists' alone.
		for (text, serialized) in [
			("repeat(auto-fill, minmax(210px, 1fr))", "repeat(auto-fill, minmax(210px, 1fr))"),
			(
				"10px repeat(auto-fit, 20% minmax(min-content, 5px)) 30px",
				"10px repeat(auto-fit, 20% minmax(min-content, 5px)) 30px",
			),
			("repeat(auto-fill, minmax(auto, 10px))", "repeat(auto-fill, minmax(auto, 10px))"),
			("repeat(2, 5px) repeat(auto-fit, 10px)", "5px 5px repeat(auto-fit, 10px)"),
		] {
			assert_eq!(round_trip(Property::GridTemplateRows, text), serialized);
			assert!(parse_value(Property::GridAutoRows, text).is_err(), "{text}");
		}
		// An integer `repeat()` stops at the tracks layout can use, and what
		// follows it stays.
		for (text, len) in [
			("repeat(9999, 1px)", 9_999),
			("repeat(10001, 1px)", 10_000),
			("repeat(2147483647, 1px)", 10_000),
			("5px repeat(2147483647, 1px 2px)", 10_000),
			("repeat(2147483647, 1px) repeat(2147483647, 2px)", 10_000),
			("repeat(2147483647, 1px) 2px", 10_001),
			("repeat(2147483647, 1px) repeat(auto-fill, 2px)", 10_001),
		] {
			let Ok(Value::GridTracks(list)) = parse_value(Property::GridTemplateRows, text) else {
				panic!("{text}");
			};
			assert_eq!(list.tracks.len(), len, "{text}");
		}
		for bad in [
			"repeat(auto-fill, 1fr)",
			"auto repeat(auto-fill, 10px)",
			"repeat(auto-fill, 10px) repeat(auto-fit, 10px)",
			"repeat(auto-fill, fit-content(10px))",
			"repeat(2, auto) repeat(auto-fill, 10px)",
			"repeat(10000, 1px) repeat(1, auto) repeat(auto-fill, 1px)",
			"repeat(auto-fill)",
			"repeat(auto, 10px)",
		] {
			assert!(parse_value(Property::GridTemplateRows, bad).is_err(), "{bad}");
		}

		let flow = |text: &str| {
			parse_value(Property::GridAutoFlow, text)
				.ok()
				.map(|v| v.css(Property::GridAutoFlow).to_string())
		};
		for (text, canonical) in [
			("row", "row"),
			("column", "column"),
			("dense", "dense"),
			("row dense", "dense"),
			("dense row", "dense"),
			("column dense", "column dense"),
			("dense column", "column dense"),
		] {
			assert_eq!(flow(text).as_deref(), Some(canonical), "{text}");
		}
		for bad in ["row column", "dense dense", "auto", ""] {
			assert_eq!(flow(bad), None, "{bad}");
		}

		// Each form, what it sets (every other longhand reset; the gaps are not
		// the shorthand's), and how the longhands serialize back.
		let grid = |text: &str| {
			crate::parse_expanded(Property::Grid, text)
				.ok()
				.map(|longhands| {
					let values: Vec<String> = longhands
						.iter()
						.map(|(p, v)| v.css(*p).to_string())
						.collect();
					let refs: Vec<&Value> = longhands.iter().map(|(_, v)| v).collect();
					(values.join(" | "), Property::Grid.shorthand_css(&refs).to_string())
				})
		};
		for (text, set, serialized) in [
			("none", "none | none | row | auto | auto", "none"),
			("10px 20px / 30px", "10px 20px | 30px | row | auto | auto", "10px 20px / 30px"),
			("auto-flow / 10px 20px", "none | 10px 20px | row | auto | auto", "none / 10px 20px"),
			("dense auto-flow / 10px", "none | 10px | dense | auto | auto", "auto-flow dense / 10px"),
			(
				"auto-flow 5px 6px / 10px",
				"none | 10px | row | 5px 6px | auto",
				"auto-flow 5px 6px / 10px",
			),
			("10px / auto-flow", "10px | none | column | auto | auto", "10px / auto-flow"),
			(
				"10px / dense auto-flow 7px",
				"10px | none | column dense | auto | 7px",
				"10px / auto-flow dense 7px",
			),
			("auto-flow / none", "none | none | row | auto | auto", "none"),
			("none / auto-flow", "none | none | column | auto | auto", "none / auto-flow"),
		] {
			assert_eq!(grid(text), Some((set.to_owned(), serialized.to_owned())), "{text}");
		}
		for bad in [
			"auto-flow / auto-flow",
			"auto-flow",
			"10px / 20px / 30px",
			"dense / 10px",
			"auto-flow none / 10px",
		] {
			assert_eq!(grid(bad), None, "{bad}");
		}
		// Longhands no form expresses serialize as nothing.
		let tracks = |text| parse_value(Property::GridTemplateRows, text).expect("tracks");
		let column = Value::Keyword(Keyword::Column);
		let auto = parse_value(Property::GridAutoRows, "auto").expect("auto");
		let (rows, columns) = (tracks("10px"), tracks("20px"));
		let parts = [&rows, &columns, &column, &auto, &auto];
		assert_eq!(Property::Grid.shorthand_css(&parts).to_string(), "");

		// Chrome flips the auto lists at 50% where it blends the template's
		// (`animation.html`).
		let (a, b) = (tracks("10px 20px"), tracks("30px 40px"));
		for p in [Property::GridAutoRows, Property::GridAutoColumns] {
			assert_eq!(crate::interpolate_property(p, &a, &b, 0.25), None, "{}", p.name());
		}
		let blended = crate::interpolate_property(Property::GridTemplateRows, &a, &b, 0.25);
		assert_eq!(blended, Some(tracks("15px 25px")));
		// Auto repetitions blend only with the same kind in the same place.
		let (a, b) = (tracks("5px repeat(auto-fill, 10px)"), tracks("15px repeat(auto-fill, 30px)"));
		let blended = crate::interpolate_property(Property::GridTemplateRows, &a, &b, 0.25);
		assert_eq!(blended, Some(tracks("7.5px repeat(auto-fill, 15px)")));
		for other in ["repeat(auto-fit, 10px) 5px", "5px repeat(auto-fit, 10px)", "5px 10px"] {
			let b = tracks(other);
			let blended = crate::interpolate_property(Property::GridTemplateRows, &a, &b, 0.25);
			assert_eq!(blended, None, "{other}");
		}
	}

	#[test]
	fn text_values() {
		all(Property::FontFamily, &[
			"\"Geist\", -apple-system, BlinkMacSystemFont, Segoe UI, sans-serif, ui-monospace, \
			 \"serif\"",
			"Menlo",
			"'It\\'s'",
			"serif, cursive, fantasy, monospace, ui-sans-serif, ui-serif, ui-rounded, system-ui",
		]);
		all(Property::Content, &[
			"\"a\" attr(data-x) \"b \\\"q\\\" \\\\\"",
			"none",
			"normal",
			"\"\"",
			"\"\\2014 \"",
		]);
		all(Property::ListStyleType, &["\"-\"", "disc", "\"\\\"\"", "none"]);
		all(Property::WillChange, &["transform, opacity", "auto"]);
		all(Property::ScrollbarColor, &["red blue", "#0008 rgb(1 2 3 / 0.5)", "auto"]);
	}

	#[test]
	fn svg_paint_servers() {
		all(Property::Fill, &[
			"url(#grad)",
			"none",
			"red",
			"currentcolor",
			"context-fill",
			"context-stroke",
			"url(#g) none",
			"url(#g) currentColor",
			"url(#g) red",
		]);
		all(Property::Stroke, &["url(\"a b.svg#x\")", "url(\"a b.svg#x\") #1234"]);
		assert_eq!(parse_value(Property::Fill, "url(#g)").ok(), Some(Value::Url("#g".into())));
		assert!(matches!(
			parse_value(Property::Fill, "url(#g) red"),
			Ok(Value::PaintUrl(paint)) if matches!(paint.as_ref(), (url, PaintFallback::Color(_)) if url == "#g")
		));
		assert!(parse_value(Property::Fill, "url(#g) context-stroke").is_err());
		assert!(parse_value(Property::Fill, "url(#g) red blue").is_err());
	}

	#[test]
	fn svg_paint_order_and_markers() {
		all(Property::PaintOrder, &["normal", "stroke", "markers fill", "stroke markers fill"]);
		assert!(parse_value(Property::PaintOrder, "stroke fill stroke").is_err());
		assert!(parse_value(Property::PaintOrder, "normal markers").is_err());

		let marker = crate::parse_expanded(Property::Marker, "url(#tip)").expect("marker");
		let url = Value::Url("#tip".into());
		assert_eq!(marker, [
			(Property::MarkerStart, url.clone()),
			(Property::MarkerMid, url.clone()),
			(Property::MarkerEnd, url.clone()),
		]);
		let css = Property::Marker
			.shorthand_css(&[&url, &url, &url])
			.to_string();
		assert_eq!(crate::parse_expanded(Property::Marker, &css).ok(), Some(marker));
		let none = Value::Keyword(Keyword::None);
		assert_eq!(
			Property::Marker
				.shorthand_css(&[&url, &none, &url])
				.to_string(),
			""
		);
		assert!(crate::parse_expanded(Property::Marker, "url(#tip) none").is_err());
	}

	#[test]
	fn dashes_and_clip() {
		all(Property::StrokeDasharray, &["4 2", "4px, 2px, 1em", "none", "50%"]);
		all(Property::StrokeLinejoin, &["miter-clip"]);
		assert_eq!(parse_value(Property::ClipPath, "url(#c)").ok(), Some(Value::Url("#c".into())));
		all(Property::ClipPath, &[
			"none",
			"url(#c)",
			"inset(10px)",
			"inset(1px 2px)",
			"inset(1px 2px 3px)",
			"inset(1px 2px 3px 4px round 5px)",
			"inset(0 round 1px 2px 3px 4px / 5px 6px)",
			"inset(5% round 50%)",
		]);
	}

	#[test]
	fn native_values() {
		all(Property::StencilCaretAnimation, &[
			"auto",
			"blink",
			"breathe",
			"steady",
			"caret(0.4s, 0.2s, 0.1s)",
			"caret(400ms, 0s, 0s)",
		]);
		all(Property::StencilTextSnap, &["pixel"]);
		all(Property::StencilEllipsisAt, &["end", "middle", "path"]);
		all(Property::StencilHiddenText, &["normal", "mark", "mark-all"]);
		all(Property::StencilFontThicken, &["none", "0", "120", "255"]);
		all(Property::StencilVibrancy, &["none", "primary", "secondary", "tertiary"]);
	}

	#[test]
	fn text_and_field_values() {
		all(Property::TextDecorationSkipInk, &["auto", "none"]);
		all(Property::FieldSizing, &["fixed", "content"]);
		all(Property::FontVariantEmoji, &["normal", "text", "emoji", "unicode"]);
		all(Property::TextWrap, &["balance"]);
		all(Property::OverflowWrap, &["anywhere"]);
		for (property, bad) in [
			(Property::StencilEllipsisAt, "start"),
			(Property::StencilEllipsisAt, "middle path"),
			(Property::TextDecorationSkipInk, "all"),
			(Property::FieldSizing, "auto"),
			(Property::FontVariantEmoji, "color"),
			(Property::FontVariantEmoji, "text emoji"),
		] {
			assert!(parse_value(property, bad).is_err(), "{bad} parsed");
		}
	}

	#[test]
	fn selectors() {
		for text in [
			"a",
			"*",
			"div.a.b#x",
			"a > b",
			"a + b",
			"a b",
			"a  >  b+c   d",
			"[data-x]",
			"[data-x=\"y\"]",
			"[a~=b]",
			"[a|=en i]",
			"[a^='x y']",
			"[a$=z s]",
			"[a*=\"q\\\"\"]",
			":hover",
			"a:focus-visible:active:focus:focus-within",
			":first-child:last-child:only-child",
			":nth-child(2n+1)",
			":nth-child(odd)",
			":nth-child(even of .a, .b)",
			":nth-last-child(-n+3)",
			":nth-child(n)",
			":nth-child(-2n-1)",
			":nth-child(n-2)",
			":nth-child(-3)",
			":nth-of-type(3)",
			":first-of-type",
			":last-of-type",
			":nth-last-of-type(2n-1)",
			":root",
			":empty",
			":checked",
			":disabled",
			":not(.a, #b)",
			":is(a, .b:hover)",
			":where(*, [x])",
			":has(img)",
			"li:has(> a.x:hover, + li .y)",
			":not(:has(:is(.a .b)))",
			".a::before",
			"::after",
			"a:after",
			"input::placeholder",
			"::selection",
			"li::marker",
			"div::-webkit-scrollbar",
			".\\31 23",
			"#\\33 x",
			".a\\.b",
			"ul > li:not(:last-child) + li.x[y]",
		] {
			let s1 = parse_selectors(text).unwrap_or_else(|e| panic!("{text}: {e}"));
			let out = Sep(&s1, ", ").to_string();
			let s2 = parse_selectors(&out).unwrap_or_else(|e| panic!("{text} -> {out}: {e}"));
			assert_eq!(s1, s2, "{text} -> {out}");
		}
		let list = parse_selectors("a>b , c+d").map(|s| Sep(&s, ", ").to_string());
		assert_eq!(list.as_deref(), Ok("a > b, c + d"));
	}

	#[test]
	fn declarations() {
		let text = "color: red; margin: 1px 2px !important; --x: 1px  2px; --Empty-ish: {a}; \
		            padding: var(--p) 2px; background: var(--bg) !important; width: 10px; \
		            transition: opacity 0.2s ease-out 1s; translate: 1px 2px; text-decoration: \
		            underline overline wavy red; --y: x !important; border-radius: 1px 2px / 3px";
		let mut errors = Vec::new();
		let d1 = parse_inline(text, Some(&mut errors));
		assert!(errors.is_empty(), "{errors:?}");
		let out = Sep(&d1, "; ").to_string();
		let d2 = parse_inline(&out, Some(&mut errors));
		assert!(errors.is_empty(), "{out}: {errors:?}");
		assert_eq!(d1, d2, "{out}");
		assert!(out.contains("margin-top: 1px !important"), "{out}");
		assert!(out.contains("--x: 1px  2px;"), "{out}");
		assert!(out.contains("padding: var(--p) 2px;"), "{out}");
		assert!(out.contains("translate: 1px 2px;"), "{out}");
	}

	/// The first rule's media query in `sheet`.
	fn media_of(sheet: &str) -> MediaQuery {
		let (parsed, errors) = parse_stylesheet(sheet, "test.css");
		assert!(errors.is_empty(), "{sheet}: {errors:?}");
		parsed.rules[0]
			.media
			.unwrap_or_else(|| panic!("{sheet}: no media"))
	}

	#[test]
	fn media_queries() {
		for prelude in [
			"(max-width: 600px) and (prefers-reduced-motion: reduce)",
			"screen and (max-height: 400.5px)",
			"all",
			"(prefers-reduced-transparency: reduce)",
			"(prefers-reduced-transparency: no-preference)",
			"(prefers-contrast: more)",
			"(prefers-contrast: no-preference) and (max-width: 10px)",
			"(prefers-color-scheme: dark)",
			"(max-width: 600px) and (prefers-color-scheme: light)",
			"(prefers-contrast: more) and (prefers-contrast: no-preference)",
			"(prefers-reduced-transparency: no-preference) and (prefers-reduced-transparency: reduce)",
		] {
			let q1 = media_of(&format!("@media {prelude} {{ a {{ color: red }} }}"));
			let out = q1.to_string();
			let q2 = media_of(&format!("@media {out} {{ a {{ color: red }} }}"));
			assert_eq!(q1, q2, "{prelude} -> {out}");
		}
		let nested = media_of(
			"a { @media (prefers-contrast: more) { @media (prefers-contrast: no-preference) { color: \
			 red } } }",
		);
		assert!(nested.never_matches);
		let schemes = media_of(
			"a { @media (prefers-color-scheme: dark) { @media (prefers-color-scheme: light) { color: \
			 red } } }",
		);
		assert!(schemes.never_matches);
		let out = nested.to_string();
		assert_eq!(media_of(&format!("@media {out} {{ a {{ color: red }} }}")), nested, "{out}");
		// No contrast or transparency feature to contradict: still never matches.
		let bare = MediaQuery { never_matches: true, ..MediaQuery::default() };
		let reparsed = media_of(&format!("@media {bare} {{ a {{ color: red }} }}"));
		assert!(reparsed.never_matches);
		assert_eq!(MediaQuery::default().to_string(), "all");
	}
}
