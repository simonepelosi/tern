//! `#[repr(C)]` mirrors of the WGSL structs in `shaders/`.

use bytemuck::{Pod, Zeroable};
use stencil_color::PremulRgba;
use stencil_math::{Mat4, Rect, Size, Vec2};

/// Sentinel for "no index" in `u32` fields (no gradient, no clip, no extra
/// data).
pub const NONE: u32 = u32::MAX;

/// Primitive kinds understood by `fs_prim`.
pub mod kind {
	/// Rounded rect fill, ring or border.
	pub const RRECT: u32 = 0;
	/// Outer or inset box shadow.
	pub const SHADOW: u32 = 1;
	/// A8 glyph from the mono atlas.
	pub const GLYPH: u32 = 2;
	/// Premultiplied RGBA glyph from the color atlas.
	pub const GLYPH_COLOR: u32 = 3;
	/// Image texture (group 1) in a rounded rect.
	pub const IMAGE: u32 = 4;
	/// A8 coverage texture (group 1) times paint.
	pub const MASK: u32 = 5;
	/// One tile of a polyline stroke.
	pub const STROKE: u32 = 6;
	/// Analytic smooth-union shape.
	pub const SHAPE: u32 = 7;
	pub const GLYPH_EFFECT: u32 = 8;
	pub const GLYPH_COLOR_EFFECT: u32 = 9;
	/// Binned retained path fill or expanded stroke.
	pub const PATH: u32 = 10;
	/// Subpixel (`ClearType`) glyph from the color atlas
	/// ([`GlyphFormat::Lcd`](crate::GlyphFormat::Lcd)), which only
	/// component-alpha text draws (`Pipe::TextLcd`).
	#[cfg(windows)]
	pub const GLYPH_LCD: u32 = 11;
	/// Solid or painted smooth path sampled from the mono glyph atlas.
	pub const PATH_ATLAS: u32 = 12;

	/// The bits of [`Prim::kind`](super::Prim::kind) naming the kind. The
	/// bits above carry the corner exponent of the prim's `rect`/`r0`/`r1`
	/// ([`corners`]) for the kinds that draw a rounded rect (`RRECT`,
	/// `SHADOW`, `IMAGE`); zero there is round.
	pub const BITS: u32 = 0xffff;

	/// Fixed-point steps per unit of the exponent above 2 in the high bits.
	const EXPONENT_STEPS: f32 = 8192.0;

	/// `kind` with the drawn corner exponent `n` (2..=8) in its high bits;
	/// `prim_exponent` in `prim.wgsl` reads it back.
	pub fn corners(kind: u32, n: f32) -> u32 {
		let code = ((n - 2.0).clamp(0.0, 6.0) * EXPONENT_STEPS).round() as u32;
		kind | (code << 16)
	}
}

/// Filter pass modes understood by `fs_filter`.
pub mod fmode {
	/// Texel copy (surface blit).
	pub const COPY: u32 = 0;
	/// Bilinear resample (down/upsampling).
	pub const RESAMPLE: u32 = 1;
	/// One direction of a separable Gaussian.
	pub const BLUR: u32 = 2;
	/// Color matrix on unpremultiplied values.
	pub const MATRIX: u32 = 3;
	/// Backdrop region extraction with mirrored margins.
	pub const EXTRACT: u32 = 4;
	/// Source over the tinted, offset alpha of the auxiliary texture.
	pub const SHADOW: u32 = 5;
	/// Three-channel displacement map.
	pub const DISPLACE: u32 = 7;
	/// Constant color (clearing scissored damage).
	pub const FILL: u32 = 8;
	/// Premultiplied sRGB luminance as mask alpha.
	pub const LUMINANCE_TO_ALPHA: u32 = 15;
	/// Texel copy into an inset surface; v0.xy is the target origin.
	pub const COPY_OFFSET: u32 = 18;
	/// A registered filter's pass ([`crate::Filter::Custom`]), drawn by its
	/// own pipeline; `fs_filter` has no case for it.
	pub const CUSTOM: u32 = 19;
	/// Backdrop statistics of a source region into two texels of a sense row
	/// ([`crate::sense`]).
	pub const SENSE: u32 = 20;
	/// Vibrant ink ([`crate::Vibrancy`]): the source's alpha times the
	/// biased backdrop read from the auxiliary texture.
	pub const VIBRANT: u32 = 21;
}

/// Per-pass uniforms for the primitive and composite pipelines (256-byte
/// slots).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Pod, Zeroable)]
pub struct Globals {
	/// Logical px at the target's top-left texel.
	pub origin:   Vec2,
	/// Target extent in device px.
	pub size:     Size,
	/// Device px per logical px.
	pub scale:    f32,
	/// Edge coverage ramp slope per device px (`edge_cov` in
	/// `common.wgsl`; [`crate::Renderer::set_options`]).
	pub edge:     f32,
	/// Device-pixel offset of the content viewport (or blend snapshot).
	pub viewport: Vec2,
}

