//! Native GPU PDF viewer ([`PdfView`]) for
//! [`Mode::Pdf`](stencil_code::Mode::Pdf).
//!
//! Opens PDF documents asynchronously on background workers via `stencil-pdf`,
//! renders visible pages into retained GPU fragments via `stencil-pdf-gfx` with
//! LRU caching, and provides continuous multi-page scrolling, zoom & rotation,
//! document outline navigation, text selection & copy, cross-page search,
//! interactive link annotations, encrypted PDF password unlock, and the
//! passages and marks a host's comments sit on.

mod paint;
mod view;

pub use view::{PdfFacts, PdfHandle, PdfMark, PdfPassage, PdfSpan, PdfView, PdfZoom};
