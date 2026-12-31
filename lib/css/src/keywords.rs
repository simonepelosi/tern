//! Identifier keywords: every non-functional keyword value the page's
//! stylesheet uses.

/// Declares [`Keyword`] with its CSS spelling table.
macro_rules! keywords {
	($($variant:ident => $name:literal,)*) => {
		/// A CSS identifier keyword accepted by at least one supported property.
		#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
		pub enum Keyword {
			$(
				#[doc = concat!("`", $name, "`")]
				$variant,
			)*
		}

		impl Keyword {
			/// Rust variant used by the stylesheet compiler.
			#[doc(hidden)]
			pub const fn rust_name(self) -> &'static str {
				match self {
					$(Self::$variant => stringify!($variant),)*
				}
			}

			/// The keyword's canonical (lowercase) CSS spelling.
			#[must_use]
			pub const fn name(self) -> &'static str {
				match self {
					$(Self::$variant => $name,)*
				}
			}

			/// Looks a keyword up by spelling (ASCII case-insensitive).
			#[must_use]
			pub fn from_name(name: &str) -> Option<Self> {
				let mut buf = [0u8; 64];
				match crate::ascii_lower(name, &mut buf)? {
					$($name => Some(Self::$variant),)*
					_ => None,
				}
			}
		}
	};
}

