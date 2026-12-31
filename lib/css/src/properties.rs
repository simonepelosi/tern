//! The property table (names, initial values, inheritance, animatability,
//! invalidation), longhand grammars and shorthand expansion.

use std::{
	fmt,
	hash::{Hash, Hasher},
	sync::Arc,
};

use smallvec::SmallVec;
use stencil_color::Rgba;

use crate::{
	CssBox, CssList, CssShared, CssText,
	diagnostic::{Cause, ResultAt, Text, reject, unexpected},
	keywords::Keyword as K,
	parse::parse_comma_small,
	parser::{Delimiter, ParseError as CssError, Parser, Token},
	registry::Syntax,
	timing::TimingFunction,
	values::{
		self, BgRepeat, BgSize, ContentItem, CssWide, GridLine, Image, InsetRect, Length, Ligatures,
		PaintFallback, Position, RepeatStyle, ScrollAxis, Scroller, Timeline, TrackList, TrackSize,
		TransitionTarget, Value,
	},
};

/// What a property change invalidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Invalidation {
	/// Nothing visual (cursor, pointer-events, transition settings).
	None,
	/// Compositing only (transform, opacity, filters on a layer).
	Composite,
	/// Repaint without relayout.
	Paint,
	/// Relayout.
	Layout,
}

/// A CSS property: a built-in longhand, a longhand registered at run time
/// ([`crate::register_property`]), a built-in shorthand (only stored
/// unexpanded while it contains `var()`), or `Custom` for `--*`.
///
/// The id indexes the metadata tables: built-in longhands take
/// `0..BUILTIN_LONGHANDS.len()`, registered longhands follow them below
/// [`Self::LONGHAND_CAPACITY`], shorthands and `Custom` sit above it. The
/// built-ins are associated constants, usable as `match` patterns.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Property(u16);

/// Hashes built-ins as the property enum hashed its `isize` discriminant
/// (longhands, then shorthands, then `Custom`), so hash-ordered maps keyed by
/// properties keep their order; registered longhands hash past them.
impl Hash for Property {
	fn hash<H: Hasher>(&self, state: &mut H) {
		let id = self.0 as isize;
		let discriminant = if self.0 >= SHORTHAND_BASE {
			id - SHORTHAND_BASE as isize + BUILTIN_LONGHAND_COUNT as isize
		} else if self.is_registered() {
			id + u16::MAX as isize
		} else {
			id
		};
		discriminant.hash(state);
	}
}

/// A property's metadata: one row of the tables [`Property`] indexes.
pub struct Meta {
	/// The CSS name.
	pub name:         &'static str,
	/// The Rust name of a built-in (`Debug`).
	pub ident:        &'static str,
	/// CSS text of the initial value (`None` for shorthands and `Custom`).
	pub initial:      Option<&'static str>,
	/// Whether the property inherits by default.
	pub inherited:    bool,
	/// Whether transitions and animations interpolate it.
	pub animatable:   bool,
	/// What a change to it invalidates.
	pub invalidation: Invalidation,
	/// The longhands a shorthand sets (empty for longhands).
	pub longhands:    &'static [Property],
}

/// Declares the built-in [`Property`] constants and their metadata tables.
macro_rules! properties {
	(
		longhands { $($lv:ident => $lname:literal, $initial:literal, $inherited:literal, $animatable:literal, $inv:ident;)* }
		shorthands { $($sv:ident => $sname:literal, [$($long:ident),* $(,)?];)* }
	) => {
		/// Built-in longhand ids, in table order.
		#[repr(u16)]
		enum LonghandId {
			$($lv,)*
		}

		/// Built-in shorthand ids (above [`SHORTHAND_BASE`]), then `Custom`'s.
		#[repr(u16)]
		enum ShorthandId {
			$($sv,)*
			Custom,
		}

		/// Number of built-in longhands.
		pub const BUILTIN_LONGHAND_COUNT: usize = [$($lname),*].len();

		/// Built-in longhands' metadata, by id.
		static LONGHAND_META: [Meta; BUILTIN_LONGHAND_COUNT] = [$(
			Meta {
				name:         $lname,
				ident:        stringify!($lv),
				initial:      Some($initial),
				inherited:    $inherited,
				animatable:   $animatable,
				invalidation: Invalidation::$inv,
				longhands:    &[],
			},
		)*];

		/// Shorthands' metadata, by id above [`SHORTHAND_BASE`], then `Custom`'s.
		static SHORTHAND_META: [Meta; ShorthandId::Custom as usize + 1] = [
			$(
				Meta {
					name:         $sname,
					ident:        stringify!($sv),
					initial:      None,
					inherited:    false,
					animatable:   false,
					invalidation: Invalidation::Layout,
					longhands:    &[$(Property::$long),*],
				},
			)*
			Meta {
				name:         "--*",
				ident:        "Custom",
				initial:      None,
				inherited:    false,
				animatable:   false,
				invalidation: Invalidation::Layout,
				longhands:    &[],
			},
		];

		#[allow(
			non_upper_case_globals,
			reason = "built-ins keep their variant-style names as match patterns"
		)]
		impl Property {
			$(
				#[doc = concat!("`", $lname, "`")]
				pub const $lv: Self = Self(LonghandId::$lv as u16);
			)*
			$(
				#[doc = concat!("`", $sname, "` (shorthand)")]
				pub const $sv: Self = Self(SHORTHAND_BASE + ShorthandId::$sv as u16);
			)*
			/// A custom property (`--name`); the name lives in [`crate::DeclValue::Custom`].
			pub const Custom: Self = Self(SHORTHAND_BASE + ShorthandId::Custom as u16);

			/// Every built-in longhand, in id order.
			pub const BUILTIN_LONGHANDS: &'static [Self] = &[$(Self::$lv,)*];
			/// Every shorthand.
			pub const SHORTHANDS: &'static [Self] = &[$(Self::$sv,)*];

			/// Every built-in property name (longhands, then shorthands) for the
			/// compile-time lookup table.
			const BUILTIN_NAMES: &'static [(&'static str, Self)] = &[
				$(($lname, Self::$lv),)*
				$(($sname, Self::$sv),)*
			];
		}
	};
}

/// The first shorthand id: longhand ids, built-in and registered, stay below.
const SHORTHAND_BASE: u16 = Property::LONGHAND_CAPACITY as u16;

impl Property {
	/// Size of the longhand id space: the built-in longhands plus room for at
	/// least 64 registered ones, a whole number of 64-bit words so
	/// per-longhand bitsets (`stencil_ui` style) are
	/// `[u64; LONGHAND_CAPACITY / 64]`. Each further word costs 8 bytes per
	/// element (its animation-overlay set) and per cascade.
	pub const LONGHAND_CAPACITY: usize = (BUILTIN_LONGHAND_COUNT + 64).div_ceil(64) * 64;

	/// The id: an index into per-longhand tables for longhands (below
	/// [`Self::LONGHAND_CAPACITY`]).
	#[must_use]
	#[inline]
	pub const fn index(self) -> usize {
		self.0 as usize
	}

	/// The property with id `index`, which must come from [`Self::index`] of
	/// a longhand (per-longhand bitsets map bits back with it).
	#[must_use]
	#[inline]
	pub const fn from_index(index: usize) -> Self {
		debug_assert!(index < Self::LONGHAND_CAPACITY, "not a longhand id");
		Self(index as u16)
	}

	/// Whether this is a longhand registered with [`crate::register_property`].
	#[must_use]
	#[inline]
	pub const fn is_registered(self) -> bool {
		self.0 as usize >= BUILTIN_LONGHAND_COUNT && self.0 < SHORTHAND_BASE
	}

	/// Rust constant used by the stylesheet compiler for built-in
	/// properties.
	#[doc(hidden)]
	pub fn rust_name(self) -> &'static str {
		self.meta().ident
	}

	/// This property's metadata row.
	#[inline]
	fn meta(self) -> &'static Meta {
		let i = self.0 as usize;
		if i < BUILTIN_LONGHAND_COUNT {
			&LONGHAND_META[i]
		} else if self.0 >= SHORTHAND_BASE {
			&SHORTHAND_META[(self.0 - SHORTHAND_BASE) as usize]
		} else {
			&crate::registry::entry(self).meta
		}
	}

	/// The standard property name (unprefixed unless, like
	/// `-webkit-font-smoothing`, only a prefixed form exists), or the
	/// registered name.
	#[must_use]
	pub fn name(self) -> &'static str {
		self.meta().name
	}

	/// Whether this is a shorthand.
	#[must_use]
	#[inline]
	pub const fn is_shorthand(self) -> bool {
		self.0 >= SHORTHAND_BASE && self.0 != Self::Custom.0
	}

	/// The longhands a shorthand sets (empty for longhands).
	#[must_use]
	pub const fn longhands(self) -> &'static [Self] {
		if self.0 >= SHORTHAND_BASE {
			SHORTHAND_META[(self.0 - SHORTHAND_BASE) as usize].longhands
		} else {
			&[]
		}
	}

	/// Whether this longhand participates in flow-relative property mapping.
	#[must_use]
	#[inline]
	pub const fn is_logical(self) -> bool {
		self.0 >= Self::InlineSize.0 && self.0 <= Self::ContainIntrinsicBlockSize.0
	}

	/// The physical longhand governing this property for the supplied axes.
	/// Use the computed writing mode and direction of the element.
	#[must_use]
	pub fn physical(self, writing_mode: K, direction: K) -> Self {
		if !self.is_logical() {
			return self;
		}
		// Physical indices are top, right, bottom, left. Logical order
		// within each side family is inline start/end, block start/end.
		let (vertical, mut sides) = match writing_mode {
			K::VerticalRl | K::Tb | K::TbRl => (true, [0, 2, 1, 3]),
			K::VerticalLr => (true, [0, 2, 3, 1]),
			_ => (false, [3, 1, 0, 2]),
		};
		if direction == K::Rtl {
			sides.swap(0, 1);
		}
		let axis = |inline| usize::from(vertical == inline);
		let side = |first: Self, physical: [Self; 4]| physical[sides[self.index() - first.index()]];
		match self {
			Self::InlineSize | Self::BlockSize => {
				[Self::Width, Self::Height][axis(self == Self::InlineSize)]
			},
			Self::MinInlineSize | Self::MinBlockSize => {
				[Self::MinWidth, Self::MinHeight][axis(self == Self::MinInlineSize)]
			},
			Self::MaxInlineSize | Self::MaxBlockSize => {
				[Self::MaxWidth, Self::MaxHeight][axis(self == Self::MaxInlineSize)]
			},
			Self::OverflowInline | Self::OverflowBlock => {
				[Self::OverflowX, Self::OverflowY][axis(self == Self::OverflowInline)]
			},
			Self::OverscrollBehaviorInline | Self::OverscrollBehaviorBlock => {
				[Self::OverscrollBehaviorX, Self::OverscrollBehaviorY]
					[axis(self == Self::OverscrollBehaviorInline)]
			},
			Self::ContainIntrinsicInlineSize | Self::ContainIntrinsicBlockSize => {
				[Self::ContainIntrinsicWidth, Self::ContainIntrinsicHeight]
					[axis(self == Self::ContainIntrinsicInlineSize)]
			},
			Self::MarginInlineStart
			| Self::MarginInlineEnd
			| Self::MarginBlockStart
			| Self::MarginBlockEnd => side(Self::MarginInlineStart, [
				Self::MarginTop,
				Self::MarginRight,
				Self::MarginBottom,
				Self::MarginLeft,
			]),
			Self::PaddingInlineStart
			| Self::PaddingInlineEnd
			| Self::PaddingBlockStart
			| Self::PaddingBlockEnd => side(Self::PaddingInlineStart, [
				Self::PaddingTop,
				Self::PaddingRight,
				Self::PaddingBottom,
				Self::PaddingLeft,
			]),
			Self::InsetInlineStart
			| Self::InsetInlineEnd
			| Self::InsetBlockStart
			| Self::InsetBlockEnd => {
				side(Self::InsetInlineStart, [Self::Top, Self::Right, Self::Bottom, Self::Left])
			},
			Self::BorderInlineStartWidth
			| Self::BorderInlineEndWidth
			| Self::BorderBlockStartWidth
			| Self::BorderBlockEndWidth => side(Self::BorderInlineStartWidth, [
				Self::BorderTopWidth,
				Self::BorderRightWidth,
				Self::BorderBottomWidth,
				Self::BorderLeftWidth,
			]),
			Self::BorderInlineStartStyle
			| Self::BorderInlineEndStyle
			| Self::BorderBlockStartStyle
			| Self::BorderBlockEndStyle => side(Self::BorderInlineStartStyle, [
				Self::BorderTopStyle,
				Self::BorderRightStyle,
				Self::BorderBottomStyle,
				Self::BorderLeftStyle,
			]),
			Self::BorderInlineStartColor
			| Self::BorderInlineEndColor
			| Self::BorderBlockStartColor
			| Self::BorderBlockEndColor => side(Self::BorderInlineStartColor, [
				Self::BorderTopColor,
				Self::BorderRightColor,
				Self::BorderBottomColor,
				Self::BorderLeftColor,
			]),
			Self::ScrollPaddingInlineStart
			| Self::ScrollPaddingInlineEnd
			| Self::ScrollPaddingBlockStart
			| Self::ScrollPaddingBlockEnd => side(Self::ScrollPaddingInlineStart, [
				Self::ScrollPaddingTop,
				Self::ScrollPaddingRight,
				Self::ScrollPaddingBottom,
				Self::ScrollPaddingLeft,
			]),
			Self::BorderStartStartRadius
			| Self::BorderStartEndRadius
			| Self::BorderEndStartRadius
			| Self::BorderEndEndRadius => {
				let corner = self.index() - Self::BorderStartStartRadius.index();
				let a = sides[corner % 2];
				let b = sides[2 + corner / 2];
				match a + b {
					1 => Self::BorderTopRightRadius,
					3 if a == 0 || b == 0 => Self::BorderTopLeftRadius,
					3 => Self::BorderBottomRightRadius,
					_ => Self::BorderBottomLeftRadius,
				}
			},
			_ => unreachable!("not a flow-relative longhand"),
		}
	}

	/// CSS text of the initial value (`None` for shorthands and custom
	/// properties).
	#[must_use]
	pub fn initial_css(self) -> Option<&'static str> {
		self.meta().initial
	}

	/// Whether the property inherits by default.
	#[must_use]
	#[inline]
	pub fn inherited(self) -> bool {
		self.meta().inherited
	}

	/// [`Self::inherited`] of a built-in, for const tables over the built-ins
	/// (`stencil_ui`'s style groups). Panics on registered longhands.
	#[must_use]
	pub const fn builtin_inherited(self) -> bool {
		let i = self.0 as usize;
		if i < BUILTIN_LONGHAND_COUNT {
			LONGHAND_META[i].inherited
		} else {
			assert!(self.0 >= SHORTHAND_BASE, "a registered longhand has no const metadata");
			false
		}
	}

	/// Whether transitions and animations interpolate this property
	/// (otherwise it flips discretely).
	#[must_use]
	#[inline]
	pub fn animatable(self) -> bool {
		self.meta().animatable
	}

	/// What a change to this property invalidates.
	#[must_use]
	#[inline]
	pub fn invalidation(self) -> Invalidation {
		self.meta().invalidation
	}

	/// The value grammar of a registered longhand (`None` for built-ins).
	#[must_use]
	pub fn syntax(self) -> Option<&'static Syntax> {
		self
			.is_registered()
			.then(|| &crate::registry::entry(self).syntax)
	}

	/// Every longhand, built-in then registered so far, in id order; one
	/// atomic load ([`crate::register_property`] may add more later).
	#[must_use]
	pub fn all_longhands() -> &'static [Self] {
		crate::registry::all_longhands()
	}
}

/// Built-ins print their Rust name, registered longhands their CSS name.
impl fmt::Debug for Property {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		if self.is_registered() {
			write!(f, "Registered({:?})", self.name())
		} else {
			f.write_str(self.meta().ident)
		}
	}
}