/// One instance of the primitive uber-shader (128 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Pod, Zeroable)]
pub struct Prim {
	/// Quad to rasterize (x, y, w, h), surface logical px.
	pub quad:  Rect,
	/// Shape rect.
	pub rect:  Rect,
	/// Radii tl.xy, tr.xy.
	pub r0:    [f32; 4],
	/// Radii br.xy, bl.xy.
	pub r1:    [f32; 4],
	/// Kind-specific parameters.
	pub p0:    [f32; 4],
	/// Kind-specific parameters.
	pub p1:    [f32; 4],
	/// Solid color, or raw `(repeat_x, repeat_y, gap_x, gap_y)` lanes for a
	/// tiled image.
	pub color: PremulRgba,
	/// One of [`kind`], with the corner exponent in the high bits for the
	/// rounded-rect kinds ([`kind::corners`]).
	pub kind:  u32,
	/// Data index of a gradient, or [`NONE`] for `color`.
	pub paint: u32,
	/// Data index of the clip, or [`NONE`].
	pub clip:  u32,
	/// Kind-specific data index.
	pub extra: u32,
}

/// One layer or backdrop composite instance (192 bytes).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Pod, Zeroable)]
pub struct Comp {
	/// Local px to parent logical px (column-major 4x4).
	pub m:      Mat4,
	/// Local quad to rasterize.
	pub quad:   Rect,
	/// Modes 0 and 2: local rect the texture's used extent covers (2 masks
	/// the destination). Modes 1 and 3: parent device rect of a backdrop
	/// texture (3 clears what the backdrop composite replaces).
	pub src:    Rect,
	/// Coverage shape (local); `w <= 0` means none.
	pub shape:  Rect,
	/// Shape radii tl.xy, tr.xy, round (or a shape-set sample index and
	/// clip: superellipse corners take that form). Standalone images instead
	/// store the two device-pixel steps in original image texels.
	pub sr0:    [f32; 4],
	/// Shape radii br.xy, bl.xy. For standalone images: the surface origin
	/// and the guarded tile origin, both in original image texels.
	pub sr1:    [f32; 4],
	/// Mask geometry (local): linear `x0 y0 x1 y1` or radial `cx cy rx ry`.
	/// When `params[3] == 0.0` (unmasked narrow layer composites):
	/// - `Pipe::CompEdgeBlit`: optional fractional square clip `[cx, cy, hx,
	///   hy]` in local px (`hx < 0.0` when absent), whose record `params[2]`
	///   names for the draw's scissor alone.
	/// - `Pipe::CompRRect` (with `params[2] != NONE`): `mask[0]` carries the
	///   bitcast `u32` data index of an optional second rounded clip (`NONE` if
	///   absent).
	pub mask:   [f32; 4],
	/// Opacity, mode, bitcast u32 clip data index (`NONE` if absent), mask kind
	/// (0 none, 1 linear, 2 radial, 3 conic) or `-1 - sampling` for standalone
	/// images, including linear sampling (0).
	pub params: [f32; 4],
	/// Used-extent / texture-size ratio (xy), mask stop data index, mask stop
	/// count.
	pub extra:  [f32; 4],
}

/// Uniforms for one filter pass (exactly one 256-byte slot).
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct FParams {
	/// One of [`fmode`].
	pub mode:  u32,
	/// Mode-specific integer (blur radius, a registered pass's index).
	pub n:     i32,
	/// Mode-specific flags.
	pub flags: u32,
	/// Data row of a registered pass's shape ([`NONE`] without one).
	pub row:   u32,
	/// Mode-specific vectors.
	pub v:     [[f32; 4]; 15],
}

impl FParams {
	/// Zeroed parameters for `mode`.
	pub const fn new(mode: u32) -> Self {
		Self { mode, n: 0, flags: 0, row: 0, v: [[0.0; 4]; 15] }
	}
}

/// Flags of [`TurbulenceParams::flags`].
pub mod turbulence {
	/// Accumulate signed noise instead of absolute values.
	pub const FRACTAL: u32 = 1;
	/// Repeat seamlessly across a nonempty tile.
	pub const STITCH: u32 = 2;
	/// The noise is in linear RGB.
	pub const LINEAR: u32 = 4;
	/// A color matrix follows.
	pub const MATRIX: u32 = 8;
	/// The color matrix runs in linearRGB.
	pub const MATRIX_LINEAR: u32 = 16;
}

/// Uniforms of `shaders/turbulence.wgsl` for one [`crate::Turbulence`] tile.
#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
pub struct TurbulenceParams {
	/// Device px from the source origin to the target's top-left texel corner.
	pub offset:    Vec2,
	/// Device px per user unit.
	pub scale:     f32,
	/// Octaves to sum.
	pub octaves:   u32,
	/// Base frequency (stitch-adjusted when stitching).
	pub freq:      Vec2,
	/// Skia's stitch data: the stitch tile's lattice width and height.
	pub stitch:    Vec2,
	/// [`turbulence`] flags.
	pub flags:     u32,
	/// Padding.
	pub pad:       [u32; 3],
	/// Color matrix columns, multiplying straight RGBA.
	pub matrix:    [[f32; 4]; 4],
	/// Color matrix offsets.
	pub bias:      [f32; 4],
	/// Skia's lattice permutation, four bytes per word (little-endian).
	pub selector:  [[u32; 4]; 16],
	/// Skia's gradients, channel-major: x and y as 16-bit fixed point,
	/// x in the low half of each word.
	pub gradients: [[u32; 4]; 256],
}

const _: () = assert!(size_of::<Prim>() == 128);
const _: () = assert!(size_of::<Comp>() == 192);
const _: () = assert!(size_of::<Globals>() == 32);
const _: () = assert!(size_of::<FParams>() == 256);
const _: () = assert!(size_of::<TurbulenceParams>() == 4480);
