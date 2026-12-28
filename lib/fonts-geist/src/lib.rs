//! The faces of the Geist Glass theme that crates below it draw with too
//! (`stencil-film`, which `stencil-theme-geist` cannot serve without a
//! dependency cycle). The files and their licenses are in
//! `lib/theme-geist/fonts/`.
//!
//! Each is a `static` array, not a slice: a `const` naming one points at this
//! symbol, where copying a slice out would compile the bytes in again.

/// Geist, upright, weights 100 to 900.
pub static GEIST: [u8; include_bytes!("../../theme-geist/fonts/GeistVariable.ttf").len()] =
	*include_bytes!("../../theme-geist/fonts/GeistVariable.ttf");

/// Ioskeley Mono Term, upright, weight 400.
pub static IOSKELEY_MONO: [u8; include_bytes!(
	"../../theme-geist/fonts/IoskeleyMonoTerm-Regular.ttf"
)
.len()] = *include_bytes!("../../theme-geist/fonts/IoskeleyMonoTerm-Regular.ttf");