properties! {
	longhands {
		Display => "display", "inline", false, false, Layout;
		Position => "position", "static", false, false, Layout;
		Float => "float", "none", false, false, Layout;
		Clear => "clear", "none", false, false, Layout;
		Top => "top", "auto", false, true, Layout;
		Right => "right", "auto", false, true, Layout;
		Bottom => "bottom", "auto", false, true, Layout;
		Left => "left", "auto", false, true, Layout;
		Width => "width", "auto", false, true, Layout;
		Height => "height", "auto", false, true, Layout;
		MinWidth => "min-width", "auto", false, true, Layout;
		MinHeight => "min-height", "auto", false, true, Layout;
		MaxWidth => "max-width", "none", false, true, Layout;
		MaxHeight => "max-height", "none", false, true, Layout;
		MarginTop => "margin-top", "0", false, true, Layout;
		MarginRight => "margin-right", "0", false, true, Layout;
		MarginBottom => "margin-bottom", "0", false, true, Layout;
		MarginLeft => "margin-left", "0", false, true, Layout;
		PaddingTop => "padding-top", "0", false, true, Layout;
		PaddingRight => "padding-right", "0", false, true, Layout;
		PaddingBottom => "padding-bottom", "0", false, true, Layout;
		PaddingLeft => "padding-left", "0", false, true, Layout;
		BoxSizing => "box-sizing", "content-box", false, false, Layout;
		FlexDirection => "flex-direction", "row", false, false, Layout;
		FlexWrap => "flex-wrap", "nowrap", false, false, Layout;
		FlexGrow => "flex-grow", "0", false, true, Layout;
		FlexShrink => "flex-shrink", "1", false, true, Layout;
		FlexBasis => "flex-basis", "auto", false, true, Layout;
		AlignItems => "align-items", "normal", false, false, Layout;
		AlignSelf => "align-self", "auto", false, false, Layout;
		AlignContent => "align-content", "normal", false, false, Layout;
		JustifyContent => "justify-content", "normal", false, false, Layout;
		JustifyItems => "justify-items", "legacy", false, false, Layout;
		JustifySelf => "justify-self", "auto", false, false, Layout;
		RowGap => "row-gap", "normal", false, true, Layout;
		ColumnGap => "column-gap", "normal", false, true, Layout;
		GridTemplateColumns => "grid-template-columns", "none", false, true, Layout;
		GridTemplateRows => "grid-template-rows", "none", false, true, Layout;
		// Chrome animates the auto track lists discretely (unlike the
		// template's): see `interpolate::DISCRETE`.
		GridAutoColumns => "grid-auto-columns", "auto", false, false, Layout;
		GridAutoRows => "grid-auto-rows", "auto", false, false, Layout;
		GridAutoFlow => "grid-auto-flow", "row", false, false, Layout;
		GridColumn => "grid-column", "auto", false, false, Layout;
		GridRow => "grid-row", "auto", false, false, Layout;
		Order => "order", "0", false, true, Layout;
		OverflowX => "overflow-x", "visible", false, false, Layout;
		OverflowY => "overflow-y", "visible", false, false, Layout;
		ZIndex => "z-index", "auto", false, true, Paint;
		Color => "color", "black", true, true, Paint;
		ColorScheme => "color-scheme", "normal", true, false, Paint;
		BackgroundColor => "background-color", "transparent", false, true, Paint;
		BackgroundImage => "background-image", "none", false, true, Paint;
		BackgroundPosition => "background-position", "0% 0%", false, true, Paint;
		BackgroundSize => "background-size", "auto", false, true, Paint;
		BackgroundRepeat => "background-repeat", "repeat", false, false, Paint;
		BackgroundOrigin => "background-origin", "padding-box", false, false, Paint;
		BackgroundClip => "background-clip", "border-box", false, false, Paint;
		BorderTopWidth => "border-top-width", "medium", false, true, Layout;
		BorderRightWidth => "border-right-width", "medium", false, true, Layout;
		BorderBottomWidth => "border-bottom-width", "medium", false, true, Layout;
		BorderLeftWidth => "border-left-width", "medium", false, true, Layout;
		// Layout reads the widths, which the cascade zeroes for `none`/`hidden`.
		BorderTopStyle => "border-top-style", "none", false, false, Paint;
		BorderRightStyle => "border-right-style", "none", false, false, Paint;
		BorderBottomStyle => "border-bottom-style", "none", false, false, Paint;
		BorderLeftStyle => "border-left-style", "none", false, false, Paint;
		BorderTopColor => "border-top-color", "currentcolor", false, true, Paint;
		BorderRightColor => "border-right-color", "currentcolor", false, true, Paint;
		BorderBottomColor => "border-bottom-color", "currentcolor", false, true, Paint;
		BorderLeftColor => "border-left-color", "currentcolor", false, true, Paint;
		BorderTopLeftRadius => "border-top-left-radius", "0", false, true, Paint;
		BorderTopRightRadius => "border-top-right-radius", "0", false, true, Paint;
		BorderBottomRightRadius => "border-bottom-right-radius", "0", false, true, Paint;
		BorderBottomLeftRadius => "border-bottom-left-radius", "0", false, true, Paint;
		CornerShape => "corner-shape", "round", false, false, Paint;
		StencilRim => "-stencil-rim", "none", false, false, Paint;
		StencilRimWidth => "-stencil-rim-width", "hairline", false, false, Paint;
		BorderCollapse => "border-collapse", "separate", true, false, Layout;
		StencilTableShrink => "-stencil-table-shrink", "auto", false, false, Layout;
		StencilTableBreak => "-stencil-table-break", "none", false, false, Layout;
		StencilTableFloor => "-stencil-table-floor", "none", false, false, Layout;
		StencilTableMeasure => "-stencil-table-measure", "none", false, false, Layout;
		BoxShadow => "box-shadow", "none", false, true, Paint;
		Opacity => "opacity", "1", false, true, Composite;
		Transform => "transform", "none", false, true, Composite;
		TransformOrigin => "transform-origin", "50% 50%", false, true, Composite;
		TransformBox => "transform-box", "view-box", false, true, Composite;
		Translate => "translate", "none", false, true, Composite;
		Rotate => "rotate", "none", false, true, Composite;
		Scale => "scale", "none", false, true, Composite;
		Perspective => "perspective", "none", false, true, Composite;
		PerspectiveOrigin => "perspective-origin", "50% 50%", false, true, Composite;
		Filter => "filter", "none", false, true, Composite;
		BackdropFilter => "backdrop-filter", "none", false, true, Composite;
		StencilCaretAnimation => "-stencil-caret-animation", "auto", true, true, Paint;
		MaskImage => "mask-image", "none", false, false, Paint;
		MaskPosition => "mask-position", "0% 0%", false, true, Paint;
		MaskSize => "mask-size", "auto", false, true, Paint;
		MaskRepeat => "mask-repeat", "repeat", false, false, Paint;
		MaskOrigin => "mask-origin", "border-box", false, false, Paint;
		MaskClip => "mask-clip", "border-box", false, false, Paint;
		MaskComposite => "mask-composite", "add", false, false, Paint;
		MaskMode => "mask-mode", "match-source", false, false, Paint;
		MixBlendMode => "mix-blend-mode", "normal", false, false, Composite;
		Isolation => "isolation", "auto", false, false, Paint;
		Contain => "contain", "none", false, false, Layout;
		ContainerType => "container-type", "normal", false, false, Layout;
		ContainerName => "container-name", "none", false, false, Layout;
		ClipPath => "clip-path", "none", false, true, Paint;
		ObjectFit => "object-fit", "fill", false, false, Paint;
		ObjectPosition => "object-position", "50% 50%", false, true, Paint;
		ImageRendering => "image-rendering", "auto", true, false, Paint;
		// Computes to the effective zoom (the product down the tree, see
		// `stencil_ui::style`), so it inherits; never interpolated.
		Zoom => "zoom", "1", true, false, Layout;
		FontFamily => "font-family", "sans-serif", true, false, Layout;
		FontSize => "font-size", "16px", true, true, Layout;
		FontWeight => "font-weight", "normal", true, true, Layout;
		FontStyle => "font-style", "normal", true, false, Layout;
		LineHeight => "line-height", "normal", true, true, Layout;
		LetterSpacing => "letter-spacing", "normal", true, true, Layout;
		WordSpacing => "word-spacing", "normal", true, true, Layout;
		TextAlign => "text-align", "start", true, false, Layout;
		TextDecorationLine => "text-decoration-line", "none", false, false, Paint;
		TextDecorationStyle => "text-decoration-style", "solid", false, false, Paint;
		TextDecorationColor => "text-decoration-color", "currentcolor", false, true, Paint;
		TextShadow => "text-shadow", "none", true, true, Paint;
		WebkitTextStrokeWidth => "-webkit-text-stroke-width", "0", true, true, Paint;
		WebkitTextStrokeColor => "-webkit-text-stroke-color", "currentcolor", true, true, Paint;
		// `auto | none`: whether underlines break around descender ink.
		TextDecorationSkipInk => "text-decoration-skip-ink", "auto", true, false, Paint;
		TextOverflow => "text-overflow", "clip", false, false, Layout;
		// `end | middle | path`: where `text-overflow: ellipsis` cuts a line
		// (`stencil_text::EllipsisAt`).
		StencilEllipsisAt => "-stencil-ellipsis-at", "end", false, false, Layout;
		// `fixed | content`: whether a text field's natural size follows its
		// text (`stencil_ui` layout's `field_size`).
		FieldSizing => "field-sizing", "fixed", false, false, Layout;
		LineClamp => "line-clamp", "none", false, false, Layout;
		WhiteSpace => "white-space", "normal", true, false, Layout;
		WordBreak => "word-break", "normal", true, false, Layout;
		OverflowWrap => "overflow-wrap", "normal", true, false, Layout;
		TextWrap => "text-wrap", "wrap", true, false, Layout;
		TextFit => "text-fit", "none", true, false, Layout;
		// `none | trim-start | trim-end | trim-both` (css-inline-3 §6.2): trims
		// a block container's first/last line box to `text-box-edge`.
		TextBoxTrim => "text-box-trim", "none", false, false, Layout;
		// `auto | <text-edge>` (css-inline-3 §6.3): the font metrics
		// `text-box-trim` trims to.
		TextBoxEdge => "text-box-edge", "auto", true, false, Layout;
		TextTransform => "text-transform", "none", true, false, Layout;
		// `normal | mark | mark-all`: whether invisible and direction-changing
		// characters draw as markers (`stencil_text::HiddenText`).
		StencilHiddenText => "-stencil-hidden-text", "normal", true, false, Layout;
		FontVariantNumeric => "font-variant-numeric", "normal", true, false, Layout;
		// `normal | text | emoji | unicode` (css-fonts-4 §6.13): the default
		// presentation of emoji characters (`stencil_text::EmojiVariant`).
		FontVariantEmoji => "font-variant-emoji", "normal", true, false, Layout;
		WebkitFontSmoothing => "-webkit-font-smoothing", "auto", true, false, Paint;
		StencilTextSnap => "-stencil-text-snap", "none", true, false, Paint;
		StencilFontThicken => "-stencil-font-thicken", "none", true, false, Paint;
		TabSize => "tab-size", "8", true, true, Layout;
		VerticalAlign => "vertical-align", "baseline", false, true, Layout;
		ListStyleType => "list-style-type", "disc", true, false, Layout;
		ListStylePosition => "list-style-position", "outside", true, false, Layout;
		ListStyleImage => "list-style-image", "none", true, false, Layout;
		Cursor => "cursor", "auto", true, false, None;
		PointerEvents => "pointer-events", "auto", true, false, None;
		UserSelect => "user-select", "auto", false, false, None;
		Resize => "resize", "none", false, false, Paint;
		Visibility => "visibility", "visible", true, false, Paint;
		TransitionProperty => "transition-property", "all", false, false, None;
		TransitionDuration => "transition-duration", "0s", false, false, None;
		TransitionTimingFunction => "transition-timing-function", "ease", false, false, None;
		TransitionDelay => "transition-delay", "0s", false, false, None;
		AnimationName => "animation-name", "none", false, false, None;
		AnimationDuration => "animation-duration", "0s", false, false, None;
		AnimationTimingFunction => "animation-timing-function", "ease", false, false, None;
		AnimationDelay => "animation-delay", "0s", false, false, None;
		AnimationIterationCount => "animation-iteration-count", "1", false, false, None;
		AnimationDirection => "animation-direction", "normal", false, false, None;
		AnimationFillMode => "animation-fill-mode", "none", false, false, None;
		AnimationPlayState => "animation-play-state", "running", false, false, None;
		AnimationTimeline => "animation-timeline", "auto", false, false, None;
		AnimationRange => "animation-range", "normal", false, false, None;
		ScrollTimelineName => "scroll-timeline-name", "none", false, false, None;
		ScrollTimelineAxis => "scroll-timeline-axis", "block", false, false, None;
		TimelineScope => "timeline-scope", "none", false, false, None;
		WillChange => "will-change", "auto", false, false, Composite;
		CaretColor => "caret-color", "auto", true, true, Paint;
		AccentColor => "accent-color", "auto", true, true, Paint;
		ScrollbarWidth => "scrollbar-width", "auto", false, false, Layout;
		ScrollbarColor => "scrollbar-color", "auto", true, false, Paint;
		OverscrollBehaviorX => "overscroll-behavior-x", "auto", false, false, None;
		OverscrollBehaviorY => "overscroll-behavior-y", "auto", false, false, None;
		ScrollPaddingTop => "scroll-padding-top", "auto", false, false, None;
		ScrollPaddingRight => "scroll-padding-right", "auto", false, false, None;
		ScrollPaddingBottom => "scroll-padding-bottom", "auto", false, false, None;
		ScrollPaddingLeft => "scroll-padding-left", "auto", false, false, None;
		TouchAction => "touch-action", "auto", false, false, None;
		StencilHold => "-stencil-hold", "auto", false, false, None;
		StencilAim => "-stencil-aim", "none", false, false, None;
		StencilBackdropSense => "-stencil-backdrop-sense", "none", false, false, Paint;
		StencilVibrancy => "-stencil-vibrancy", "none", true, false, Paint;
		ScrollBehavior => "scroll-behavior", "auto", false, false, None;
		OverflowAnchor => "overflow-anchor", "auto", false, false, None;
		ContentVisibility => "content-visibility", "visible", false, false, Layout;
		ContainIntrinsicWidth => "contain-intrinsic-width", "none", false, false, Layout;
		ContainIntrinsicHeight => "contain-intrinsic-height", "none", false, false, Layout;
		ScrollSnapType => "scroll-snap-type", "none", false, false, None;
		ScrollSnapAlign => "scroll-snap-align", "none", false, false, None;
		ScrollSnapStop => "scroll-snap-stop", "normal", false, false, None;
		AppRegion => "app-region", "none", false, false, None;
		OutlineWidth => "outline-width", "medium", false, true, Paint;
		OutlineStyle => "outline-style", "none", false, false, Paint;
		OutlineColor => "outline-color", "currentcolor", false, true, Paint;
		OutlineOffset => "outline-offset", "0", false, true, Paint;
		Content => "content", "normal", false, false, Layout;
		Stroke => "stroke", "none", true, true, Paint;
		StrokeWidth => "stroke-width", "1", true, true, Paint;
		StrokeLinecap => "stroke-linecap", "butt", true, false, Paint;
		StrokeLinejoin => "stroke-linejoin", "miter", true, false, Paint;
		StrokeMiterlimit => "stroke-miterlimit", "4", true, true, Paint;
		StrokeDasharray => "stroke-dasharray", "none", true, true, Paint;
		StrokeDashoffset => "stroke-dashoffset", "0", true, true, Paint;
		StrokeOpacity => "stroke-opacity", "1", true, true, Paint;
		Fill => "fill", "black", true, true, Paint;
		FillOpacity => "fill-opacity", "1", true, true, Paint;
		StopColor => "stop-color", "black", false, true, Paint;
		StopOpacity => "stop-opacity", "1", false, true, Paint;
		Rx => "rx", "auto", false, true, Paint;
		Ry => "ry", "auto", false, true, Paint;
		All => "all", "unset", false, false, Layout;
		FillRule => "fill-rule", "nonzero", true, false, Paint;
		ClipRule => "clip-rule", "nonzero", true, false, Paint;
		PaintOrder => "paint-order", "normal", true, false, Paint;
		VectorEffect => "vector-effect", "none", false, false, Paint;
		TextAnchor => "text-anchor", "start", true, false, Paint;
		DominantBaseline => "dominant-baseline", "auto", true, false, Layout;
		AlignmentBaseline => "alignment-baseline", "auto", false, false, Paint;
		BaselineShift => "baseline-shift", "baseline", false, true, Layout;
		MarkerStart => "marker-start", "none", true, false, Paint;
		MarkerMid => "marker-mid", "none", true, false, Paint;
		MarkerEnd => "marker-end", "none", true, false, Paint;
		MaskType => "mask-type", "luminance", false, false, Paint;
		ShapeRendering => "shape-rendering", "auto", true, false, Paint;
		TextRendering => "text-rendering", "auto", true, false, Paint;
		ColorInterpolation => "color-interpolation", "srgb", true, false, Paint;
		ColorInterpolationFilters => "color-interpolation-filters", "linearrgb", true, false, Paint;
		FloodColor => "flood-color", "black", false, true, Paint;
		FloodOpacity => "flood-opacity", "1", false, true, Paint;
		LightingColor => "lighting-color", "white", false, true, Paint;
		FontStretch => "font-stretch", "normal", true, false, Layout;
		FontVariantCaps => "font-variant-caps", "normal", true, false, Layout;
		WritingMode => "writing-mode", "horizontal-tb", true, false, Layout;
		TextOrientation => "text-orientation", "mixed", true, false, Layout;
		Direction => "direction", "ltr", true, false, Layout;
		UnicodeBidi => "unicode-bidi", "normal", false, false, Layout;
		FontVariationSettings => "font-variation-settings", "normal", true, false, Layout;
		FontOpticalSizing => "font-optical-sizing", "auto", true, false, Layout;
		// Keep the logical longhands consecutive for `is_logical`.
		InlineSize => "inline-size", "auto", false, true, Layout;
		BlockSize => "block-size", "auto", false, true, Layout;
		MinInlineSize => "min-inline-size", "auto", false, true, Layout;
		MinBlockSize => "min-block-size", "auto", false, true, Layout;
		MaxInlineSize => "max-inline-size", "none", false, true, Layout;
		MaxBlockSize => "max-block-size", "none", false, true, Layout;
		MarginInlineStart => "margin-inline-start", "0px", false, true, Layout;
		MarginInlineEnd => "margin-inline-end", "0px", false, true, Layout;
		MarginBlockStart => "margin-block-start", "0px", false, true, Layout;
		MarginBlockEnd => "margin-block-end", "0px", false, true, Layout;
		PaddingInlineStart => "padding-inline-start", "0px", false, true, Layout;
		PaddingInlineEnd => "padding-inline-end", "0px", false, true, Layout;
		PaddingBlockStart => "padding-block-start", "0px", false, true, Layout;
		PaddingBlockEnd => "padding-block-end", "0px", false, true, Layout;
		InsetInlineStart => "inset-inline-start", "auto", false, true, Layout;
		InsetInlineEnd => "inset-inline-end", "auto", false, true, Layout;
		InsetBlockStart => "inset-block-start", "auto", false, true, Layout;
		InsetBlockEnd => "inset-block-end", "auto", false, true, Layout;
		BorderInlineStartWidth => "border-inline-start-width", "medium", false, true, Layout;
		BorderInlineEndWidth => "border-inline-end-width", "medium", false, true, Layout;
		BorderBlockStartWidth => "border-block-start-width", "medium", false, true, Layout;
		BorderBlockEndWidth => "border-block-end-width", "medium", false, true, Layout;
		BorderInlineStartStyle => "border-inline-start-style", "none", false, false, Paint;
		BorderInlineEndStyle => "border-inline-end-style", "none", false, false, Paint;
		BorderBlockStartStyle => "border-block-start-style", "none", false, false, Paint;
		BorderBlockEndStyle => "border-block-end-style", "none", false, false, Paint;
		BorderInlineStartColor => "border-inline-start-color", "currentcolor", false, true, Paint;
		BorderInlineEndColor => "border-inline-end-color", "currentcolor", false, true, Paint;
		BorderBlockStartColor => "border-block-start-color", "currentcolor", false, true, Paint;
		BorderBlockEndColor => "border-block-end-color", "currentcolor", false, true, Paint;
		BorderStartStartRadius => "border-start-start-radius", "0px", false, true, Paint;
		BorderStartEndRadius => "border-start-end-radius", "0px", false, true, Paint;
		BorderEndStartRadius => "border-end-start-radius", "0px", false, true, Paint;
		BorderEndEndRadius => "border-end-end-radius", "0px", false, true, Paint;
		ScrollPaddingInlineStart => "scroll-padding-inline-start", "auto", false, false, None;
		ScrollPaddingInlineEnd => "scroll-padding-inline-end", "auto", false, false, None;
		ScrollPaddingBlockStart => "scroll-padding-block-start", "auto", false, false, None;
		ScrollPaddingBlockEnd => "scroll-padding-block-end", "auto", false, false, None;
		OverflowInline => "overflow-inline", "visible", false, false, Layout;
		OverflowBlock => "overflow-block", "visible", false, false, Layout;
		OverscrollBehaviorInline => "overscroll-behavior-inline", "auto", false, false, None;
		OverscrollBehaviorBlock => "overscroll-behavior-block", "auto", false, false, None;
		ContainIntrinsicInlineSize => "contain-intrinsic-inline-size", "none", false, false, Layout;
		ContainIntrinsicBlockSize => "contain-intrinsic-block-size", "none", false, false, Layout;
		D => "d", "none", false, true, Paint;
		Cx => "cx", "0", false, true, Paint;
		Cy => "cy", "0", false, true, Paint;
		R => "r", "0", false, true, Paint;
		X => "x", "0", false, true, Paint;
		Y => "y", "0", false, true, Paint;
		FontKerning => "font-kerning", "auto", true, false, Layout;
		FontVariantLigatures => "font-variant-ligatures", "normal", true, false, Layout;
	}
	shorthands {
		Margin => "margin", [MarginTop, MarginRight, MarginBottom, MarginLeft];
		Padding => "padding", [PaddingTop, PaddingRight, PaddingBottom, PaddingLeft];
		Inset => "inset", [Top, Right, Bottom, Left];
		ScrollPadding => "scroll-padding", [ScrollPaddingTop, ScrollPaddingRight, ScrollPaddingBottom, ScrollPaddingLeft];
		BorderWidth => "border-width", [BorderTopWidth, BorderRightWidth, BorderBottomWidth, BorderLeftWidth];
		BorderStyle => "border-style", [BorderTopStyle, BorderRightStyle, BorderBottomStyle, BorderLeftStyle];
		BorderColor => "border-color", [BorderTopColor, BorderRightColor, BorderBottomColor, BorderLeftColor];
		BorderTop => "border-top", [BorderTopWidth, BorderTopStyle, BorderTopColor];
		BorderRight => "border-right", [BorderRightWidth, BorderRightStyle, BorderRightColor];
		BorderBottom => "border-bottom", [BorderBottomWidth, BorderBottomStyle, BorderBottomColor];
		BorderLeft => "border-left", [BorderLeftWidth, BorderLeftStyle, BorderLeftColor];
		Border => "border", [
			BorderTopWidth, BorderRightWidth, BorderBottomWidth, BorderLeftWidth,
			BorderTopStyle, BorderRightStyle, BorderBottomStyle, BorderLeftStyle,
			BorderTopColor, BorderRightColor, BorderBottomColor, BorderLeftColor,
		];
		BorderRadius => "border-radius", [BorderTopLeftRadius, BorderTopRightRadius, BorderBottomRightRadius, BorderBottomLeftRadius];
		Background => "background", [
			BackgroundColor, BackgroundImage, BackgroundPosition, BackgroundSize, BackgroundRepeat, BackgroundOrigin,
			BackgroundClip,
		];
		Mask => "mask", [MaskImage, MaskPosition, MaskSize, MaskRepeat, MaskOrigin, MaskClip, MaskComposite, MaskMode];
		Font => "font", [FontStyle, FontVariantLigatures, FontVariantCaps, FontVariantNumeric, FontVariantEmoji, FontWeight, FontStretch, FontVariationSettings, FontOpticalSizing, FontKerning, FontSize, LineHeight, FontFamily];
		FontVariant => "font-variant", [FontVariantLigatures, FontVariantCaps, FontVariantNumeric, FontVariantEmoji];
		Flex => "flex", [FlexGrow, FlexShrink, FlexBasis];
		FlexFlow => "flex-flow", [FlexDirection, FlexWrap];
		Gap => "gap", [RowGap, ColumnGap];
		PlaceItems => "place-items", [AlignItems, JustifyItems];
		PlaceContent => "place-content", [AlignContent, JustifyContent];
		Overflow => "overflow", [OverflowX, OverflowY];
		OverscrollBehavior => "overscroll-behavior", [OverscrollBehaviorX, OverscrollBehaviorY];
		Container => "container", [ContainerName, ContainerType];
		ContainIntrinsicSize => "contain-intrinsic-size", [ContainIntrinsicWidth, ContainIntrinsicHeight];
		MarginInline => "margin-inline", [MarginInlineStart, MarginInlineEnd];
		MarginBlock => "margin-block", [MarginBlockStart, MarginBlockEnd];
		PaddingInline => "padding-inline", [PaddingInlineStart, PaddingInlineEnd];
		PaddingBlock => "padding-block", [PaddingBlockStart, PaddingBlockEnd];
		InsetInline => "inset-inline", [InsetInlineStart, InsetInlineEnd];
		InsetBlock => "inset-block", [InsetBlockStart, InsetBlockEnd];
		ScrollPaddingInline => "scroll-padding-inline", [ScrollPaddingInlineStart, ScrollPaddingInlineEnd];
		ScrollPaddingBlock => "scroll-padding-block", [ScrollPaddingBlockStart, ScrollPaddingBlockEnd];
		BorderInlineStart => "border-inline-start", [BorderInlineStartWidth, BorderInlineStartStyle, BorderInlineStartColor];
		BorderInlineEnd => "border-inline-end", [BorderInlineEndWidth, BorderInlineEndStyle, BorderInlineEndColor];
		BorderBlockStart => "border-block-start", [BorderBlockStartWidth, BorderBlockStartStyle, BorderBlockStartColor];
		BorderBlockEnd => "border-block-end", [BorderBlockEndWidth, BorderBlockEndStyle, BorderBlockEndColor];
		BorderInline => "border-inline", [
			BorderInlineStartWidth, BorderInlineEndWidth, BorderInlineStartStyle,
			BorderInlineEndStyle, BorderInlineStartColor, BorderInlineEndColor,
		];
		BorderBlock => "border-block", [
			BorderBlockStartWidth, BorderBlockEndWidth, BorderBlockStartStyle,
			BorderBlockEndStyle, BorderBlockStartColor, BorderBlockEndColor,
		];
		BorderInlineWidth => "border-inline-width", [BorderInlineStartWidth, BorderInlineEndWidth];
		BorderBlockWidth => "border-block-width", [BorderBlockStartWidth, BorderBlockEndWidth];
		BorderInlineStyle => "border-inline-style", [BorderInlineStartStyle, BorderInlineEndStyle];
		BorderBlockStyle => "border-block-style", [BorderBlockStartStyle, BorderBlockEndStyle];
		BorderInlineColor => "border-inline-color", [BorderInlineStartColor, BorderInlineEndColor];
		BorderBlockColor => "border-block-color", [BorderBlockStartColor, BorderBlockEndColor];
		Transition => "transition", [TransitionProperty, TransitionDuration, TransitionTimingFunction, TransitionDelay];
		Animation => "animation", [
			AnimationName, AnimationDuration, AnimationTimingFunction, AnimationDelay, AnimationIterationCount,
			AnimationDirection, AnimationFillMode, AnimationPlayState,
		];
		TextDecoration => "text-decoration", [TextDecorationLine, TextDecorationStyle, TextDecorationColor];
		WebkitTextStroke => "-webkit-text-stroke", [WebkitTextStrokeWidth, WebkitTextStrokeColor];
		ListStyle => "list-style", [ListStyleType, ListStylePosition, ListStyleImage];
		GridTemplate => "grid-template", [GridTemplateRows, GridTemplateColumns];
		Grid => "grid", [GridTemplateRows, GridTemplateColumns, GridAutoFlow, GridAutoRows, GridAutoColumns];
		Outline => "outline", [OutlineWidth, OutlineStyle, OutlineColor];
		TextBox => "text-box", [TextBoxTrim, TextBoxEdge];
		Marker => "marker", [MarkerStart, MarkerMid, MarkerEnd];
	}
}