keywords! {
	Auto => "auto",
	None => "none",
	Normal => "normal",
	// display
	Block => "block",
	Inline => "inline",
	InlineBlock => "inline-block",
	Flex => "flex",
	InlineFlex => "inline-flex",
	Grid => "grid",
	InlineGrid => "inline-grid",
	Contents => "contents",
	ListItem => "list-item",
	FlowRoot => "flow-root",
	Table => "table",
	TableRow => "table-row",
	TableCell => "table-cell",
	TableRowGroup => "table-row-group",
	TableHeaderGroup => "table-header-group",
	WebkitBox => "-webkit-box",
	WebkitInlineBox => "-webkit-inline-box",
	// position
	Static => "static",
	Relative => "relative",
	Absolute => "absolute",
	Fixed => "fixed",
	Sticky => "sticky",
	// boxes
	BorderBox => "border-box",
	FillBox => "fill-box",
	StrokeBox => "stroke-box",
	ViewBox => "view-box",
	PaddingBox => "padding-box",
	ContentBox => "content-box",
	Text => "text",
	NoClip => "no-clip",
	// flex / grid / alignment
	Row => "row",
	RowReverse => "row-reverse",
	Column => "column",
	ColumnReverse => "column-reverse",
	Dense => "dense",
	Nowrap => "nowrap",
	Wrap => "wrap",
	WrapReverse => "wrap-reverse",
	Center => "center",
	Start => "start",
	End => "end",
	FlexStart => "flex-start",
	FlexEnd => "flex-end",
	SelfStart => "self-start",
	SelfEnd => "self-end",
	Baseline => "baseline",
	Stretch => "stretch",
	SpaceBetween => "space-between",
	SpaceAround => "space-around",
	SpaceEvenly => "space-evenly",
	Legacy => "legacy",
	Left => "left",
	Right => "right",
	Safe => "safe",
	Unsafe => "unsafe",
	Top => "top",
	Bottom => "bottom",
	Middle => "middle",
	Sub => "sub",
	Super => "super",
	TextTop => "text-top",
	TextBottom => "text-bottom",
	Justify => "justify",
	MatchParent => "match-parent",
	MinContent => "min-content",
	MaxContent => "max-content",
	Content => "content",
	// overflow / visibility
	Visible => "visible",
	Hidden => "hidden",
	Scroll => "scroll",
	Clip => "clip",
	Collapse => "collapse",
	Separate => "separate",
	// border styles
	Solid => "solid",
	Dashed => "dashed",
	Dotted => "dotted",
	Double => "double",
	Groove => "groove",
	Ridge => "ridge",
	Inset => "inset",
	Outset => "outset",
	Wavy => "wavy",
	// fonts / text
	Italic => "italic",
	Oblique => "oblique",
	Bolder => "bolder",
	Lighter => "lighter",
	Underline => "underline",
	Overline => "overline",
	LineThrough => "line-through",
	Ellipsis => "ellipsis",
	Pre => "pre",
	PreWrap => "pre-wrap",
	PreLine => "pre-line",
	BreakSpaces => "break-spaces",
	BreakWord => "break-word",
	BreakAll => "break-all",
	KeepAll => "keep-all",
	Anywhere => "anywhere",
	Balance => "balance",
	Pretty => "pretty",
	Stable => "stable",
	// text-fit
	Grow => "grow",
	Shrink => "shrink",
	Consistent => "consistent",
	PerLine => "per-line",
	PerLineAll => "per-line-all",
	TabularNums => "tabular-nums",
	ProportionalNums => "proportional-nums",
	LiningNums => "lining-nums",
	OldstyleNums => "oldstyle-nums",
	DiagonalFractions => "diagonal-fractions",
	StackedFractions => "stacked-fractions",
	Ordinal => "ordinal",
	SlashedZero => "slashed-zero",
	// lists
	Disc => "disc",
	Circle => "circle",
	Square => "square",
	Decimal => "decimal",
	Inside => "inside",
	Outside => "outside",
	// cursors
	Default => "default",
	Pointer => "pointer",
	Grab => "grab",
	Grabbing => "grabbing",
	ZoomIn => "zoom-in",
	ZoomOut => "zoom-out",
	Crosshair => "crosshair",
	Move => "move",
	NotAllowed => "not-allowed",
	Wait => "wait",
	Progress => "progress",
	Help => "help",
	ContextMenu => "context-menu",
	Cell => "cell",
	VerticalText => "vertical-text",
	Alias => "alias",
	Copy => "copy",
	NoDrop => "no-drop",
	AllScroll => "all-scroll",
	ColResize => "col-resize",
	RowResize => "row-resize",
	NResize => "n-resize",
	EResize => "e-resize",
	SResize => "s-resize",
	WResize => "w-resize",
	NeResize => "ne-resize",
	NwResize => "nw-resize",
	SeResize => "se-resize",
	SwResize => "sw-resize",
	EwResize => "ew-resize",
	NsResize => "ns-resize",
	NeswResize => "nesw-resize",
	NwseResize => "nwse-resize",
	// interaction
	Horizontal => "horizontal",
	Vertical => "vertical",
	All => "all",
	Contain => "contain",
	Thin => "thin",
	Medium => "medium",
	XxSmall => "xx-small",
	XSmall => "x-small",
	Small => "small",
	Large => "large",
	XLarge => "x-large",
	XxLarge => "xx-large",
	XxxLarge => "xxx-large",
	Smaller => "smaller",
	Larger => "larger",
	Thick => "thick",
	// -stencil-rim-width
	Hairline => "hairline",
	// -stencil-vibrancy
	Primary => "primary",
	Secondary => "secondary",
	Tertiary => "tertiary",
	Manipulation => "manipulation",
	PanX => "pan-x",
	PanY => "pan-y",
	PinchZoom => "pinch-zoom",
	// SVG paint
	Nonzero => "nonzero",
	Evenodd => "evenodd",
	ContextFill => "context-fill",
	ContextStroke => "context-stroke",
	NonScalingStroke => "non-scaling-stroke",
	Stroke => "stroke",
	Markers => "markers",
	OptimizeSpeed => "optimizespeed",
	GeometricPrecision => "geometricprecision",
	OptimizeLegibility => "optimizelegibility",
	Srgb => "srgb",
	LinearRgb => "linearrgb",
	Butt => "butt",
	Round => "round",
	// corner-shape (`round` above)
	Squircle => "squircle",
	Continuous => "continuous",
	Miter => "miter",
	Bevel => "bevel",
	MiterClip => "miter-clip",
	// SVG text and baselines
	Central => "central",
	Mathematical => "mathematical",
	Hanging => "hanging",
	BeforeEdge => "before-edge",
	TextBeforeEdge => "text-before-edge",
	AfterEdge => "after-edge",
	TextAfterEdge => "text-after-edge",
	UltraCondensed => "ultra-condensed",
	ExtraCondensed => "extra-condensed",
	Condensed => "condensed",
	SemiCondensed => "semi-condensed",
	SemiExpanded => "semi-expanded",
	Expanded => "expanded",
	ExtraExpanded => "extra-expanded",
	UltraExpanded => "ultra-expanded",
	SmallCaps => "small-caps",
	HorizontalTb => "horizontal-tb",
	VerticalRl => "vertical-rl",
	VerticalLr => "vertical-lr",
	Mixed => "mixed",
	Upright => "upright",
	Sideways => "sideways",
	Lr => "lr",
	LrTb => "lr-tb",
	Rl => "rl",
	RlTb => "rl-tb",
	Tb => "tb",
	TbRl => "tb-rl",
	Ltr => "ltr",
	Rtl => "rtl",
	Embed => "embed",
	BidiOverride => "bidi-override",
	IsolateOverride => "isolate-override",
	Plaintext => "plaintext",
	// blending
	Multiply => "multiply",
	Screen => "screen",
	Overlay => "overlay",
	Darken => "darken",
	Lighten => "lighten",
	ColorDodge => "color-dodge",
	ColorBurn => "color-burn",
	HardLight => "hard-light",
	SoftLight => "soft-light",
	Difference => "difference",
	Exclusion => "exclusion",
	Hue => "hue",
	Saturation => "saturation",
	Color => "color",
	Luminosity => "luminosity",
	PlusLighter => "plus-lighter",
	// masking
	Add => "add",
	Subtract => "subtract",
	Intersect => "intersect",
	Exclude => "exclude",
	Alpha => "alpha",
	Luminance => "luminance",
	MatchSource => "match-source",
	Cover => "cover",
	// color scheme / colors
	Light => "light",
	Dark => "dark",
	CurrentColor => "currentcolor",
	// animations
	Forwards => "forwards",
	Backwards => "backwards",
	Both => "both",
	Reverse => "reverse",
	Alternate => "alternate",
	AlternateReverse => "alternate-reverse",
	Running => "running",
	Paused => "paused",
	// text-transform
	Uppercase => "uppercase",
	Lowercase => "lowercase",
	Capitalize => "capitalize",
	// contain (with `none`, `content`)
	Strict => "strict",
	Size => "size",
	InlineSize => "inline-size",
	Layout => "layout",
	Style => "style",
	Paint => "paint",
	// isolation / app-region
	Isolate => "isolate",
	Drag => "drag",
	NoDrag => "no-drag",
	// scrolling
	X => "x",
	Y => "y",
	Mandatory => "mandatory",
	Proximity => "proximity",
	Always => "always",
	Smooth => "smooth",
	// -webkit-font-smoothing
	Antialiased => "antialiased",
	SubpixelAntialiased => "subpixel-antialiased",
	// -stencil-text-snap
	Pixel => "pixel",
	// -stencil-hidden-text (with `normal`)
	Mark => "mark",
	MarkAll => "mark-all",
	// -stencil-ellipsis-at (with `end`, `middle`)
	Path => "path",
	// font-variant-ligatures (with `normal`, `none`)
	CommonLigatures => "common-ligatures",
	NoCommonLigatures => "no-common-ligatures",
	DiscretionaryLigatures => "discretionary-ligatures",
	NoDiscretionaryLigatures => "no-discretionary-ligatures",
	HistoricalLigatures => "historical-ligatures",
	NoHistoricalLigatures => "no-historical-ligatures",
	Contextual => "contextual",
	NoContextual => "no-contextual",
	// font-variant-emoji (with `normal`, `text`)
	Emoji => "emoji",
	Unicode => "unicode",
	// text-box-trim / text-box-edge (with `none`, `auto`, `text`)
	TrimStart => "trim-start",
	TrimEnd => "trim-end",
	TrimBoth => "trim-both",
	Cap => "cap",
	Ex => "ex",
	Alphabetic => "alphabetic",
	Ideographic => "ideographic",
	IdeographicInk => "ideographic-ink",
	// -stencil-table-shrink
	Widest => "widest",
	// pointer-events
	VisiblePainted => "visiblepainted",
	VisibleFill => "visiblefill",
	VisibleStroke => "visiblestroke",
	Painted => "painted",
	BoundingBox => "bounding-box",
	// Only the wheel stops at the element.
	StencilWheel => "-stencil-wheel",
	// object-fit
	Fill => "fill",
	ScaleDown => "scale-down",
	// image-rendering
	HighQuality => "high-quality",
	Pixelated => "pixelated",
	CrispEdges => "crisp-edges",
}
