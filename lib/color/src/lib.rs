//! The color library: every color type, conversion, parser and formatter the
//! workspace uses.
//!
//! - 8-bit sRGB: [`Rgb8`], straight [`Rgba8`] and premultiplied [`PremulRgba8`]
//!   (`#[repr(transparent)]` over byte arrays, castable from pixel buffers with
//!   `bytemuck`, owned ones through [`Rgba8::vec_from_bytes`]), printed as CSS
//!   hex and parsed by [`Rgba8::parse_hex`]; [`mul8`].
//! - Float sRGB with alpha: straight [`Rgba`] and premultiplied [`PremulRgba`],
//!   what styles resolve to and the renderer draws.
//! - Typed spaces ([`Srgb`], [`LinearSrgb`], [`DisplayP3`], [`XyzD65`],
//!   [`XyzD50`], [`Lab`], [`Lch`], [`Oklab`], [`Oklch`], [`Hsl`], [`Hwb`],
//!   [`Hsv`]): `#[repr(transparent)]` over `[f64; 3]`, converted with `From`
//!   along direct edges and [`ColorSpace::to`] through XYZ (D65).
//! - The sRGB transfer curve on bare channels ([`srgb_to_linear`],
//!   [`linear_to_srgb`]).
//! - Notations: [`css`] (named colors, `color-mix()` spaces and interpolation),
//!   [`kitty`] (the protocol's color notation: X11 names, `rgb:` replies, CSS
//!   Color 4 gamut mapping, and its LAB approximation) and [`xcolor`] (LaTeX
//!   `\color` specifications).
//!
//! # Example
//! ```
//! use stencil_color::{ColorSpace, Oklch, Rgba, Srgb};
//!
//! let red = Oklch([0.628, 0.2577, 29.23]).to::<Srgb>();
//! assert_eq!(Rgba::from_srgb(red, 1.0).to_rgba8().to_string(), "#ff0000ff");
//! ```

pub mod css;
pub mod filter;
pub mod kitty;
mod pixel;
mod rgba;
pub mod sampling;
mod space;
mod transfer;
pub mod xcolor;

pub use pixel::{LcdInk, PremulRgba8, Rgb8, Rgba8, mul8};
pub use rgba::{PremulRgba, Rgba};
pub use space::{
	ColorSpace, DisplayP3, Hsl, Hsv, Hwb, Lab, Lch, LinearSrgb, Oklab, Oklch, Srgb, XyzD50, XyzD65,
};
pub use transfer::{Float, linear_to_srgb, srgb_to_linear};