/// Vendor-prefixed and legacy names that alias a standard property.
pub const ALIASES: &[(&str, Property)] = &[
	("-webkit-backdrop-filter", Property::BackdropFilter),
	("-webkit-mask", Property::Mask),
	("-webkit-mask-image", Property::MaskImage),
	("-webkit-mask-position", Property::MaskPosition),
	("-webkit-mask-size", Property::MaskSize),
	("-webkit-mask-repeat", Property::MaskRepeat),
	("-webkit-mask-origin", Property::MaskOrigin),
	("-webkit-mask-clip", Property::MaskClip),
	("-webkit-mask-composite", Property::MaskComposite),
	("-webkit-background-clip", Property::BackgroundClip),
	("-webkit-user-select", Property::UserSelect),
	("-webkit-transform", Property::Transform),
	("-webkit-filter", Property::Filter),
	("-webkit-app-region", Property::AppRegion),
	("-webkit-line-clamp", Property::LineClamp),
	("word-wrap", Property::OverflowWrap),
	("grid-gap", Property::Gap),
	("grid-row-gap", Property::RowGap),
	("grid-column-gap", Property::ColumnGap),
];

/// Known properties that are accepted and dropped (no rendering effect here).
///
/// `-moz-osx-font-smoothing` is Firefox-only: Chrome drops it too.
/// `-webkit-box-orient` only pairs with `display: -webkit-box`, which always
/// lays out as its vertical (line-clamp) form.
pub const IGNORED_PROPERTIES: &[&str] =
	&["-moz-osx-font-smoothing", "-webkit-tap-highlight-color", "-webkit-box-orient"];

const PROP_TABLE_SIZE: usize = 1024;
const PROP_TABLE_MASK: usize = PROP_TABLE_SIZE - 1;
const PROP_EMPTY: u16 = u16::MAX;
const PROP_BUILTIN_COUNT: usize = Property::BUILTIN_NAMES.len();

/// Case-folding 10-bit hash for CSS property names (all ASCII lowercase + `-`).
#[inline]
const fn prop_hash(bytes: &[u8]) -> usize {
	let mut h: u32 = 0x811c_9dc5 ^ (bytes.len() as u32);
	let mut i = 0;
	while i < bytes.len() {
		h = (h ^ ((bytes[i] | 0x20) as u32)).wrapping_mul(0x0100_0193);
		i += 1;
	}
	((h ^ (h >> 16)) as usize) & PROP_TABLE_MASK
}

/// Compile-time open-addressed index over [`Property::BUILTIN_NAMES`] followed
/// by [`ALIASES`].
const PROP_INDEX: [u16; PROP_TABLE_SIZE] = const {
	let mut table = [PROP_EMPTY; PROP_TABLE_SIZE];
	let mut i = 0;
	while i < PROP_BUILTIN_COUNT {
		let mut slot = prop_hash(Property::BUILTIN_NAMES[i].0.as_bytes());
		while table[slot] != PROP_EMPTY {
			slot = (slot + 1) & PROP_TABLE_MASK;
		}
		table[slot] = i as u16;
		i += 1;
	}
	let mut j = 0;
	while j < ALIASES.len() {
		let mut slot = prop_hash(ALIASES[j].0.as_bytes());
		while table[slot] != PROP_EMPTY {
			slot = (slot + 1) & PROP_TABLE_MASK;
		}
		table[slot] = (PROP_BUILTIN_COUNT + j) as u16;
		j += 1;
	}
	table
};

impl Property {
	/// Looks up a property by name (ASCII case-insensitive), including vendor
	/// aliases and the longhands registered so far
	/// ([`crate::register_property`]).
	/// Case-insensitive O(1) lookup among built-in longhands, shorthands, and
	/// aliases.
	#[inline]
	pub(crate) fn lookup_builtin(name: &str) -> Option<Self> {
		let bytes = name.as_bytes();
		if bytes.is_empty() || bytes.len() > 40 {
			return None;
		}
		let mut slot = prop_hash(bytes);
		loop {
			let idx = PROP_INDEX[slot];
			if idx == PROP_EMPTY {
				return None;
			}
			let idx = usize::from(idx);
			let (entry_name, prop) = if idx < PROP_BUILTIN_COUNT {
				Property::BUILTIN_NAMES[idx]
			} else {
				ALIASES[idx - PROP_BUILTIN_COUNT]
			};
			if entry_name.eq_ignore_ascii_case(name) {
				return Some(prop);
			}
			slot = (slot + 1) & PROP_TABLE_MASK;
		}
	}

	/// Looks up a property by name (ASCII case-insensitive), including vendor
	/// aliases and the longhands registered so far
	/// ([`crate::register_property`]).
	#[must_use]
	#[inline]
	pub fn from_name(name: &str) -> Option<Self> {
		if let Some(prop) = Self::lookup_builtin(name) {
			return Some(prop);
		}
		let registered = &Self::all_longhands()[BUILTIN_LONGHAND_COUNT..];
		if registered.is_empty() {
			return None;
		}
		registered
			.iter()
			.copied()
			.find(|p| p.name().eq_ignore_ascii_case(name))
	}

	/// The parsed initial value (`None` for shorthands and custom properties).
	#[must_use]
	pub fn initial(self) -> Option<Value> {
		let css = self.initial_css()?;
		let mut input = Parser::new(css);
		longhand_value(self, &mut input).ok()
	}
}

/// Translates legacy `-webkit-mask-composite` operators to standard ones.
#[must_use]
pub fn translate_webkit_mask_composite(raw: &str) -> String {
	let mut out = String::with_capacity(raw.len());
	let mut buf = [0u8; 64];
	for (i, op) in raw.split(',').enumerate() {
		if i > 0 {
			out.push(',');
		}
		let trimmed = op.trim();
		let mapped = match crate::ascii_lower(trimmed, &mut buf) {
			Some("xor") => "exclude",
			Some("source-over") => "add",
			Some("source-in") => "intersect",
			Some("source-out") => "subtract",
			_ => trimmed,
		};
		out.push_str(mapped);
	}
	out
}

/// Parses a CSS-wide keyword.
pub fn css_wide<'i>(input: &mut Parser<'i>) -> ResultAt<'i, CssWide> {
	let name = input.expect_ident()?;
	if name.eq_ignore_ascii_case("inherit") {
		Ok(CssWide::Inherit)
	} else if name.eq_ignore_ascii_case("initial") {
		Ok(CssWide::Initial)
	} else if name.eq_ignore_ascii_case("unset") {
		Ok(CssWide::Unset)
	} else {
		reject!("error.not_a_css_wide_keyword")
	}
}

// ---------------------------------------------------------------------------
// Longhand grammars
// ---------------------------------------------------------------------------

/// `display` keywords.
const DISPLAY: &[K] = &[
	K::None,
	K::Block,
	K::Inline,
	K::InlineBlock,
	K::Flex,
	K::InlineFlex,
	K::Grid,
	K::InlineGrid,
	K::Contents,
	K::ListItem,
	K::FlowRoot,
	K::Table,
	K::TableRow,
	K::TableCell,
	K::TableRowGroup,
	K::TableHeaderGroup,
	K::WebkitBox,
	K::WebkitInlineBox,
];
/// `<content-position>` keywords an `<overflow-position>` may precede.
const CONTENT_POSITION: &[K] =
	&[K::Center, K::Start, K::End, K::FlexStart, K::FlexEnd, K::Left, K::Right];
/// Box alignment keywords.
const ALIGN: &[K] = &[
	K::Normal,
	K::Auto,
	K::Stretch,
	K::Center,
	K::Start,
	K::End,
	K::FlexStart,
	K::FlexEnd,
	K::SelfStart,
	K::SelfEnd,
	K::Baseline,
	K::SpaceBetween,
	K::SpaceAround,
	K::SpaceEvenly,
	K::Left,
	K::Right,
	K::Legacy,
];
/// `border-style` / `outline-style` keywords.
const LINE_STYLE: &[K] = &[
	K::None,
	K::Hidden,
	K::Solid,
	K::Dashed,
	K::Dotted,
	K::Double,
	K::Groove,
	K::Ridge,
	K::Inset,
	K::Outset,
	K::Auto,
];
/// `mix-blend-mode` keywords.
const BLEND: &[K] = &[
	K::Normal,
	K::Multiply,
	K::Screen,
	K::Overlay,
	K::Darken,
	K::Lighten,
	K::ColorDodge,
	K::ColorBurn,
	K::HardLight,
	K::SoftLight,
	K::Difference,
	K::Exclusion,
	K::Hue,
	K::Saturation,
	K::Color,
	K::Luminosity,
	K::PlusLighter,
];
/// `pointer-events` keywords shared by CSS declarations and SVG presentation
/// attributes.
pub const POINTER_EVENTS: &[K] = &[
	K::Auto,
	K::None,
	K::VisiblePainted,
	K::VisibleFill,
	K::VisibleStroke,
	K::Visible,
	K::Painted,
	K::Fill,
	K::Stroke,
	K::All,
	K::BoundingBox,
	K::StencilWheel,
];
/// `cursor` keywords (every CSS UI 3 keyword; `url()` images are not
/// supported).
const CURSOR: &[K] = &[
	K::Auto,
	K::Default,
	K::None,
	K::Pointer,
	K::Text,
	K::Grab,
	K::Grabbing,
	K::ZoomIn,
	K::ZoomOut,
	K::Crosshair,
	K::Move,
	K::NotAllowed,
	K::Wait,
	K::Progress,
	K::Help,
	K::ContextMenu,
	K::Cell,
	K::VerticalText,
	K::Alias,
	K::Copy,
	K::NoDrop,
	K::AllScroll,
	K::ColResize,
	K::RowResize,
	K::NResize,
	K::EResize,
	K::SResize,
	K::WResize,
	K::NeResize,
	K::NwResize,
	K::SeResize,
	K::SwResize,
	K::EwResize,
	K::NsResize,
	K::NeswResize,
	K::NwseResize,
];
/// Box keywords for `*-origin`.
const BOXES: &[K] = &[K::BorderBox, K::PaddingBox, K::ContentBox];
/// Box keywords for `background-clip`.
const BG_CLIP: &[K] = &[K::BorderBox, K::PaddingBox, K::ContentBox, K::Text];
/// Box keywords for `mask-clip`.
const MASK_CLIP: &[K] = &[K::BorderBox, K::PaddingBox, K::ContentBox, K::NoClip];
/// Compositing operators.
const COMPOSITE: &[K] = &[K::Add, K::Subtract, K::Intersect, K::Exclude];
/// Mask modes.
const MASK_MODE: &[K] = &[K::Alpha, K::Luminance, K::MatchSource];
/// `font-variant-numeric` keywords.
const NUMERIC: &[K] = &[
	K::TabularNums,
	K::ProportionalNums,
	K::LiningNums,
	K::OldstyleNums,
	K::DiagonalFractions,
	K::StackedFractions,
	K::Ordinal,
	K::SlashedZero,
];

/// Parses a keyword into a value.
fn kw<'i>(input: &mut Parser<'i>, allowed: &[K]) -> ResultAt<'i, Value> {
	values::keyword(input, allowed).map(Value::Keyword)
}

/// `align-content` / `justify-content`: a box alignment keyword, or
/// `safe`/`unsafe` before a `<content-position>`, kept as
/// `Value::Keywords([overflow, position])`
/// (<https://www.w3.org/TR/css-align-3/#overflow-values>).
fn content_alignment<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let Ok(overflow) = input.try_parse(|i| values::keyword(i, &[K::Safe, K::Unsafe])) else {
		return kw(input, ALIGN);
	};
	let position = values::keyword(input, CONTENT_POSITION)?;
	Ok(Value::Keywords([overflow, position].into()))
}

/// Parses one of `allowed` keywords, else a length.
fn length_or<'i>(input: &mut Parser<'i>, allowed: &[K], unitless: bool) -> ResultAt<'i, Value> {
	if let Ok(k) = input.try_parse(|i| values::keyword(i, allowed)) {
		return Ok(Value::Keyword(k));
	}
	values::length(input, unitless).map(Value::Length)
}

/// Converts a stack-backed `SmallVec<[T; 4]>` into a [`CssShared`] without
/// allocating an intermediate `Vec` for inline lists (up to 4 items), and
/// reusing the spilled buffer directly for longer lists.
fn shared_from_small<T>(items: SmallVec<[T; 4]>) -> CssShared<T> {
	let arc: Arc<[T]> = match items.len() {
		0 => return CssShared::Static(&[]),
		1 => {
			let mut it = items.into_iter();
			Arc::from([it.next().expect("len 1")])
		},
		2 => {
			let mut it = items.into_iter();
			Arc::from([it.next().expect("len 2"), it.next().expect("len 2")])
		},
		3 => {
			let mut it = items.into_iter();
			Arc::from([
				it.next().expect("len 3"),
				it.next().expect("len 3"),
				it.next().expect("len 3"),
			])
		},
		4 => match items.into_inner() {
			Ok(arr) => Arc::from(arr),
			Err(v) => Arc::from(v.into_vec()),
		},
		_ => Arc::from(items.into_vec()),
	};
	CssShared::from(arc)
}

/// Parses a comma-separated list directly into a [`CssShared`] without an
/// intermediate heap `Vec` for lists up to 4 items.
fn parse_comma_shared<'i, T>(
	input: &mut Parser<'i>,
	mut parse: impl FnMut(&mut Parser<'i>) -> ResultAt<'i, T>,
) -> ResultAt<'i, CssShared<T>> {
	input.skip_whitespace();
	let first = input.parse_until_before(Delimiter::COMMA, &mut parse)?;
	if input.next().is_err() {
		return Ok(CssShared::from(Arc::from([first])));
	}
	let mut items = SmallVec::<[T; 4]>::new();
	items.push(first);
	loop {
		input.skip_whitespace();
		items.push(input.parse_until_before(Delimiter::COMMA, &mut parse)?);
		match input.next() {
			Err(_) => return Ok(shared_from_small(items)),
			Ok(&Token::Comma) => {},
			Ok(_) => unreachable!(),
		}
	}
}

const DEFAULT_IMAGES: &[Image] = &[Image::None];
const DEFAULT_POSITIONS: &[Position] =
	&[Position { x: Length::Percent(0.0), y: Length::Percent(0.0) }];
const DEFAULT_SIZES: &[BgSize] = &[BgSize::Explicit(None, None)];
const DEFAULT_REPEATS: &[BgRepeat] = &[BgRepeat { x: RepeatStyle::Repeat, y: RepeatStyle::Repeat }];
const DEFAULT_ZERO_TIMES: &[f32] = &[0.0];
const DEFAULT_ONE_COUNTS: &[f32] = &[1.0];
const DEFAULT_ANIMATION_NONE: &[Option<CssText>] = &[None];
const DEFAULT_AUTO_TRACKS: &[TrackSize] = &[TrackSize::Auto];

fn shared_image(image: Image) -> CssShared<Image> {
	if matches!(image, Image::None) {
		CssShared::Static(DEFAULT_IMAGES)
	} else {
		CssShared::from(Arc::from([image]))
	}
}

fn shared_position(pos: Position) -> CssShared<Position> {
	if matches!(
		(&pos.x, &pos.y),
		(Length::Percent(x), Length::Percent(y))
			if x.to_bits() == 0.0_f32.to_bits() && y.to_bits() == 0.0_f32.to_bits()
	) {
		CssShared::Static(DEFAULT_POSITIONS)
	} else {
		CssShared::from(Arc::from([pos]))
	}
}

