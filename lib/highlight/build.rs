//! Declares native and browser targets for the highlighter.

// Listed only for their features ("One build" in the workspace manifest).
use crc32fast as _;
use phf as _;
use serde as _;
use serde_json as _;
use simd_adler32 as _;

fn main() {
	stencil_cfg::emit();
}