fn shared_size(size: BgSize) -> CssShared<BgSize> {
	if matches!(size, BgSize::Explicit(None, None)) {
		CssShared::Static(DEFAULT_SIZES)
	} else {
		CssShared::from(Arc::from([size]))
	}
}

fn shared_repeat(repeat: BgRepeat) -> CssShared<BgRepeat> {
	if repeat == DEFAULT_REPEATS[0] {
		CssShared::Static(DEFAULT_REPEATS)
	} else {
		CssShared::from(Arc::from([repeat]))
	}
}

fn shared_time(time: f32) -> CssShared<f32> {
	if time.to_bits() == 0.0_f32.to_bits() {
		CssShared::Static(DEFAULT_ZERO_TIMES)
	} else {
		CssShared::from(Arc::from([time]))
	}
}

fn shared_timing(timing: TimingFunction) -> CssShared<TimingFunction> {
	const EASE: &[TimingFunction] = &[TimingFunction::EASE];
	const EASE_IN: &[TimingFunction] = &[TimingFunction::EASE_IN];
	const EASE_OUT: &[TimingFunction] = &[TimingFunction::EASE_OUT];
	const EASE_IN_OUT: &[TimingFunction] = &[TimingFunction::EASE_IN_OUT];
	const LINEAR: &[TimingFunction] = &[TimingFunction::Linear];
	if timing == TimingFunction::EASE {
		CssShared::Static(EASE)
	} else if timing == TimingFunction::EASE_IN {
		CssShared::Static(EASE_IN)
	} else if timing == TimingFunction::EASE_OUT {
		CssShared::Static(EASE_OUT)
	} else if timing == TimingFunction::EASE_IN_OUT {
		CssShared::Static(EASE_IN_OUT)
	} else if timing == TimingFunction::Linear {
		CssShared::Static(LINEAR)
	} else {
		CssShared::from(Arc::from([timing]))
	}
}

fn shared_keyword(k: K) -> CssShared<K> {
	const PADDING_BOX: &[K] = &[K::PaddingBox];
	const BORDER_BOX: &[K] = &[K::BorderBox];
	const CONTENT_BOX: &[K] = &[K::ContentBox];
	const ADD: &[K] = &[K::Add];
	const MATCH_SOURCE: &[K] = &[K::MatchSource];
	const NORMAL: &[K] = &[K::Normal];
	const NONE: &[K] = &[K::None];
	const RUNNING: &[K] = &[K::Running];
	const FORWARDS: &[K] = &[K::Forwards];
	const BOTH: &[K] = &[K::Both];
	match k {
		K::PaddingBox => CssShared::Static(PADDING_BOX),
		K::BorderBox => CssShared::Static(BORDER_BOX),
		K::ContentBox => CssShared::Static(CONTENT_BOX),
		K::Add => CssShared::Static(ADD),
		K::MatchSource => CssShared::Static(MATCH_SOURCE),
		K::Normal => CssShared::Static(NORMAL),
		K::None => CssShared::Static(NONE),
		K::Running => CssShared::Static(RUNNING),
		K::Forwards => CssShared::Static(FORWARDS),
		K::Both => CssShared::Static(BOTH),
		other => CssShared::from(Arc::from([other])),
	}
}

fn shared_transition_target(target: TransitionTarget) -> CssShared<TransitionTarget> {
	const ALL: &[TransitionTarget] = &[TransitionTarget::All];
	const NONE: &[TransitionTarget] = &[TransitionTarget::None];
	match target {
		TransitionTarget::All => CssShared::Static(ALL),
		TransitionTarget::None => CssShared::Static(NONE),
		other => CssShared::from(Arc::from([other])),
	}
}

/// Parses a comma-separated list of keywords.
fn kw_list<'i>(input: &mut Parser<'i>, allowed: &[K]) -> ResultAt<'i, Value> {
	parse_comma_shared(input, |i| values::keyword(i, allowed)).map(Value::Keywords)
}

/// Parses a space-separated set of keywords (`none` / `normal` alone allowed if
/// listed first).
fn kw_set<'i>(input: &mut Parser<'i>, alone: K, allowed: &[K]) -> ResultAt<'i, Value> {
	if input.try_parse(|i| values::keyword(i, &[alone])).is_ok() {
		return Ok(Value::Keyword(alone));
	}
	let mut list = SmallVec::<[K; 4]>::new();
	while let Ok(k) = input.try_parse(|i| values::keyword(i, allowed)) {
		if list.contains(&k) {
			return reject!("error.duplicate", detail = k.name());
		}
		list.push(k);
	}
	if list.is_empty() {
		return reject!("error.expected_a_keyword");
	}
	Ok(Value::Keywords(CssShared::from(Arc::from_iter(list.iter().copied()))))
}

/// Parses `contain`: `none | strict | content | [size || inline-size ||
/// layout || style || paint]`, `size` and `inline-size` exclusive.
fn contain<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(k) = input.try_parse(|i| values::keyword(i, &[K::None, K::Strict, K::Content])) {
		return Ok(Value::Keyword(k));
	}
	let set = kw_set(input, K::None, &[K::Size, K::InlineSize, K::Layout, K::Style, K::Paint])?;
	if let Value::Keywords(list) = &set
		&& list.contains(&K::Size)
		&& list.contains(&K::InlineSize)
	{
		return reject!("error.size_and_inline_size_are_exclusive");
	}
	Ok(set)
}

/// Parses `text-fit`: `[none | grow | shrink] [consistent | per-line |
/// per-line-all]? <percentage>?`, in that order (CSS Text 5).
fn text_fit<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let mode = match values::keyword(input, &[K::None, K::Grow, K::Shrink])? {
		K::Grow => Some(values::FitMode::Grow),
		K::Shrink => Some(values::FitMode::Shrink),
		_ => None,
	};
	let target =
		match input.try_parse(|i| values::keyword(i, &[K::Consistent, K::PerLine, K::PerLineAll])) {
			Ok(K::PerLine) => values::FitTarget::PerLine,
			Ok(K::PerLineAll) => values::FitTarget::PerLineAll,
			_ => values::FitTarget::Consistent,
		};
	let limit = match input.try_parse(Parser::expect_percentage) {
		Ok(fraction) if fraction < 0.0 => {
			return reject!("error.text_fit_takes_no_negative_limit");
		},
		Ok(fraction) => Some(fraction),
		Err(_) => None,
	};
	Ok(Value::TextFit(values::TextFit { mode, target, limit }))
}

/// Parses `<line-width>` (`thin` / `medium` / `thick` map to 1 / 3 / 5 px).
fn line_width<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Length> {
	if let Ok(k) = input.try_parse(|i| values::keyword(i, &[K::Thin, K::Medium, K::Thick])) {
		return Ok(Length::Px(match k {
			K::Thin => 1.0,
			K::Thick => 5.0,
			_ => 3.0,
		}));
	}
	let l = values::length(input, false)?;
	if matches!(l, Length::Percent(_)) {
		return reject!("error.line_widths_cannot_be_percentages");
	}
	Ok(l)
}

/// The prefixed text stroke takes a nonnegative line width, never a percentage.
fn text_stroke_width<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Length> {
	if let Ok(width) = input.try_parse(|i| values::keyword(i, &[K::Thin, K::Medium, K::Thick])) {
		return Ok(Length::Px(match width {
			K::Thin => 1.0,
			K::Thick => 5.0,
			_ => 3.0,
		}));
	}
	values::length_no_percentage(input, false, true)
}

/// Parses a color value (`currentColor` becomes a keyword).
fn color_value<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	Ok(values::color_or_current(input)?.map_or(Value::Keyword(K::CurrentColor), Value::Color))
}

/// Parses an `<alpha-value>` clamped to `0..=1`.
fn alpha<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	Ok(Value::Number(values::number_or_percent(input)?.clamp(0.0, 1.0)))
}

/// Parses a non-negative number.
fn non_negative<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let n = values::number(input)?;
	if n < 0.0 {
		return reject!("error.negative_value");
	}
	Ok(Value::Number(n))
}

/// Parses `zoom`: `normal` or a non-negative number or percentage, with `0`
/// (like `normal`) meaning no zoom, as browsers treat it.
fn zoom<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input
		.try_parse(|i| i.expect_ident_matching("normal"))
		.is_ok()
	{
		return Ok(Value::Number(1.0));
	}
	match values::number_or_percent(input)? {
		n if n < 0.0 => reject!("error.negative_zoom"),
		0.0 => Ok(Value::Number(1.0)),
		n => Ok(Value::Number(n)),
	}
}

/// Parses `font-style`, including the optional oblique angle.
fn font_style<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let keyword = values::keyword(input, &[K::Normal, K::Italic, K::Oblique])?;
	if keyword == K::Oblique
		&& let Ok(angle) = input.try_parse(values::angle)
	{
		return Ok(Value::FontOblique(angle.clamp(-90.0, 90.0)));
	}
	Ok(Value::Keyword(keyword))
}

const FONT_WIDTHS: &[K] = &[
	K::UltraCondensed,
	K::ExtraCondensed,
	K::Condensed,
	K::SemiCondensed,
	K::Normal,
	K::SemiExpanded,
	K::Expanded,
	K::ExtraExpanded,
	K::UltraExpanded,
];

/// Parses `font-stretch`: a named width or a non-negative percentage.
fn font_stretch<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(width) = input.try_parse(|i| kw(i, FONT_WIDTHS)) {
		return Ok(width);
	}
	let pct = input.expect_percentage()?;
	if pct < 0.0 {
		return reject!("error.negative_value");
	}
	Ok(Value::Length(Length::Percent(pct * 100.0)))
}

/// Parses a comma-separated list of OpenType design coordinates.
fn font_variation_settings<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input
		.try_parse(|input| input.expect_ident_matching("normal"))
		.is_ok()
	{
		return Ok(Value::Keyword(K::Normal));
	}
	let settings = parse_comma_shared(input, |input| {
		let tag = input.expect_string()?;
		let Ok(tag) = <[u8; 4]>::try_from(tag.as_bytes()) else {
			return Err(CssError::custom(Cause::Literal(
				"OpenType variation tags must be four printable ASCII characters",
			)));
		};
		if !tag.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
			return Err(CssError::custom(Cause::Literal(
				"OpenType variation tags must be four printable ASCII characters",
			)));
		}
		Ok((tag, input.expect_number()?))
	})?;
	Ok(Value::FontVariations(settings))
}

/// Parses a `font-weight`.
fn font_weight<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let token = input.next()?.clone();
	match token {
		Token::Number { value, .. } if (1.0..=1000.0).contains(&value) => Ok(Value::Number(value)),
		Token::Ident(name) => {
			let mut buf = [0u8; 64];
			match crate::ascii_lower(&name, &mut buf) {
				Some("normal") => Ok(Value::Number(400.0)),
				Some("bold") => Ok(Value::Number(700.0)),
				Some("bolder") => Ok(Value::Keyword(K::Bolder)),
				Some("lighter") => Ok(Value::Keyword(K::Lighter)),
				_ => reject!("error.unexpected_in_font_weight", name = name),
			}
		},
		t => unexpected(t),
	}
}

/// Parses `line-height`.
fn line_height<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input
		.try_parse(|i| i.expect_ident_matching("normal"))
		.is_ok()
	{
		return Ok(Value::Keyword(K::Normal));
	}
	if let Ok(n) = input.try_parse(|i| i.expect_number()) {
		return Ok(Value::Number(n));
	}
	values::length(input, false).map(Value::Length)
}

/// Parses an absolute or relative font size.
fn font_size<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(size) = input.try_parse(|i| {
		kw(i, &[
			K::XxSmall,
			K::XSmall,
			K::Small,
			K::Medium,
			K::Large,
			K::XLarge,
			K::XxLarge,
			K::XxxLarge,
			K::Smaller,
			K::Larger,
		])
	}) {
		return Ok(size);
	}
	values::length(input, false).map(Value::Length)
}

/// Parses one `transition-property` target without allocating for known
/// properties, `all`, or `none`.
fn transition_target<'i>(input: &mut Parser<'i>) -> ResultAt<'i, TransitionTarget> {
	let raw = input.expect_ident()?;
	let mut buf = [0u8; 64];
	if let Some(lower) = crate::ascii_lower(raw, &mut buf) {
		match lower {
			"all" => return Ok(TransitionTarget::All),
			"none" => return Ok(TransitionTarget::None),
			_ => {},
		}
	}
	Ok(Property::from_name(raw).map_or_else(
		|| TransitionTarget::Unknown(raw.to_ascii_lowercase().into()),
		TransitionTarget::Property,
	))
}

/// Parses `transition-property`.
fn transition_properties<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	parse_comma_shared(input, transition_target).map(Value::TransitionProperties)
}

/// Parses an `animation-name` entry.
fn animation_name<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Option<CssText>> {
	let token = input.next()?.clone();
	match token {
		Token::Ident(name) if name.eq_ignore_ascii_case("none") => Ok(None),
		Token::Ident(name) => Ok(Some(name.as_ref().into())),
		Token::QuotedString(name) => Ok(Some(name.as_ref().into())),
		t => unexpected(t),
	}
}

/// Parses an `animation-timeline` entry: `auto | none | <dashed-ident> |
/// scroll([nearest | root | self] || [block | inline | x | y])`.
fn timeline<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Timeline> {
	if input
		.try_parse(|i| i.expect_function_matching("scroll"))
		.is_ok()
	{
		return input.parse_nested_block(|i| {
			let mut scroller = None;
			let mut axis = None;
			while !i.is_exhausted() {
				let name = i.expect_ident_cloned()?;
				let mut buf = [0u8; 64];
				match crate::ascii_lower(&name, &mut buf) {
					Some("nearest") if scroller.is_none() => scroller = Some(Scroller::Nearest),
					Some("root") if scroller.is_none() => scroller = Some(Scroller::Root),
					Some("self") if scroller.is_none() => scroller = Some(Scroller::Itself),
					Some("block") if axis.is_none() => axis = Some(ScrollAxis::Block),
					Some("inline") if axis.is_none() => axis = Some(ScrollAxis::Inline),
					Some("x") if axis.is_none() => axis = Some(ScrollAxis::X),
					Some("y") if axis.is_none() => axis = Some(ScrollAxis::Y),
					_ => return reject!("error.unexpected_in_scroll", name = Text::Lowercase(name)),
				}
			}
			Ok(Timeline::Scroll(scroller.unwrap_or_default(), axis.unwrap_or_default()))
		});
	}
	let token = input.next()?.clone();
	match token {
		Token::Ident(name) if name.starts_with("--") => Ok(Timeline::Named(name.as_ref().into())),
		Token::Ident(name) if name.eq_ignore_ascii_case("auto") => Ok(Timeline::Auto),
		Token::Ident(name) if name.eq_ignore_ascii_case("none") => Ok(Timeline::None),
		t => unexpected(t),
	}
}

/// Parses an `animation-range` entry: `normal`, one `<length-percentage>`
/// (the start; the end stays `normal`) or two edges, each `normal` or a
/// `<length-percentage>` scroll offset (percentages of the scroll range).
fn animation_range<'i>(input: &mut Parser<'i>) -> ResultAt<'i, [Option<Length>; 2]> {
	let edge = |i: &mut Parser<'i>| -> ResultAt<'i, Option<Length>> {
		if i.try_parse(|i| i.expect_ident_matching("normal")).is_ok() {
			Ok(None)
		} else {
			values::length(i, false).map(Some)
		}
	};
	let start = edge(input)?;
	let end = input.try_parse(edge).unwrap_or(None);
	Ok([start, end])
}

/// Parses one of the keywords `alone`, or a comma-separated list of
/// `<dashed-ident>`s (case-sensitive) into [`Value::Idents`].
fn dashed_idents_or<'i>(input: &mut Parser<'i>, alone: &[K]) -> ResultAt<'i, Value> {
	if let Ok(k) = input.try_parse(|i| values::keyword(i, alone)) {
		return Ok(Value::Keyword(k));
	}
	input
		.parse_comma_separated(|i| {
			let token = i.next()?.clone();
			match token {
				Token::Ident(name) if name.starts_with("--") => Ok(name.as_ref().into()),
				t => unexpected(t),
			}
		})
		.map(|list| Value::Idents(list.into()))
}

/// Parses an iteration count (`infinite` is `f32::INFINITY`).
fn iteration_count<'i>(input: &mut Parser<'i>) -> ResultAt<'i, f32> {
	if input
		.try_parse(|i| i.expect_ident_matching("infinite"))
		.is_ok()
	{
		return Ok(f32::INFINITY);
	}
	let n = values::number(input)?;
	if n < 0.0 {
		return reject!("error.negative_iteration_count");
	}
	Ok(n)
}

/// Parses `content`.
fn content<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(k) = input.try_parse(|i| values::keyword(i, &[K::Normal, K::None])) {
		return Ok(Value::Keyword(k));
	}
	let mut items = Vec::new();
	while !input.is_exhausted() {
		let token = input.next()?.clone();
		match token {
			Token::QuotedString(s) => items.push(ContentItem::Str(s.as_ref().into())),
			Token::Function(name) if name.eq_ignore_ascii_case("attr") => {
				let attr = input.parse_nested_block(|i| -> ResultAt<'i, String> {
					Ok(i.expect_ident()?.to_string())
				})?;
				items.push(ContentItem::Attr(attr.into()));
			},
			t => return unexpected(t),
		}
	}
	if items.is_empty() {
		return reject!("error.expected_content");
	}
	Ok(Value::Content(items.into()))
}

/// Parses `fill` / `stroke` paint.
fn paint<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let start = input.state();
	let url = match input.next()? {
		Token::Ident(name) => {
			if let Some(keyword) =
				values::matching_keyword(name, &[K::None, K::ContextFill, K::ContextStroke])
			{
				return Ok(Value::Keyword(keyword));
			}
			false
		},
		Token::UnquotedUrl(_) => true,
		Token::Function(name) => name.eq_ignore_ascii_case("url"),
		_ => false,
	};
	input.reset(&start);
	if url && let Ok(url) = input.try_parse(values::url) {
		if input.is_exhausted() {
			return Ok(Value::Url(url.into()));
		}
		let fallback = if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
			PaintFallback::None
		} else {
			values::color_or_current(input)?.map_or(PaintFallback::CurrentColor, PaintFallback::Color)
		};
		return Ok(Value::PaintUrl(CssBox::new((url.into(), fallback))));
	}
	color_value(input)
}

/// Parses `stroke-dasharray`.
fn dasharray<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	dasharray_with_dpi(input, 96.0)
}

pub fn dasharray_with_dpi<'i>(input: &mut Parser<'i>, dpi: f32) -> ResultAt<'i, Value> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Value::Keyword(K::None));
	}
	let mut dashes = Vec::new();
	while !input.is_exhausted() {
		if !dashes.is_empty() {
			let _ = input.try_parse(|i| i.expect_comma());
		}
		dashes.push(values::length_with_dpi(input, true, dpi)?);
	}
	if dashes.is_empty() {
		return reject!("error.expected_dash_lengths");
	}
	Ok(Value::Dashes(dashes.into()))
}

/// Parses `none` or a bare `url()` reference.
fn url_or_none<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Value::Keyword(K::None));
	}
	values::url(input).map(|url| Value::Url(url.into()))
}

/// Parses `clip-path` including geometry boxes in either order.
fn clip_path<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	clip_path_with_dpi(input, 96.0)
}

pub fn clip_path_with_dpi<'i>(input: &mut Parser<'i>, dpi: f32) -> ResultAt<'i, Value> {
	use values::ClipPath;

	if let Ok(value) = input.try_parse(url_or_none) {
		return Ok(value);
	}
	let (reference, shape) = if let Ok(reference) = input.try_parse(clip_box) {
		let shape = if input.is_exhausted() {
			None
		} else {
			Some(clip_shape(input, dpi)?)
		};
		(reference, shape)
	} else {
		let shape = clip_shape(input, dpi)?;
		let reference = if input.is_exhausted() {
			Default::default()
		} else {
			clip_box(input)?
		};
		(reference, Some(shape))
	};
	Ok(Value::ClipPath(CssBox::new(ClipPath { reference, shape })))
}

fn clip_box<'i>(input: &mut Parser<'i>) -> ResultAt<'i, values::ClipBox> {
	use values::ClipBox as B;

	let name = input.expect_ident()?;
	let mut buf = [0u8; 64];
	Ok(match crate::ascii_lower(name, &mut buf) {
		Some("border-box") => B::Border,
		Some("padding-box") => B::Padding,
		Some("content-box") => B::Content,
		Some("margin-box") => B::Margin,
		Some("fill-box") => B::Fill,
		Some("stroke-box") => B::Stroke,
		Some("view-box") => B::View,
		_ => return reject!("error.invalid_clip_box"),
	})
}

fn clip_shape<'i>(input: &mut Parser<'i>, dpi: f32) -> ResultAt<'i, values::ClipShape> {
	use stencil_path::FillRule;
	use values::{ClipShape as S, ShapeRadius as R};

	fn radius<'i>(input: &mut Parser<'i>, dpi: f32) -> ResultAt<'i, R> {
		if input
			.try_parse(|i| i.expect_ident_matching("closest-side"))
			.is_ok()
		{
			Ok(R::ClosestSide)
		} else if input
			.try_parse(|i| i.expect_ident_matching("farthest-side"))
			.is_ok()
		{
			Ok(R::FarthestSide)
		} else {
			let length = values::length_with_dpi(input, false, dpi)?;
			if length.split().is_some_and(|(_, value)| value < 0.0) {
				return reject!("error.negative_radius");
			}
			Ok(R::Length(length))
		}
	}

	fn center<'i>(input: &mut Parser<'i>, dpi: f32) -> ResultAt<'i, Position> {
		if input.try_parse(|i| i.expect_ident_matching("at")).is_ok() {
			values::shape_position(input, dpi)
		} else {
			Ok(Position::center())
		}
	}

	fn rule<'i>(input: &mut Parser<'i>) -> ResultAt<'i, FillRule> {
		if let Ok(rule) = input.try_parse(|i| -> ResultAt<'i, FillRule> {
			let name = i.expect_ident()?;
			if name.eq_ignore_ascii_case("evenodd") {
				Ok(FillRule::EvenOdd)
			} else if name.eq_ignore_ascii_case("nonzero") {
				Ok(FillRule::NonZero)
			} else {
				reject!("error.invalid_clip_fill_rule")
			}
		}) {
			input.expect_comma()?;
			Ok(rule)
		} else {
			Ok(FillRule::NonZero)
		}
	}

	let name = input.expect_function()?.clone();
	let mut buf = [0u8; 64];
	let lower = crate::ascii_lower(&name, &mut buf);
	input.parse_nested_block(|i| {
		Ok(match lower {
			Some("inset") => {
				let [top, right, bottom, left] = sides(i, |i| values::length_with_dpi(i, false, dpi))?;
				let radii = if i.try_parse(|i| i.expect_ident_matching("round")).is_ok() {
					corner_radii(i, dpi)?
				} else {
					InsetRect::SQUARE
				};
				S::Inset(InsetRect { top, right, bottom, left, radii })
			},
			Some("circle") => {
				let r = i.try_parse(|i| radius(i, dpi)).unwrap_or(R::ClosestSide);
				S::Circle(r, center(i, dpi)?)
			},
			Some("ellipse") => {
				let (x, y) = if let Ok(x) = i.try_parse(|i| radius(i, dpi)) {
					(x, radius(i, dpi)?)
				} else {
					(R::ClosestSide, R::ClosestSide)
				};
				S::Ellipse(x, y, center(i, dpi)?)
			},
			Some("polygon") => {
				let rule = rule(i)?;
				let points = i.parse_comma_separated(|i| {
					Ok((
						values::length_with_dpi(i, false, dpi)?,
						values::length_with_dpi(i, false, dpi)?,
					))
				})?;
				S::Polygon(rule, points.into())
			},
			Some("path") => {
				let rule = rule(i)?;
				let data = i.expect_string()?;
				let Some(path) =
					stencil_path::PathData::parse(data).filter(|_| !data.trim().is_empty())
				else {
					return reject!("error.invalid_clip_path_data");
				};
				S::Path(rule, path)
			},
			_ => return reject!("error.unsupported_clip_shape", name = Text::Lowercase(name.clone())),
		})
	})
}

/// Parses `transform-origin` / `perspective-origin` (an optional z offset is
/// ignored).
fn origin<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let p = values::position(input)?;
	let _ = input.try_parse(|i| values::length(i, false));
	Ok(Value::Position(p))
}

/// Parses `will-change`.
fn will_change<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
		return Ok(Value::Keyword(K::Auto));
	}
	input
		.parse_comma_separated(|i| values::ident_lower(i).map(CssText::from))
		.map(|list| Value::Idents(list.into()))
}

/// Parses `scrollbar-color`.
fn scrollbar_color<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
		return Ok(Value::Keyword(K::Auto));
	}
	let thumb = values::color(input)?;
	let track = values::color(input)?;
	Ok(Value::Colors([thumb, track].into()))
}

/// Parses `list-style-type`.
fn list_style_type<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(s) = input.try_parse(|i| i.expect_string_cloned()) {
		return Ok(Value::Str(s.as_ref().into()));
	}
	kw(input, &[K::None, K::Disc, K::Circle, K::Square, K::Decimal])
}

/// Parses one `<image>` or `none` (`list-style-image`, `-stencil-rim`).
fn one_image<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	values::image(input).map(|i| Value::Images(shared_image(i)))
}

/// Parses one border-corner radius (`h [v]`).
fn radius<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let h = values::length(input, false)?;
	let v = input
		.try_parse(|i| values::length(i, false))
		.unwrap_or_else(|_| h.clone());
	Ok(Value::Radius(h, v))
}

/// Parses `-stencil-rim-width: hairline | <length>` (non-negative, no
/// percentages).
fn rim_width<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(k) = input.try_parse(|i| values::keyword(i, &[K::Hairline])) {
		return Ok(Value::Keyword(k));
	}
	let l = values::length(input, false)?;
	match l {
		Length::Percent(_) => {
			reject!("error.stencil_rim_width_cannot_be_a_percentage")
		},
		Length::Px(px) if px < 0.0 => {
			reject!("error.stencil_rim_width_cannot_be_negative")
		},
		l => Ok(Value::Length(l)),
	}
}

/// Parses `corner-shape: round | squircle | continuous |
/// superellipse(<number>)` (one shape for all four corners). The keywords stay
/// keywords; `superellipse(K)` is [`Value::Number`] `K` (exponent `2^K`).
fn corner_shape<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(k) = input.try_parse(|i| values::keyword(i, &[K::Round, K::Squircle, K::Continuous])) {
		return Ok(Value::Keyword(k));
	}
	input.expect_function_matching("superellipse")?;
	input.parse_nested_block(|i| values::number(i).map(Value::Number))
}

/// Parses `grid-column` / `grid-row`: `<grid-line> [ / <grid-line> ]?`.
fn grid_placement<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let start = grid_line(input)?;
	let end = if input.try_parse(|i| i.expect_delim('/')).is_ok() {
		grid_line(input)?
	} else {
		GridLine::Auto
	};
	Ok(Value::GridPlacement(start, end))
}

/// Parses one `<grid-line>`: `auto`, `span <integer>` or a line number.
fn grid_line<'i>(input: &mut Parser<'i>) -> ResultAt<'i, GridLine> {
	if input.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
		return Ok(GridLine::Auto);
	}
	if input.try_parse(|i| i.expect_ident_matching("span")).is_ok() {
		let n = values::integer(input)?;
		if let Ok(span) = u16::try_from(n) {
			return Ok(GridLine::Span(span));
		}
		return Err(CssError::custom(Cause::GridSpan(n)));
	}
	let n = values::integer(input)?;
	Ok(GridLine::Line(i16::try_from(n).unwrap_or(if n < 0 { i16::MIN } else { i16::MAX })))
}

/// Parses `grid-template-rows` / `-columns`.
fn grid_tracks<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Value::Keyword(K::None));
	}
	values::track_list(input).map(Value::GridTracks)
}

/// Parses `-stencil-hold`: the positive scale a finger held on the element
/// presses it to by the time its long press fires (stencil-ui's touch input
/// animates `scale` toward it); `auto` leaves the hold to an ancestor's,
/// `none` holds nothing here or above.
fn hold<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(k) = input.try_parse(|i| values::keyword(i, &[K::Auto, K::None])) {
		return Ok(Value::Keyword(k));
	}
	let n = values::number(input)?;
	if !n.is_finite() || n <= 0.0 {
		return reject!("error.stencil_hold_must_be_a_positive_number");
	}
	Ok(Value::Number(n))
}

/// Parses `touch-action`.
fn touch_action<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(k) = input.try_parse(|i| values::keyword(i, &[K::Auto, K::None, K::Manipulation])) {
		return Ok(Value::Keyword(k));
	}
	kw_set(input, K::None, &[K::PanX, K::PanY, K::PinchZoom])
}

/// Parses `scroll-snap-type` (`none | [x | y | block | inline | both]
/// [mandatory | proximity]?`) into `none` or `[axis, strictness]`
/// (strictness defaults to `proximity`).
fn scroll_snap_type<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input.try_parse(|i| values::keyword(i, &[K::None])).is_ok() {
		return Ok(Value::Keyword(K::None));
	}
	let axis = values::keyword(input, &[K::X, K::Y, K::Block, K::Inline, K::Both])?;
	let strictness = input
		.try_parse(|i| values::keyword(i, &[K::Mandatory, K::Proximity]))
		.unwrap_or(K::Proximity);
	Ok(Value::Keywords([axis, strictness].into()))
}

/// Parses `scroll-snap-align` (`[none | start | end | center]{1,2}`) into
/// `[block, inline]` (a single value applies to both axes).
fn scroll_snap_align<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	const SNAP: &[K] = &[K::None, K::Start, K::End, K::Center];
	let block = values::keyword(input, SNAP)?;
	let inline = input
		.try_parse(|i| values::keyword(i, SNAP))
		.unwrap_or(block);
	Ok(Value::Keywords([block, inline].into()))
}

/// Parses `color-scheme`.
fn color_scheme<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	kw_set(input, K::Normal, &[K::Light, K::Dark])
}

/// `text-box-trim` keywords.
const TEXT_BOX_TRIM: &[K] = &[K::None, K::TrimStart, K::TrimEnd, K::TrimBoth];

/// Parses `text-box-edge` (`auto | <text-edge>`, css-inline-3 §6.3), where
/// `<text-edge>` is `[text | cap | ex | ideographic | ideographic-ink]
/// [text | alphabetic | ideographic | ideographic-ink]?`: the over edge, then
/// the under edge. A lone over keyword gives the under edge the same keyword
/// when it names one (`text`, `ideographic`, `ideographic-ink`), else `text`.
/// Canonical as Chrome serializes it: one keyword when the under edge is the
/// one it implies (`cap` for `cap text`), else both.
fn text_box_edge<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input.try_parse(|i| values::keyword(i, &[K::Auto])).is_ok() {
		return Ok(Value::Keyword(K::Auto));
	}
	let over = values::keyword(input, &[K::Text, K::Cap, K::Ex, K::Ideographic, K::IdeographicInk])?;
	let implied = match over {
		K::Cap | K::Ex => K::Text,
		k => k,
	};
	let under = input
		.try_parse(|i| {
			values::keyword(i, &[K::Text, K::Alphabetic, K::Ideographic, K::IdeographicInk])
		})
		.unwrap_or(implied);
	Ok(if under == implied {
		Value::Keyword(over)
	} else {
		Value::Keywords([over, under].into())
	})
}

/// Parses `vertical-align`.
fn vertical_align<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	length_or(
		input,
		&[K::Baseline, K::Sub, K::Super, K::TextTop, K::TextBottom, K::Middle, K::Top, K::Bottom],
		false,
	)
}

/// Parses the grammar of one longhand (the whole value; the caller checks
/// exhaustion).
pub fn longhand<'i>(property: Property, input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	use Property as P;
	// Physical and logical counterparts have the same value grammar; this
	// lookup does not change the property stored on the declaration.
	match property.physical(K::HorizontalTb, K::Ltr) {
		P::Display => kw(input, DISPLAY),
		P::Position => kw(input, &[K::Static, K::Relative, K::Absolute, K::Fixed, K::Sticky]),
		P::Float => kw(input, &[K::None, K::Left, K::Right]),
		P::Clear => kw(input, &[K::None, K::Left, K::Right, K::Both]),
		P::Top | P::Right | P::Bottom | P::Left => length_or(input, &[K::Auto], false),
		P::Width | P::Height | P::MinWidth | P::MinHeight | P::FlexBasis => {
			length_or(input, &[K::Auto, K::MinContent, K::MaxContent, K::Content], false)
		},
		P::MaxWidth | P::MaxHeight => {
			length_or(input, &[K::None, K::MinContent, K::MaxContent], false)
		},
		P::MarginTop | P::MarginRight | P::MarginBottom | P::MarginLeft => {
			length_or(input, &[K::Auto], false)
		},
		P::PaddingTop | P::PaddingRight | P::PaddingBottom | P::PaddingLeft => {
			values::non_negative_length(input).map(Value::Length)
		},
		P::OutlineOffset => values::length(input, false).map(Value::Length),
		P::ScrollPaddingTop
		| P::ScrollPaddingRight
		| P::ScrollPaddingBottom
		| P::ScrollPaddingLeft => length_or(input, &[K::Auto], false),
		P::Cx | P::Cy | P::X | P::Y => values::length(input, false).map(Value::Length),
		P::R => values::non_negative_length(input).map(Value::Length),
		P::Rx | P::Ry => {
			if input.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
				Ok(Value::Keyword(K::Auto))
			} else {
				values::non_negative_length(input).map(Value::Length)
			}
		},
		P::D => crate::svg::path_value(input),
		P::BoxSizing => kw(input, &[K::ContentBox, K::BorderBox]),
		P::FlexDirection => kw(input, &[K::Row, K::RowReverse, K::Column, K::ColumnReverse]),
		P::FlexWrap => kw(input, &[K::Nowrap, K::Wrap, K::WrapReverse]),
		P::FlexGrow | P::FlexShrink | P::StrokeMiterlimit => non_negative(input),
		P::AlignItems | P::AlignSelf | P::JustifyItems | P::JustifySelf => kw(input, ALIGN),
		P::AlignContent | P::JustifyContent => content_alignment(input),
		P::RowGap | P::ColumnGap => length_or(input, &[K::Normal], false),
		P::GridTemplateColumns | P::GridTemplateRows => grid_tracks(input),
		P::GridAutoColumns | P::GridAutoRows => auto_tracks(input).map(Value::GridTracks),
		P::GridAutoFlow => grid_auto_flow(input),
		P::GridColumn | P::GridRow => grid_placement(input),
		P::Order => values::integer(input).map(Value::Integer),
		P::ZIndex => {
			if input.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
				return Ok(Value::Keyword(K::Auto));
			}
			values::integer(input).map(Value::Integer)
		},
		P::OverflowX | P::OverflowY => {
			kw(input, &[K::Visible, K::Hidden, K::Clip, K::Scroll, K::Auto])
		},
		P::Color
		| P::BackgroundColor
		| P::BorderTopColor
		| P::BorderRightColor
		| P::BorderBottomColor
		| P::BorderLeftColor
		| P::OutlineColor
		| P::TextDecorationColor
		| P::WebkitTextStrokeColor
		| P::StopColor
		| P::FloodColor
		| P::LightingColor => color_value(input),
		P::CaretColor | P::AccentColor => {
			if input.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
				return Ok(Value::Keyword(K::Auto));
			}
			color_value(input)
		},
		P::ColorScheme => color_scheme(input),
		P::BackgroundImage | P::MaskImage => {
			parse_comma_shared(input, values::image).map(Value::Images)
		},
		P::BackgroundPosition | P::MaskPosition => {
			parse_comma_shared(input, values::position).map(Value::Positions)
		},
		P::BackgroundSize | P::MaskSize => {
			parse_comma_shared(input, values::bg_size).map(Value::Sizes)
		},
		P::BackgroundRepeat | P::MaskRepeat => {
			parse_comma_shared(input, values::bg_repeat).map(Value::Repeats)
		},
		P::BackgroundOrigin | P::MaskOrigin => kw_list(input, BOXES),
		P::BackgroundClip => kw_list(input, BG_CLIP),
		P::MaskClip => kw_list(input, MASK_CLIP),
		P::MaskComposite => kw_list(input, COMPOSITE),
		P::MaskMode => kw_list(input, MASK_MODE),
		P::BorderTopWidth
		| P::BorderRightWidth
		| P::BorderBottomWidth
		| P::BorderLeftWidth
		| P::OutlineWidth => line_width(input).map(Value::Length),
		P::BorderTopStyle
		| P::BorderRightStyle
		| P::BorderBottomStyle
		| P::BorderLeftStyle
		| P::OutlineStyle => kw(input, LINE_STYLE),
		P::BorderTopLeftRadius
		| P::BorderTopRightRadius
		| P::BorderBottomRightRadius
		| P::BorderBottomLeftRadius => radius(input),
		P::CornerShape => corner_shape(input),
		P::StencilRimWidth => rim_width(input),
		P::BorderCollapse => kw(input, &[K::Collapse, K::Separate]),
		P::StencilTableShrink => kw(input, &[K::Auto, K::Widest]),
		P::StencilTableBreak | P::StencilTableFloor | P::StencilTableMeasure => {
			match input.try_parse(|i| values::keyword(i, &[K::None])) {
				Ok(k) => Ok(Value::Keyword(k)),
				Err(_) => values::non_negative_length(input).map(Value::Length),
			}
		},
		P::BoxShadow | P::TextShadow => {
			values::shadows(input, property == P::BoxShadow).map(|list| Value::Shadows(list.into()))
		},
		P::WebkitTextStrokeWidth => text_stroke_width(input).map(Value::Length),
		P::Opacity | P::StrokeOpacity | P::FillOpacity | P::StopOpacity | P::FloodOpacity => {
			alpha(input)
		},
		P::Transform => values::transforms(input).map(Value::Transforms),
		P::Translate => values::translate_property(input).map(Value::Transforms),
		P::Rotate => values::rotate_property(input).map(Value::Transforms),
		P::Scale => values::scale_property(input).map(Value::Transforms),
		P::TransformOrigin | P::PerspectiveOrigin => origin(input),
		P::TransformBox => {
			kw(input, &[K::ContentBox, K::BorderBox, K::FillBox, K::StrokeBox, K::ViewBox])
		},
		P::Perspective => values::perspective(input)
			.map(|depth| depth.map_or(Value::Keyword(K::None), Value::Length)),
		P::Filter | P::BackdropFilter => values::filters(input).map(Value::from),
		P::StencilCaretAnimation => crate::native::property(property, input),
		P::MixBlendMode => kw(input, BLEND),
		P::ClipPath => clip_path(input),
		P::Zoom => zoom(input),
		P::FontFamily => parse_comma_shared(input, values::font_family).map(Value::FontFamilies),
		P::FontSize => font_size(input),
		P::FontWeight => font_weight(input),
		P::FontStyle => font_style(input),
		P::FontStretch => font_stretch(input),
		P::FontVariantCaps => kw(input, &[K::Normal, K::SmallCaps]),
		P::FontVariantLigatures => font_variant_ligatures(input),
		P::FontVariationSettings => font_variation_settings(input),
		P::FontOpticalSizing => kw(input, &[K::Auto, K::None]),
		P::FontKerning => kw(input, &[K::Auto, K::Normal, K::None]),
		P::LineHeight => line_height(input),
		P::LetterSpacing | P::WordSpacing => length_or(input, &[K::Normal], false),
		P::TextAlign => {
			kw(input, &[K::Left, K::Right, K::Center, K::Justify, K::Start, K::End, K::MatchParent])
		},
		P::TextDecorationLine => kw_set(input, K::None, &[K::Underline, K::Overline, K::LineThrough]),
		P::TextDecorationStyle => kw(input, &[K::Solid, K::Double, K::Dotted, K::Dashed, K::Wavy]),
		P::TextOverflow => kw(input, &[K::Clip, K::Ellipsis]),
		P::TextDecorationSkipInk => kw(input, &[K::Auto, K::None]),
		P::StencilEllipsisAt => kw(input, &[K::End, K::Middle, K::Path]),
		P::FieldSizing => kw(input, &[K::Fixed, K::Content]),
		P::TextBoxTrim => kw(input, TEXT_BOX_TRIM),
		P::TextBoxEdge => text_box_edge(input),
		P::LineClamp => {
			if let Ok(k) = input.try_parse(|i| values::keyword(i, &[K::None])) {
				return Ok(Value::Keyword(k));
			}
			match values::integer(input)? {
				n if n >= 1 => Ok(Value::Integer(n)),
				_ => reject!("error.line_clamp_needs_a_positive_integer"),
			}
		},
		P::WhiteSpace => {
			kw(input, &[K::Normal, K::Nowrap, K::Pre, K::PreWrap, K::PreLine, K::BreakSpaces])
		},
		P::WordBreak => kw(input, &[K::Normal, K::BreakAll, K::KeepAll, K::BreakWord]),
		P::OverflowWrap => kw(input, &[K::Normal, K::BreakWord, K::Anywhere]),
		P::TextWrap => kw(input, &[K::Wrap, K::Nowrap, K::Balance, K::Pretty, K::Stable]),
		P::TextFit => text_fit(input),
		P::TextTransform => kw(input, &[K::None, K::Uppercase, K::Lowercase, K::Capitalize]),
		P::StencilHiddenText => kw(input, &[K::Normal, K::Mark, K::MarkAll]),
		P::Isolation => kw(input, &[K::Auto, K::Isolate]),
		P::Contain => contain(input),
		P::ContainerType => kw(input, &[K::Normal, K::Size, K::InlineSize]),
		P::ContainerName => container_names(input),
		P::ObjectFit => kw(input, &[K::Fill, K::Contain, K::Cover, K::None, K::ScaleDown]),
		P::ObjectPosition => values::position(input).map(Value::Position),
		P::ImageRendering => {
			kw(input, &[K::Auto, K::Smooth, K::HighQuality, K::Pixelated, K::CrispEdges])
		},
		P::AppRegion => kw(input, &[K::None, K::Drag, K::NoDrag]),
		P::ScrollBehavior => kw(input, &[K::Auto, K::Smooth]),
		P::ScrollSnapType => scroll_snap_type(input),
		P::ScrollSnapAlign => scroll_snap_align(input),
		P::ScrollSnapStop => kw(input, &[K::Normal, K::Always]),
		P::OverflowAnchor => kw(input, &[K::Auto, K::None]),
		P::ContentVisibility => kw(input, &[K::Visible, K::Auto, K::Hidden]),
		P::ContainIntrinsicWidth | P::ContainIntrinsicHeight => intrinsic(input),
		P::FontVariantNumeric => kw_set(input, K::Normal, NUMERIC),
		P::FontVariantEmoji => kw(input, &[K::Normal, K::Text, K::Emoji, K::Unicode]),
		P::WebkitFontSmoothing => {
			kw(input, &[K::Auto, K::None, K::Antialiased, K::SubpixelAntialiased])
		},
		P::StencilTextSnap => kw(input, &[K::None, K::Pixel]),
		P::StencilFontThicken => {
			if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
				return Ok(Value::Keyword(K::None));
			}
			let strength = values::integer(input)?;
			if (0..=255).contains(&strength) {
				Ok(Value::Integer(strength))
			} else {
				Err(CssError::custom(Cause::Thickening(strength)))
			}
		},
		P::TabSize => {
			if let Ok(n) = input.try_parse(|i| i.expect_number()) {
				return Ok(Value::Number(n));
			}
			values::length(input, false).map(Value::Length)
		},
		P::VerticalAlign => vertical_align(input),
		P::ListStyleType => list_style_type(input),
		P::ListStylePosition => kw(input, &[K::Inside, K::Outside]),
		P::ListStyleImage | P::StencilRim => one_image(input),
		P::Cursor => kw(input, CURSOR),
		P::PointerEvents => kw(input, POINTER_EVENTS),
		P::UserSelect => kw(input, &[K::Auto, K::None, K::Text, K::All, K::Contain]),
		P::Resize => kw(input, &[K::None, K::Both, K::Horizontal, K::Vertical, K::Block, K::Inline]),
		P::Visibility => kw(input, &[K::Visible, K::Hidden, K::Collapse]),
		P::TransitionProperty => transition_properties(input),
		P::TransitionDuration | P::TransitionDelay | P::AnimationDuration | P::AnimationDelay => {
			parse_comma_shared(input, values::time).map(Value::Times)
		},
		P::TransitionTimingFunction | P::AnimationTimingFunction => {
			parse_comma_shared(input, values::timing).map(Value::Timings)
		},
		P::AnimationName => parse_comma_shared(input, animation_name).map(Value::AnimationNames),
		P::AnimationIterationCount => {
			parse_comma_shared(input, iteration_count).map(Value::IterationCounts)
		},
		P::AnimationDirection => {
			kw_list(input, &[K::Normal, K::Reverse, K::Alternate, K::AlternateReverse])
		},
		P::AnimationFillMode => kw_list(input, &[K::None, K::Forwards, K::Backwards, K::Both]),
		P::AnimationPlayState => kw_list(input, &[K::Running, K::Paused]),
		P::AnimationTimeline => parse_comma_shared(input, timeline).map(Value::Timelines),
		P::AnimationRange => parse_comma_shared(input, animation_range).map(Value::Ranges),
		P::ScrollTimelineName => dashed_idents_or(input, &[K::None]),
		P::ScrollTimelineAxis => kw_list(input, &[K::Block, K::Inline, K::X, K::Y]),
		P::TimelineScope => dashed_idents_or(input, &[K::None, K::All]),
		P::WillChange => will_change(input),
		P::ScrollbarWidth => kw(input, &[K::Auto, K::Thin, K::None]),
		P::ScrollbarColor => scrollbar_color(input),
		P::OverscrollBehaviorX | P::OverscrollBehaviorY => kw(input, &[K::Auto, K::Contain, K::None]),
		P::TouchAction => touch_action(input),
		P::StencilHold => hold(input),
		P::StencilBackdropSense | P::StencilAim => kw(input, &[K::None, K::Auto]),
		P::StencilVibrancy => kw(input, &[K::None, K::Primary, K::Secondary, K::Tertiary]),
		P::Content => content(input),
		P::Stroke | P::Fill => paint(input),
		P::StrokeWidth | P::StrokeDashoffset => values::length(input, true).map(Value::Length),
		P::StrokeLinecap => kw(input, &[K::Butt, K::Round, K::Square]),
		P::StrokeLinejoin => kw(input, &[K::Miter, K::MiterClip, K::Round, K::Bevel]),
		P::StrokeDasharray => dasharray(input),
		P::FillRule | P::ClipRule => kw(input, &[K::Nonzero, K::Evenodd]),
		P::PaintOrder => kw_set(input, K::Normal, &[K::Fill, K::Stroke, K::Markers]),
		P::VectorEffect => kw(input, &[K::None, K::NonScalingStroke]),
		P::TextAnchor => kw(input, &[K::Start, K::Middle, K::End]),
		P::DominantBaseline => kw(input, &[
			K::Auto,
			K::TextBottom,
			K::Alphabetic,
			K::Ideographic,
			K::Middle,
			K::Central,
			K::Mathematical,
			K::Hanging,
			K::TextTop,
			K::TextBeforeEdge,
			K::TextAfterEdge,
		]),
		P::AlignmentBaseline => kw(input, &[
			K::Auto,
			K::Baseline,
			K::TextBottom,
			K::Alphabetic,
			K::Ideographic,
			K::Middle,
			K::Central,
			K::Mathematical,
			K::Hanging,
			K::TextTop,
			K::BeforeEdge,
			K::TextBeforeEdge,
			K::AfterEdge,
			K::TextAfterEdge,
		]),
		P::BaselineShift => length_or(input, &[K::Baseline, K::Sub, K::Super], true),
		P::MarkerStart | P::MarkerMid | P::MarkerEnd => url_or_none(input),
		P::MaskType => kw(input, &[K::Luminance, K::Alpha]),
		P::ShapeRendering => {
			kw(input, &[K::Auto, K::OptimizeSpeed, K::CrispEdges, K::GeometricPrecision])
		},
		P::TextRendering => {
			kw(input, &[K::Auto, K::OptimizeSpeed, K::OptimizeLegibility, K::GeometricPrecision])
		},
		P::ColorInterpolation | P::ColorInterpolationFilters => {
			kw(input, &[K::Auto, K::Srgb, K::LinearRgb])
		},
		P::WritingMode => kw(input, &[
			K::HorizontalTb,
			K::VerticalRl,
			K::VerticalLr,
			K::Lr,
			K::LrTb,
			K::Rl,
			K::RlTb,
			K::Tb,
			K::TbRl,
		]),
		P::TextOrientation => kw(input, &[K::Mixed, K::Upright, K::Sideways]),
		P::Direction => kw(input, &[K::Ltr, K::Rtl]),
		P::UnicodeBidi => kw(input, &[
			K::Normal,
			K::Embed,
			K::Isolate,
			K::BidiOverride,
			K::IsolateOverride,
			K::Plaintext,
		]),
		P::All => reject!("error.all_only_accepts_css_wide_keywords"),
		other => match other.syntax() {
			Some(syntax) => syntax.parse(input),
			None => reject!("error.is_not_a_longhand", detail = other.name()),
		},
	}
}

impl Property {
	/// How a bare number declares this longhand: CSS's unitless rule where CSS
	/// reads a number (`opacity`, `line-height`, `z-index`), CSS pixels where a
	/// unit is mandatory (the quirks reading), `None` where a number is invalid
	/// (times, keyword-only longhands, shorthands).
	#[must_use]
	pub fn number_value(self, n: f32) -> Option<Value> {
		Some(match self.physical(K::HorizontalTb, K::Ltr) {
			Self::Top
			| Self::Right
			| Self::Bottom
			| Self::Left
			| Self::Width
			| Self::Height
			| Self::MinWidth
			| Self::MinHeight
			| Self::MaxWidth
			| Self::MaxHeight
			| Self::FlexBasis
			| Self::MarginTop
			| Self::MarginRight
			| Self::MarginBottom
			| Self::MarginLeft
			| Self::PaddingTop
			| Self::PaddingRight
			| Self::PaddingBottom
			| Self::PaddingLeft
			| Self::OutlineOffset
			| Self::ScrollPaddingTop
			| Self::ScrollPaddingRight
			| Self::ScrollPaddingBottom
			| Self::ScrollPaddingLeft
			| Self::Cx
			| Self::Cy
			| Self::X
			| Self::Y
			| Self::RowGap
			| Self::ColumnGap
			| Self::BorderTopWidth
			| Self::BorderRightWidth
			| Self::BorderBottomWidth
			| Self::BorderLeftWidth
			| Self::OutlineWidth
			| Self::Perspective
			| Self::FontSize
			| Self::LetterSpacing
			| Self::WordSpacing
			| Self::StrokeWidth
			| Self::StrokeDashoffset
			| Self::BaselineShift
			| Self::VerticalAlign
			| Self::StencilRimWidth => Value::Length(Length::Px(n)),
			Self::R | Self::Rx | Self::Ry if n >= 0.0 => Value::Length(Length::Px(n)),
			Self::BorderTopLeftRadius
			| Self::BorderTopRightRadius
			| Self::BorderBottomRightRadius
			| Self::BorderBottomLeftRadius => Value::Radius(Length::Px(n), Length::Px(n)),
			Self::StrokeDasharray => Value::Dashes([Length::Px(n)].into()),
			Self::ZIndex | Self::Order | Self::LineClamp => {
				debug_assert!(n.fract() == 0.0, "{} takes an integer, got {n}", self.name());
				Value::Integer(n as i32)
			},
			// Clamped like the `<alpha-value>` grammar.
			Self::Opacity
			| Self::StrokeOpacity
			| Self::FillOpacity
			| Self::StopOpacity
			| Self::FloodOpacity => Value::Number(n.clamp(0.0, 1.0)),
			Self::FlexGrow
			| Self::FlexShrink
			| Self::StrokeMiterlimit
			| Self::Zoom
			| Self::LineHeight
			| Self::FontWeight
			| Self::TabSize
			| Self::CornerShape => Value::Number(n),
			_ => match self.syntax()? {
				Syntax::Number | Syntax::Angle => Value::Number(n),
				Syntax::Length | Syntax::LengthPercentage => Value::Length(Length::Px(n)),
				_ => return None,
			},
		})
	}

	/// Gives a typed value the form this longhand stores: numbers and integers
	/// through [`Self::number_value`], every other value unchanged (whether it
	/// fits the grammar is the caller's concern). `None` where a number is
	/// invalid.
	#[must_use]
	pub fn coerce(self, value: Value) -> Option<Value> {
		match value {
			Value::Number(n) => self.number_value(n),
			Value::Integer(_) if matches!(self, Self::ZIndex | Self::Order | Self::LineClamp) => {
				Some(value)
			},
			Value::Integer(i) => self.number_value(i as f32),
			other => Some(other),
		}
	}
}

/// Parses a longhand value including CSS-wide keywords, requiring full
/// consumption.
pub fn longhand_value<'i>(property: Property, input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input.starts_with_css_wide_hint()
		&& let Ok(w) = input.try_parse(|i| i.parse_entirely(css_wide))
	{
		return Ok(Value::Wide(w));
	}
	input.parse_entirely(|i| longhand(property, i))
}

// ---------------------------------------------------------------------------
// Shorthands
// ---------------------------------------------------------------------------

/// Parses 1–4 box-side values in CSS order (top, right, bottom, left).
fn sides<'i, T: Clone>(
	input: &mut Parser<'i>,
	mut one: impl FnMut(&mut Parser<'i>) -> ResultAt<'i, T>,
) -> ResultAt<'i, [T; 4]> {
	let first = one(input)?;
	let second = input.try_parse(&mut one).ok();
	let third = if second.is_some() {
		input.try_parse(&mut one).ok()
	} else {
		None
	};
	let fourth = if third.is_some() {
		input.try_parse(&mut one).ok()
	} else {
		None
	};
	let (a, b, c, d) = match (second, third, fourth) {
		(None, ..) => (first.clone(), first.clone(), first.clone(), first),
		(Some(r), None, _) => (first.clone(), r.clone(), first, r),
		(Some(r), Some(b), None) => (first, r.clone(), b, r),
		(Some(r), Some(b), Some(l)) => (first, r, b, l),
	};
	Ok([a, b, c, d])
}

/// Expands a four-sides shorthand using the longhand grammar of the first side.
fn four_sides<'i>(
	shorthand: Property,
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let longs = shorthand.longhands();
	let values = sides(input, |i| longhand(longs[0], i))?;
	for (&p, v) in longs.iter().zip(values) {
		emit(p, v);
	}
	Ok(())
}

/// Parses `width || style || color` for borders and outlines.
fn line<'i>(input: &mut Parser<'i>) -> ResultAt<'i, (Length, Value, Value)> {
	let mut width = None;
	let mut style = None;
	let mut color = None;
	loop {
		if width.is_none()
			&& let Ok(w) = input.try_parse(line_width)
		{
			width = Some(w);
			continue;
		}
		if style.is_none()
			&& let Ok(s) = input.try_parse(|i| kw(i, LINE_STYLE))
		{
			style = Some(s);
			continue;
		}
		if color.is_none()
			&& let Ok(c) = input.try_parse(color_value)
		{
			color = Some(c);
			continue;
		}
		break;
	}
	if width.is_none() && style.is_none() && color.is_none() {
		return reject!("error.expected_a_width_style_or_color");
	}
	Ok((
		width.unwrap_or(Length::Px(3.0)),
		style.unwrap_or(Value::Keyword(K::None)),
		color.unwrap_or(Value::Keyword(K::CurrentColor)),
	))
}

/// Parses `<border-radius>` syntax (`h{1,4} [/ v{1,4}]`) into `(h, v)` pairs in
/// corner order (top-left, top-right, bottom-right, bottom-left).
fn corner_radii<'i>(input: &mut Parser<'i>, dpi: f32) -> ResultAt<'i, [(Length, Length); 4]> {
	let non_negative = |i: &mut Parser<'i>| {
		let l = values::length_with_dpi(i, false, dpi)?;
		match l.split() {
			Some((_, v)) if v < 0.0 => reject!("error.negative_radius"),
			_ => Ok(l),
		}
	};
	let h = sides(input, non_negative)?;
	let v = if input.try_parse(|i| i.expect_delim('/')).is_ok() {
		sides(input, non_negative)?
	} else {
		h.clone()
	};
	let [h0, h1, h2, h3] = h;
	let [v0, v1, v2, v3] = v;
	Ok([(h0, v0), (h1, v1), (h2, v2), (h3, v3)])
}

/// Expands `border-radius` (`h{1,4} [/ v{1,4}]`).
fn border_radius<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let radii = corner_radii(input, 96.0)?;
	let corners = [
		Property::BorderTopLeftRadius,
		Property::BorderTopRightRadius,
		Property::BorderBottomRightRadius,
		Property::BorderBottomLeftRadius,
	];
	for (p, (h, v)) in corners.into_iter().zip(radii) {
		emit(p, Value::Radius(h, v));
	}
	Ok(())
}

/// Background or mask layer components.
struct Layer {
	/// Image.
	image:     Image,
	/// Position.
	position:  Position,
	/// Size.
	size:      BgSize,
	/// Repeat.
	repeat:    BgRepeat,
	/// Origin box.
	origin:    Option<K>,
	/// Clip box.
	clip:      Option<K>,
	/// Composite operator (masks).
	composite: K,
	/// Mask mode (masks).
	mode:      K,
	/// Final-layer color (backgrounds).
	color:     Option<Value>,
}

/// Parses one background (`mask == false`) or mask (`mask == true`) layer.
fn layer<'i>(input: &mut Parser<'i>, mask: bool) -> ResultAt<'i, Layer> {
	let mut image = None;
	let mut position = None;
	let mut size = None;
	let mut repeat = None;
	let mut boxes: [Option<K>; 2] = [None, None];
	let mut box_count = 0usize;
	let mut composite = None;
	let mut mode = None;
	let mut color = None;
	let mut attachment = false;
	let clip_boxes = if mask { MASK_CLIP } else { BG_CLIP };
	loop {
		if image.is_none()
			&& let Ok(i) = input.try_parse(values::image)
		{
			image = Some(i);
			continue;
		}
		if position.is_none()
			&& let Ok(p) = input.try_parse(values::position)
		{
			position = Some(p);
			if input.try_parse(|i| i.expect_delim('/')).is_ok() {
				size = Some(values::bg_size(input)?);
			}
			continue;
		}
		if repeat.is_none()
			&& let Ok(r) = input.try_parse(values::bg_repeat)
		{
			repeat = Some(r);
			continue;
		}
		if box_count < 2
			&& let Ok(b) = input.try_parse(|i| values::keyword(i, clip_boxes))
		{
			boxes[box_count] = Some(b);
			box_count += 1;
			continue;
		}
		if mask {
			if composite.is_none()
				&& let Ok(c) = input.try_parse(|i| values::keyword(i, COMPOSITE))
			{
				composite = Some(c);
				continue;
			}
			if mode.is_none()
				&& let Ok(m) = input.try_parse(|i| values::keyword(i, MASK_MODE))
			{
				mode = Some(m);
				continue;
			}
		} else {
			if !attachment && input.try_parse(attachment_keyword).is_ok() {
				attachment = true;
				continue;
			}
			if color.is_none()
				&& let Ok(c) = input.try_parse(color_value)
			{
				color = Some(c);
				continue;
			}
		}
		break;
	}
	if !input.is_exhausted() {
		let token = input.next()?.clone();
		return unexpected(token);
	}
	let (origin, clip) = match boxes {
		[None, _] => (None, None),
		[Some(b), None] => (Some(b), Some(b)),
		[Some(o), Some(c)] => (Some(o), Some(c)),
	};
	if origin == Some(K::Text) || origin == Some(K::NoClip) {
		return reject!("error.invalid_origin_box");
	}
	Ok(Layer {
		image: image.unwrap_or(Image::None),
		position: position.unwrap_or(Position { x: Length::Percent(0.0), y: Length::Percent(0.0) }),
		size: size.unwrap_or(BgSize::Explicit(None, None)),
		repeat: repeat.unwrap_or(BgRepeat { x: RepeatStyle::Repeat, y: RepeatStyle::Repeat }),
		origin,
		clip,
		composite: composite.unwrap_or(K::Add),
		mode: mode.unwrap_or(K::MatchSource),
		color,
	})
}

/// Parses a `background-attachment` keyword (accepted and dropped).
fn attachment_keyword<'i>(input: &mut Parser<'i>) -> ResultAt<'i, ()> {
	let name = input.expect_ident_cloned()?;
	let mut buf = [0u8; 64];
	if matches!(crate::ascii_lower(&name, &mut buf), Some("scroll" | "fixed" | "local")) {
		Ok(())
	} else {
		reject!("error.unexpected_in_background", name = Text::Lowercase(name))
	}
}

/// Expands `background` or `mask` layers.
fn layers<'i>(
	input: &mut Parser<'i>,
	mask: bool,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let mut layers = parse_comma_small::<Layer, 2>(input, |i| layer(i, mask))?;
	let default_origin = if mask { K::BorderBox } else { K::PaddingBox };
	if layers.len() == 1 {
		let l = layers.pop().expect("single layer");
		let images = shared_image(l.image);
		let positions = shared_position(l.position);
		let sizes = shared_size(l.size);
		let repeats = shared_repeat(l.repeat);
		let origins = shared_keyword(l.origin.unwrap_or(default_origin));
		let clips = shared_keyword(l.clip.unwrap_or(K::BorderBox));
		if mask {
			emit(Property::MaskImage, Value::Images(images));
			emit(Property::MaskPosition, Value::Positions(positions));
			emit(Property::MaskSize, Value::Sizes(sizes));
			emit(Property::MaskRepeat, Value::Repeats(repeats));
			emit(Property::MaskOrigin, Value::Keywords(origins));
			emit(Property::MaskClip, Value::Keywords(clips));
			emit(Property::MaskComposite, Value::Keywords(shared_keyword(l.composite)));
			emit(Property::MaskMode, Value::Keywords(shared_keyword(l.mode)));
		} else {
			emit(Property::BackgroundColor, l.color.unwrap_or(Value::Color(Rgba::TRANSPARENT)));
			emit(Property::BackgroundImage, Value::Images(images));
			emit(Property::BackgroundPosition, Value::Positions(positions));
			emit(Property::BackgroundSize, Value::Sizes(sizes));
			emit(Property::BackgroundRepeat, Value::Repeats(repeats));
			emit(Property::BackgroundOrigin, Value::Keywords(origins));
			emit(Property::BackgroundClip, Value::Keywords(clips));
		}
		return Ok(());
	}
	let last = layers.len() - 1;
	if layers.iter().take(last).any(|l| l.color.is_some()) {
		return reject!("error.only_the_final_background_layer_may_have_a");
	}
	// Stream each column from `layers` via slice iterators (`TrustedLen`),
	// allocating each output `Arc<[T]>` directly without intermediate `Vec`s.
	let images = CssShared::from(Arc::from_iter(
		layers
			.iter_mut()
			.map(|l| std::mem::replace(&mut l.image, Image::None)),
	));
	let positions = CssShared::from(Arc::from_iter(layers.iter_mut().map(|l| {
		std::mem::replace(&mut l.position, Position { x: Length::Px(0.0), y: Length::Px(0.0) })
	})));
	let sizes = CssShared::from(Arc::from_iter(
		layers
			.iter_mut()
			.map(|l| std::mem::replace(&mut l.size, BgSize::Cover)),
	));
	let repeats = CssShared::from(Arc::from_iter(layers.iter().map(|l| l.repeat)));
	let origins =
		CssShared::from(Arc::from_iter(layers.iter().map(|l| l.origin.unwrap_or(default_origin))));
	let clips =
		CssShared::from(Arc::from_iter(layers.iter().map(|l| l.clip.unwrap_or(K::BorderBox))));
	if mask {
		let composites = CssShared::from(Arc::from_iter(layers.iter().map(|l| l.composite)));
		let modes = CssShared::from(Arc::from_iter(layers.iter().map(|l| l.mode)));
		emit(Property::MaskImage, Value::Images(images));
		emit(Property::MaskPosition, Value::Positions(positions));
		emit(Property::MaskSize, Value::Sizes(sizes));
		emit(Property::MaskRepeat, Value::Repeats(repeats));
		emit(Property::MaskOrigin, Value::Keywords(origins));
		emit(Property::MaskClip, Value::Keywords(clips));
		emit(Property::MaskComposite, Value::Keywords(composites));
		emit(Property::MaskMode, Value::Keywords(modes));
	} else {
		let color = layers
			.last_mut()
			.and_then(|l| l.color.take())
			.unwrap_or(Value::Color(Rgba::TRANSPARENT));
		emit(Property::BackgroundColor, color);
		emit(Property::BackgroundImage, Value::Images(images));
		emit(Property::BackgroundPosition, Value::Positions(positions));
		emit(Property::BackgroundSize, Value::Sizes(sizes));
		emit(Property::BackgroundRepeat, Value::Repeats(repeats));
		emit(Property::BackgroundOrigin, Value::Keywords(origins));
		emit(Property::BackgroundClip, Value::Keywords(clips));
	}
	Ok(())
}

/// Adds an explicit ligature operand. A group can only occur once.
fn ligature_operand<'i>(ligatures: &mut Ligatures, name: &str) -> ResultAt<'i, bool> {
	let Some((keyword, selection)) = Ligatures::matching_keyword(name) else {
		return Ok(false);
	};
	let combined = ligatures.with_defaults(selection);
	if combined == *ligatures {
		return reject!("error.duplicate", detail = keyword.name());
	}
	*ligatures = combined;
	Ok(true)
}

/// Parses `font-variant-ligatures`.
fn font_variant_ligatures<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if let Ok(value) = input.try_parse(|i| kw(i, &[K::Normal, K::None])) {
		return Ok(value);
	}
	let mut ligatures = Ligatures::default();
	if input.is_exhausted() {
		return reject!("error.expected_a_keyword");
	}
	while !input.is_exhausted() {
		let name = input.expect_ident()?;
		if !ligature_operand(&mut ligatures, name)? {
			return reject!("error.unexpected_keyword", name = Text::Lowercase(name.clone()));
		}
	}
	Ok(Value::FontLigatures(ligatures))
}

/// Expands the supported ligature, caps, numeric and emoji variants.
fn font_variant<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let mut caps = K::Normal;
	let mut emoji = K::Normal;
	let mut numeric = SmallVec::<[K; 4]>::new();
	let ligatures = if let Ok(value) = input.try_parse(|i| kw(i, &[K::Normal, K::None])) {
		value
	} else {
		let mut ligatures = Ligatures::default();
		if input.is_exhausted() {
			return reject!("error.expected_a_keyword");
		}
		while !input.is_exhausted() {
			let name = input.expect_ident()?;
			if ligature_operand(&mut ligatures, name)? {
				continue;
			}
			if name.eq_ignore_ascii_case(K::SmallCaps.name()) {
				if caps != K::Normal {
					return reject!("error.duplicate", detail = K::SmallCaps.name());
				}
				caps = K::SmallCaps;
			} else if let Some(k) = values::matching_keyword(name, NUMERIC) {
				if numeric.contains(&k) {
					return reject!("error.duplicate", detail = k.name());
				}
				numeric.push(k);
			} else if let Some(k) = values::matching_keyword(name, &[K::Text, K::Emoji, K::Unicode]) {
				if emoji != K::Normal {
					return reject!("error.duplicate", detail = k.name());
				}
				emoji = k;
			} else {
				return reject!("error.unexpected_keyword", name = Text::Lowercase(name.clone()));
			}
		}
		if ligatures == Ligatures::default() {
			Value::Keyword(K::Normal)
		} else {
			Value::FontLigatures(ligatures)
		}
	};
	let numeric = if numeric.is_empty() {
		Value::Keyword(K::Normal)
	} else {
		Value::Keywords(CssShared::from(Arc::from_iter(numeric.iter().copied())))
	};
	emit(Property::FontVariantLigatures, ligatures);
	emit(Property::FontVariantCaps, Value::Keyword(caps));
	emit(Property::FontVariantNumeric, numeric);
	emit(Property::FontVariantEmoji, Value::Keyword(emoji));
	Ok(())
}

/// Expands `font` (`[style || variant || weight || stretch] size[/line-height]
/// family`).
fn font<'i>(input: &mut Parser<'i>, emit: &mut impl FnMut(Property, Value)) -> ResultAt<'i, ()> {
	let mut style = None;
	let mut weight = None;
	let mut caps = None;
	let mut stretch = None;
	for _ in 0..4 {
		if input
			.try_parse(|i| i.expect_ident_matching("normal"))
			.is_ok()
		{
			continue;
		}
		if style.is_none()
			&& let Ok(s) = input.try_parse(font_style)
		{
			style = Some(s);
			continue;
		}
		if caps.is_none()
			&& let Ok(c) = input.try_parse(|i| kw(i, &[K::SmallCaps]))
		{
			caps = Some(c);
			continue;
		}
		// Percentages here are font sizes, not legacy stretch keywords.
		if stretch.is_none()
			&& let Ok(width) = input.try_parse(|i| kw(i, FONT_WIDTHS))
		{
			stretch = Some(width);
			continue;
		}
		if weight.is_none()
			&& let Ok(w) = input.try_parse(font_weight)
		{
			weight = Some(w);
			continue;
		}
		break;
	}
	let size = font_size(input)?;
	let line_height = if input.try_parse(|i| i.expect_delim('/')).is_ok() {
		line_height(input)?
	} else {
		Value::Keyword(K::Normal)
	};
	let families = parse_comma_shared(input, values::font_family).map(Value::FontFamilies)?;
	emit(Property::FontStyle, style.unwrap_or(Value::Keyword(K::Normal)));
	emit(Property::FontVariantLigatures, Value::Keyword(K::Normal));
	emit(Property::FontVariantCaps, caps.unwrap_or(Value::Keyword(K::Normal)));
	emit(Property::FontVariantNumeric, Value::Keyword(K::Normal));
	emit(Property::FontVariantEmoji, Value::Keyword(K::Normal));
	emit(Property::FontStretch, stretch.unwrap_or(Value::Keyword(K::Normal)));
	emit(Property::FontVariationSettings, Value::Keyword(K::Normal));
	emit(Property::FontOpticalSizing, Value::Keyword(K::Auto));
	emit(Property::FontKerning, Value::Keyword(K::Auto));
	emit(Property::FontWeight, weight.unwrap_or(Value::Number(400.0)));
	emit(Property::FontSize, size);
	emit(Property::LineHeight, line_height);
	emit(Property::FontFamily, families);
	Ok(())
}

/// Expands `flex`.
fn flex<'i>(input: &mut Parser<'i>, emit: &mut impl FnMut(Property, Value)) -> ResultAt<'i, ()> {
	let mut out = |g: f32, s: f32, b: Value| {
		emit(Property::FlexGrow, Value::Number(g));
		emit(Property::FlexShrink, Value::Number(s));
		emit(Property::FlexBasis, b);
	};
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		out(0.0, 0.0, Value::Keyword(K::Auto));
		return Ok(());
	}
	if input.try_parse(|i| i.expect_ident_matching("auto")).is_ok() {
		out(1.0, 1.0, Value::Keyword(K::Auto));
		return Ok(());
	}
	let mut grow = None;
	let mut shrink = None;
	let mut basis = None;
	loop {
		if grow.is_none()
			&& let Ok(g) = input.try_parse(|i| i.expect_number())
		{
			grow = Some(g);
			shrink = input.try_parse(|i| i.expect_number()).ok();
			continue;
		}
		if basis.is_none()
			&& let Ok(b) = input.try_parse(|i| length_or(i, &[K::Auto, K::Content], false))
		{
			basis = Some(b);
			continue;
		}
		break;
	}
	if grow.is_none() && basis.is_none() {
		return reject!("error.expected_flex_factors_or_a_basis");
	}
	out(
		grow.unwrap_or(1.0),
		shrink.unwrap_or(1.0),
		basis.unwrap_or(Value::Length(Length::Percent(0.0))),
	);
	Ok(())
}

/// Expands a two-value `a [b]` shorthand where `b` defaults to `a`.
fn pair<'i>(
	shorthand: Property,
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let longs = shorthand.longhands();
	let a = longhand(longs[0], input)?;
	let b = if input.is_exhausted() {
		a.clone()
	} else {
		longhand(longs[1], input)?
	};
	emit(longs[0], a);
	emit(longs[1], b);
	Ok(())
}

/// Parses one `contain-intrinsic-width`/`-height` value: `none`, a
/// non-negative `<length>`, or `auto` before either (the size last laid out,
/// else that value: [`Value::Remembered`]).
fn intrinsic<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let auto = input.try_parse(|i| values::keyword(i, &[K::Auto])).is_ok();
	let length = if input.try_parse(|i| values::keyword(i, &[K::None])).is_ok() {
		None
	} else {
		let l = values::length(input, false)?;
		let negative = l.split().is_some_and(|(_, magnitude)| magnitude < 0.0);
		if negative || matches!(l, Length::Percent(_)) {
			return reject!("error.expected_a_non_negative_length_or_none");
		}
		Some(l)
	};
	Ok(match (auto, length) {
		(true, length) => Value::Remembered(length),
		(false, Some(l)) => Value::Length(l),
		(false, None) => Value::Keyword(K::None),
	})
}

/// Expands `contain-intrinsic-size`: one value for both axes, or the width
/// then the height.
fn intrinsic_pair<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let width = intrinsic(input)?;
	let height = if input.is_exhausted() {
		width.clone()
	} else {
		intrinsic(input)?
	};
	emit(Property::ContainIntrinsicWidth, width);
	emit(Property::ContainIntrinsicHeight, height);
	Ok(())
}

/// Expands `flex-flow`.
fn flex_flow<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let mut direction = None;
	let mut wrap = None;
	for _ in 0..2 {
		if direction.is_none()
			&& let Ok(d) = input.try_parse(|i| longhand(Property::FlexDirection, i))
		{
			direction = Some(d);
			continue;
		}
		if wrap.is_none()
			&& let Ok(w) = input.try_parse(|i| longhand(Property::FlexWrap, i))
		{
			wrap = Some(w);
			continue;
		}
		break;
	}
	if direction.is_none() && wrap.is_none() {
		return reject!("error.expected_a_flex_direction_or_wrap");
	}
	emit(Property::FlexDirection, direction.unwrap_or(Value::Keyword(K::Row)));
	emit(Property::FlexWrap, wrap.unwrap_or(Value::Keyword(K::Nowrap)));
	Ok(())
}

/// One parsed `transition` item.
struct TransitionItem {
	/// Target property.
	property: TransitionTarget,
	/// Duration in seconds.
	duration: f32,
	/// Easing.
	timing:   crate::TimingFunction,
	/// Delay in seconds.
	delay:    f32,
}

/// Parses one `transition` item.
fn transition_item<'i>(input: &mut Parser<'i>) -> ResultAt<'i, TransitionItem> {
	let mut property = None;
	let mut duration = None;
	let mut delay = None;
	let mut timing = None;
	while !input.is_exhausted() {
		if let Ok(t) = input.try_parse(values::time) {
			if duration.is_none() {
				duration = Some(t);
			} else if delay.is_none() {
				delay = Some(t);
			} else {
				return reject!("error.too_many_times_in_transition");
			}
			continue;
		}
		if timing.is_none()
			&& let Ok(t) = input.try_parse(values::timing)
		{
			timing = Some(t);
			continue;
		}
		if property.is_none() {
			property = Some(transition_target(input)?);
			continue;
		}
		let token = input.next()?.clone();
		return unexpected(token);
	}
	Ok(TransitionItem {
		property: property.unwrap_or(TransitionTarget::All),
		duration: duration.unwrap_or(0.0),
		timing:   timing.unwrap_or(TimingFunction::EASE),
		delay:    delay.unwrap_or(0.0),
	})
}

/// Expands `transition`.
fn transition<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let mut items = parse_comma_small::<TransitionItem, 4>(input, transition_item)?;
	if items.len() == 1 {
		let item = items.pop().expect("single transition item");
		emit(
			Property::TransitionProperty,
			Value::TransitionProperties(shared_transition_target(item.property)),
		);
		emit(Property::TransitionDuration, Value::Times(shared_time(item.duration)));
		emit(Property::TransitionTimingFunction, Value::Timings(shared_timing(item.timing)));
		emit(Property::TransitionDelay, Value::Times(shared_time(item.delay)));
		return Ok(());
	}
	emit(
		Property::TransitionProperty,
		Value::TransitionProperties(CssShared::from(Arc::from_iter(
			items
				.iter_mut()
				.map(|item| std::mem::replace(&mut item.property, TransitionTarget::None)),
		))),
	);
	emit(
		Property::TransitionDuration,
		Value::Times(CssShared::from(Arc::from_iter(items.iter().map(|item| item.duration)))),
	);
	emit(
		Property::TransitionTimingFunction,
		Value::Timings(CssShared::from(Arc::from_iter(items.iter().map(|item| item.timing)))),
	);
	emit(
		Property::TransitionDelay,
		Value::Times(CssShared::from(Arc::from_iter(items.iter().map(|item| item.delay)))),
	);
	Ok(())
}

/// One parsed `animation` item.
#[derive(Default)]
struct AnimationItem {
	/// Name (`None` with `has_name` is an explicit `none`).
	name:      Option<CssText>,
	/// Whether a name (possibly `none`) was given.
	has_name:  bool,
	/// Duration in seconds.
	duration:  Option<f32>,
	/// Easing.
	timing:    Option<crate::TimingFunction>,
	/// Delay in seconds.
	delay:     Option<f32>,
	/// Iteration count.
	count:     Option<f32>,
	/// Direction keyword.
	direction: Option<K>,
	/// Fill mode keyword.
	fill:      Option<K>,
	/// Play state keyword.
	state:     Option<K>,
}

/// Parses one `animation` item.
fn animation_item<'i>(input: &mut Parser<'i>) -> ResultAt<'i, AnimationItem> {
	let mut item = AnimationItem::default();
	while !input.is_exhausted() {
		if let Ok(t) = input.try_parse(values::time) {
			if item.duration.is_none() {
				item.duration = Some(t);
			} else if item.delay.is_none() {
				item.delay = Some(t);
			} else {
				return reject!("error.too_many_times_in_animation");
			}
			continue;
		}
		if item.timing.is_none()
			&& let Ok(t) = input.try_parse(values::timing)
		{
			item.timing = Some(t);
			continue;
		}
		if item.count.is_none()
			&& let Ok(c) = input.try_parse(iteration_count)
		{
			item.count = Some(c);
			continue;
		}
		let token = input.next()?.clone();
		let ident = match &token {
			Token::Ident(n) => n,
			Token::QuotedString(s) if !item.has_name => {
				item.name = Some(s.as_ref().into());
				item.has_name = true;
				continue;
			},
			_ => return unexpected(token),
		};
		let keyword = K::from_name(ident);
		match keyword {
			Some(K::None) if !item.has_name => item.has_name = true,
			Some(K::None) if item.fill.is_none() => item.fill = Some(K::None),
			Some(k @ (K::Normal | K::Reverse | K::Alternate | K::AlternateReverse))
				if item.direction.is_none() =>
			{
				item.direction = Some(k);
			},
			Some(k @ (K::Forwards | K::Backwards | K::Both)) if item.fill.is_none() => {
				item.fill = Some(k);
			},
			Some(k @ (K::Running | K::Paused)) if item.state.is_none() => item.state = Some(k),
			_ if !item.has_name => {
				item.has_name = true;
				if let Token::Ident(n) = token {
					item.name = Some(n.as_ref().into());
				}
			},
			_ => {
				let Token::Ident(n) = token else {
					unreachable!()
				};
				return reject!("error.unexpected_in_animation", name = Text::Lowercase(n));
			},
		}
	}
	Ok(item)
}

/// Expands `animation`.
fn animation<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let mut items = parse_comma_small::<AnimationItem, 2>(input, animation_item)?;
	if items.len() == 1 {
		let item = items.pop().expect("single animation item");
		let names = match item.name {
			None => CssShared::Static(DEFAULT_ANIMATION_NONE),
			Some(name) => CssShared::from(Arc::from([Some(name)])),
		};
		let count = item.count.unwrap_or(1.0);
		let counts = if count.to_bits() == 1.0_f32.to_bits() {
			CssShared::Static(DEFAULT_ONE_COUNTS)
		} else {
			CssShared::from(Arc::from([count]))
		};
		emit(Property::AnimationName, Value::AnimationNames(names));
		emit(Property::AnimationDuration, Value::Times(shared_time(item.duration.unwrap_or(0.0))));
		emit(
			Property::AnimationTimingFunction,
			Value::Timings(shared_timing(item.timing.unwrap_or(TimingFunction::EASE))),
		);
		emit(Property::AnimationDelay, Value::Times(shared_time(item.delay.unwrap_or(0.0))));
		emit(Property::AnimationIterationCount, Value::IterationCounts(counts));
		emit(
			Property::AnimationDirection,
			Value::Keywords(shared_keyword(item.direction.unwrap_or(K::Normal))),
		);
		emit(
			Property::AnimationFillMode,
			Value::Keywords(shared_keyword(item.fill.unwrap_or(K::None))),
		);
		emit(
			Property::AnimationPlayState,
			Value::Keywords(shared_keyword(item.state.unwrap_or(K::Running))),
		);
		return Ok(());
	}
	emit(
		Property::AnimationName,
		Value::AnimationNames(CssShared::from(Arc::from_iter(
			items.iter_mut().map(|item| item.name.take()),
		))),
	);
	emit(
		Property::AnimationDuration,
		Value::Times(CssShared::from(Arc::from_iter(
			items.iter().map(|item| item.duration.unwrap_or(0.0)),
		))),
	);
	emit(
		Property::AnimationTimingFunction,
		Value::Timings(CssShared::from(Arc::from_iter(
			items
				.iter()
				.map(|item| item.timing.unwrap_or(TimingFunction::EASE)),
		))),
	);
	emit(
		Property::AnimationDelay,
		Value::Times(CssShared::from(Arc::from_iter(
			items.iter().map(|item| item.delay.unwrap_or(0.0)),
		))),
	);
	emit(
		Property::AnimationIterationCount,
		Value::IterationCounts(CssShared::from(Arc::from_iter(
			items.iter().map(|item| item.count.unwrap_or(1.0)),
		))),
	);
	emit(
		Property::AnimationDirection,
		Value::Keywords(CssShared::from(Arc::from_iter(
			items.iter().map(|item| item.direction.unwrap_or(K::Normal)),
		))),
	);
	emit(
		Property::AnimationFillMode,
		Value::Keywords(CssShared::from(Arc::from_iter(
			items.iter().map(|item| item.fill.unwrap_or(K::None)),
		))),
	);
	emit(
		Property::AnimationPlayState,
		Value::Keywords(CssShared::from(Arc::from_iter(
			items.iter().map(|item| item.state.unwrap_or(K::Running)),
		))),
	);
	Ok(())
}

/// Expands `text-decoration` (`line || style || color`).
fn text_decoration<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let mut line = None;
	let mut style = None;
	let mut color = None;
	loop {
		if line.is_none()
			&& let Ok(l) = input.try_parse(|i| longhand(Property::TextDecorationLine, i))
		{
			line = Some(l);
			continue;
		}
		if style.is_none()
			&& let Ok(s) = input.try_parse(|i| longhand(Property::TextDecorationStyle, i))
		{
			style = Some(s);
			continue;
		}
		if color.is_none()
			&& let Ok(c) = input.try_parse(color_value)
		{
			color = Some(c);
			continue;
		}
		break;
	}
	if line.is_none() && style.is_none() && color.is_none() {
		return reject!("error.expected_a_text_decoration");
	}
	emit(Property::TextDecorationLine, line.unwrap_or(Value::Keyword(K::None)));
	emit(Property::TextDecorationStyle, style.unwrap_or(Value::Keyword(K::Solid)));
	emit(Property::TextDecorationColor, color.unwrap_or(Value::Keyword(K::CurrentColor)));
	Ok(())
}

/// Expands `list-style` (`type || position || image`; a lone `none` sets type
/// and image).
fn list_style<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let mut nones = 0;
	let mut ty = None;
	let mut position = None;
	let mut image = None;
	while !input.is_exhausted() {
		if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
			nones += 1;
			continue;
		}
		if position.is_none()
			&& let Ok(p) = input.try_parse(|i| kw(i, &[K::Inside, K::Outside]))
		{
			position = Some(p);
			continue;
		}
		if image.is_none()
			&& let Ok(i) = input.try_parse(values::image)
		{
			image = Some(Value::Images(shared_image(i)));
			continue;
		}
		if ty.is_none() {
			ty = Some(list_style_type(input)?);
			continue;
		}
		let token = input.next()?.clone();
		return unexpected(token);
	}
	let ty = ty.unwrap_or(Value::Keyword(if nones > 0 { K::None } else { K::Disc }));
	emit(Property::ListStyleType, ty);
	emit(Property::ListStylePosition, position.unwrap_or(Value::Keyword(K::Outside)));
	emit(
		Property::ListStyleImage,
		image.unwrap_or(Value::Images(CssShared::Static(DEFAULT_IMAGES))),
	);
	Ok(())
}

/// Expands `text-box` (`normal | <'text-box-trim'> || <'text-box-edge'>`,
/// css-inline-3 §6.1): `normal` is `none auto`; an edge alone trims both
/// sides, a trim alone keeps the edge `auto`.
fn text_box<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	if input
		.try_parse(|i| i.expect_ident_matching("normal"))
		.is_ok()
	{
		emit(Property::TextBoxTrim, Value::Keyword(K::None));
		emit(Property::TextBoxEdge, Value::Keyword(K::Auto));
		return Ok(());
	}
	let (mut trim, mut edge) = (None, None);
	while !input.is_exhausted() {
		if trim.is_none()
			&& let Ok(t) = input.try_parse(|i| kw(i, TEXT_BOX_TRIM))
		{
			trim = Some(t);
			continue;
		}
		if edge.is_none()
			&& let Ok(e) = input.try_parse(text_box_edge)
		{
			edge = Some(e);
			continue;
		}
		let token = input.next()?.clone();
		return unexpected(token);
	}
	if trim.is_none() && edge.is_none() {
		return reject!("error.expected_a_keyword");
	}
	emit(Property::TextBoxTrim, trim.unwrap_or(Value::Keyword(K::TrimBoth)));
	emit(Property::TextBoxEdge, edge.unwrap_or(Value::Keyword(K::Auto)));
	Ok(())
}

/// Expands `grid-template` (`none` or `rows / columns`).
fn grid_template<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		emit(Property::GridTemplateRows, Value::Keyword(K::None));
		emit(Property::GridTemplateColumns, Value::Keyword(K::None));
		return Ok(());
	}
	let rows = values::track_list(input).map(Value::GridTracks)?;
	input.expect_delim('/')?;
	let columns = grid_tracks(input)?;
	emit(Property::GridTemplateRows, rows);
	emit(Property::GridTemplateColumns, columns);
	Ok(())
}

/// Parses `<track-size>+` (`grid-auto-rows` / `-columns`), stopping before a
/// `/` (the `grid` shorthand's separator).
fn auto_tracks<'i>(input: &mut Parser<'i>) -> ResultAt<'i, TrackList> {
	let mut tracks = vec![values::track_size(input)?];
	loop {
		let state = input.state();
		let at_end = matches!(input.next(), Err(_) | Ok(Token::Delim('/')));
		input.reset(&state);
		if at_end {
			return Ok(tracks.into());
		}
		tracks.push(values::track_size(input)?);
	}
}

/// Parses `grid-auto-flow` (`[row | column] || dense`) into its canonical
/// form, as Chrome serializes it: `row`, `column`, `dense` (row dense) or
/// `[column, dense]`.
fn grid_auto_flow<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	let (mut direction, mut dense) = (None, false);
	loop {
		let found = input.try_parse(|i| {
			let k = values::keyword(i, &[K::Row, K::Column, K::Dense])?;
			match k {
				K::Dense if !dense => Ok(k),
				K::Row | K::Column if direction.is_none() => Ok(k),
				_ => reject!("error.grid_auto_flow_repeats_a_keyword"),
			}
		});
		match found {
			Ok(K::Dense) => dense = true,
			Ok(k) => direction = Some(k),
			Err(_) => break,
		}
	}
	Ok(match (direction, dense) {
		(None, false) => return reject!("error.expected_row_column_or_dense"),
		(Some(k), false) => Value::Keyword(k),
		(None | Some(K::Row), true) => Value::Keyword(K::Dense),
		(Some(k), true) => Value::Keywords([k, K::Dense].into()),
	})
}

/// Parses the `grid` shorthand's `auto-flow && dense?`; returns whether it
/// was dense.
fn auto_flow_keyword<'i>(input: &mut Parser<'i>) -> ResultAt<'i, bool> {
	let (mut flow, mut dense) = (false, false);
	loop {
		let found = input.try_parse(|i| -> ResultAt<'i, bool> {
			let name = i.expect_ident()?;
			if !flow && name.eq_ignore_ascii_case("auto-flow") {
				Ok(true)
			} else if !dense && name.eq_ignore_ascii_case("dense") {
				Ok(false)
			} else {
				reject!("error.expected_auto_flow_or_dense")
			}
		});
		match found {
			Ok(true) => flow = true,
			Ok(false) => dense = true,
			Err(_) => break,
		}
	}
	if !flow {
		return reject!("error.expected_auto_flow");
	}
	Ok(dense)
}

/// Expands `grid`: `none`, `<rows> / <columns>` (the `grid-template` form),
/// `<rows> / auto-flow && dense? <auto-columns>?` or
/// `auto-flow && dense? <auto-rows>? / <columns>`. Every longhand it does not
/// set resets to its initial value, as in Chrome (which leaves the gaps
/// alone: fixture `grid-shorthand.html`). Named areas are not supported.
fn grid<'i>(input: &mut Parser<'i>, emit: &mut impl FnMut(Property, Value)) -> ResultAt<'i, ()> {
	let none = || Value::Keyword(K::None);
	let auto = || {
		Value::GridTracks(TrackList { tracks: CssList::Static(DEFAULT_AUTO_TRACKS), repeat: None })
	};
	let mut expanded = |rows, columns, flow, auto_rows, auto_columns| {
		emit(Property::GridTemplateRows, rows);
		emit(Property::GridTemplateColumns, columns);
		emit(Property::GridAutoFlow, flow);
		emit(Property::GridAutoRows, auto_rows);
		emit(Property::GridAutoColumns, auto_columns);
	};
	if input
		.try_parse(|i| -> ResultAt<'i, ()> {
			i.expect_ident_matching("none")?;
			Ok(i.expect_exhausted()?)
		})
		.is_ok()
	{
		expanded(none(), none(), Value::Keyword(K::Row), auto(), auto());
		return Ok(());
	}
	if let Ok(dense) = input.try_parse(auto_flow_keyword) {
		let auto_rows = input
			.try_parse(auto_tracks)
			.map_or_else(|_| auto(), Value::GridTracks);
		input.expect_delim('/')?;
		let columns = grid_tracks(input)?;
		let flow = Value::Keyword(if dense { K::Dense } else { K::Row });
		expanded(none(), columns, flow, auto_rows, auto());
		return Ok(());
	}
	let rows = grid_tracks(input)?;
	input.expect_delim('/')?;
	if let Ok(dense) = input.try_parse(auto_flow_keyword) {
		let auto_columns = if input.is_exhausted() {
			auto()
		} else {
			Value::GridTracks(auto_tracks(input)?)
		};
		let flow = if dense {
			Value::Keywords([K::Column, K::Dense].into())
		} else {
			Value::Keyword(K::Column)
		};
		expanded(rows, none(), flow, auto(), auto_columns);
		return Ok(());
	}
	let columns = grid_tracks(input)?;
	expanded(rows, columns, Value::Keyword(K::Row), auto(), auto());
	Ok(())
}

/// Expands the unordered width and color of `-webkit-text-stroke`.
fn text_stroke<'i>(
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let (width, color) = if let Ok(width) = input.try_parse(text_stroke_width) {
		let color = if input.is_exhausted() {
			Value::Keyword(K::CurrentColor)
		} else {
			color_value(input)?
		};
		(width, color)
	} else {
		let color = color_value(input)?;
		let width = if input.is_exhausted() {
			Length::ZERO
		} else {
			text_stroke_width(input)?
		};
		(width, color)
	};
	emit(Property::WebkitTextStrokeWidth, Value::Length(width));
	emit(Property::WebkitTextStrokeColor, color);
	Ok(())
}

/// Expands `outline`.
fn outline<'i>(input: &mut Parser<'i>, emit: &mut impl FnMut(Property, Value)) -> ResultAt<'i, ()> {
	let (width, style, color) = line(input)?;
	emit(Property::OutlineWidth, Value::Length(width));
	emit(Property::OutlineStyle, style);
	emit(Property::OutlineColor, color);
	Ok(())
}

/// Expands one border side or all sides.
fn border<'i>(
	shorthand: Property,
	input: &mut Parser<'i>,
	emit: &mut impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	let (width, style, color) = line(input)?;
	let longs = shorthand.longhands();
	let per_side = longs.len() / 3;
	for (index, &p) in longs.iter().enumerate() {
		let v = match index / per_side {
			0 => Value::Length(width.clone()),
			1 => style.clone(),
			_ => color.clone(),
		};
		emit(p, v);
	}
	Ok(())
}

fn container_names<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Value::Keyword(K::None));
	}
	let mut names = Vec::new();
	let mut next = Some(input.expect_ident_cloned()?);
	while let Some(name) = next {
		if [
			"none",
			"and",
			"or",
			"not",
			"default",
			"initial",
			"inherit",
			"unset",
			"revert",
			"revert-layer",
		]
		.iter()
		.any(|k| name.eq_ignore_ascii_case(k))
		{
			return reject!("error.unexpected_identifier", name = Text::Lowercase(name));
		}
		names.push(name.as_ref().into());
		next = input.try_parse(|i| i.expect_ident_cloned()).ok();
	}
	Ok(Value::Idents(names.into()))
}

/// Expands a shorthand's value directly into `emit` (CSS-wide keywords apply
/// to every longhand).
pub fn shorthand_value_into<'i>(
	shorthand: Property,
	input: &mut Parser<'i>,
	mut emit: impl FnMut(Property, Value),
) -> ResultAt<'i, ()> {
	if input.starts_with_css_wide_hint()
		&& let Ok(w) = input.try_parse(|i| i.parse_entirely(css_wide))
	{
		for &p in shorthand.longhands() {
			emit(p, Value::Wide(w));
		}
		return Ok(());
	}
	input.parse_entirely(|input| {
		use Property as P;
		match shorthand {
			P::Margin
			| P::Padding
			| P::Inset
			| P::ScrollPadding
			| P::BorderWidth
			| P::BorderStyle
			| P::BorderColor => four_sides(shorthand, input, &mut emit),
			P::BorderTop
			| P::BorderRight
			| P::BorderBottom
			| P::BorderLeft
			| P::Border
			| P::BorderInlineStart
			| P::BorderInlineEnd
			| P::BorderBlockStart
			| P::BorderBlockEnd
			| P::BorderInline
			| P::BorderBlock => border(shorthand, input, &mut emit),
			P::BorderRadius => border_radius(input, &mut emit),
			P::Background => layers(input, false, &mut emit),
			P::Mask => layers(input, true, &mut emit),
			P::Font => font(input, &mut emit),
			P::FontVariant => font_variant(input, &mut emit),
			P::Flex => flex(input, &mut emit),
			P::FlexFlow => flex_flow(input, &mut emit),
			P::Gap
			| P::PlaceItems
			| P::PlaceContent
			| P::Overflow
			| P::OverscrollBehavior
			| P::MarginInline
			| P::MarginBlock
			| P::PaddingInline
			| P::PaddingBlock
			| P::InsetInline
			| P::InsetBlock
			| P::ScrollPaddingInline
			| P::ScrollPaddingBlock
			| P::BorderInlineWidth
			| P::BorderBlockWidth
			| P::BorderInlineStyle
			| P::BorderBlockStyle
			| P::BorderInlineColor
			| P::BorderBlockColor => pair(shorthand, input, &mut emit),
			P::Container => {
				let names = container_names(input)?;
				let kind = if input.try_parse(|i| i.expect_delim('/')).is_ok() {
					kw(input, &[K::Size, K::InlineSize, K::Normal])?
				} else {
					Value::Keyword(K::Normal)
				};
				emit(P::ContainerName, names);
				emit(P::ContainerType, kind);
				Ok(())
			},
			P::ContainIntrinsicSize => intrinsic_pair(input, &mut emit),
			P::Transition => transition(input, &mut emit),
			P::Animation => animation(input, &mut emit),
			P::TextDecoration => text_decoration(input, &mut emit),
			P::WebkitTextStroke => text_stroke(input, &mut emit),
			P::ListStyle => list_style(input, &mut emit),
			P::GridTemplate => grid_template(input, &mut emit),
			P::Grid => grid(input, &mut emit),
			P::Outline => outline(input, &mut emit),
			P::Marker => {
				let value = url_or_none(input)?;
				emit(P::MarkerStart, value.clone());
				emit(P::MarkerMid, value.clone());
				emit(P::MarkerEnd, value);
				Ok(())
			},
			P::TextBox => text_box(input, &mut emit),
			other => reject!("error.is_not_a_shorthand", detail = other.name()),
		}
	})
}

#[cfg(test)]
mod text_ink_tests {
	use super::*;

	#[test]
	fn text_shadows_take_ordered_offsets_and_optional_colors() {
		let Value::Shadows(shadows) =
			crate::parse_value(Property::TextShadow, "red -2px 3px, 0 1em 4px currentColor, 2px -5px")
				.unwrap()
		else {
			panic!("expected a shadow list")
		};
		assert_eq!(shadows[0].x, Length::Px(-2.0));
		assert_eq!(shadows[0].blur, Length::ZERO);
		assert_eq!(shadows[1].y, Length::Em(1.0));
		assert_eq!(shadows[1].blur, Length::Px(4.0));
		assert_eq!(shadows[1].color, None);
		assert_eq!(shadows[2].color, None);
		for invalid in ["inset 0 0", "0 0 0 2px", "0 0 -2px", "0 calc(5% + 1px)", "none, 0 0"] {
			assert!(crate::parse_value(Property::TextShadow, invalid).is_err(), "{invalid}");
		}
	}

	#[test]
	fn text_stroke_expands_without_carrying_over_omitted_longhands() {
		let parse = |text| crate::parse::parse_expanded(Property::WebkitTextStroke, text);
		let both = parse("currentColor thick").unwrap();
		assert_eq!(both[0], (Property::WebkitTextStrokeWidth, Value::Length(Length::Px(5.0))));
		assert_eq!(both[1], (Property::WebkitTextStrokeColor, Value::Keyword(K::CurrentColor)));
		assert_eq!(parse("red").unwrap()[0].1, Value::Length(Length::ZERO));
		assert_eq!(parse("1px").unwrap()[1].1, Value::Keyword(K::CurrentColor));
		for invalid in ["red blue", "1% red", "-1px red", "calc(1px + 1%)", "2px 3px"] {
			assert!(parse(invalid).is_err(), "{invalid}");
		}
	}
}
