//! PDF text extraction, layout assembly, bidi direction detection, and text
//! search (modeled on PDF.js `TextContent` and `TextLayer`).

use std::sync::Arc;

use stencil_math::{Affine2, Rect, Vec2};
use unicode_bidi::Direction;

use crate::{
	content::{InterpretMode, RawText, interpret_content_with_text},
	error::Result,
	object::Dict,
	xref::XRef,
};

/// A single extracted Unicode character and its bounding box in PDF page space.
#[derive(Clone, Debug, PartialEq)]
pub struct TextChar {
	/// Decoded Unicode scalar value.
	pub ch:   char,
	/// Character bounding box in PDF page user coordinates.
	pub rect: Rect,
}

/// Visual writing direction of a [`TextItem`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextDir {
	/// Left-to-right horizontal text.
	#[default]
	Ltr,
	/// Right-to-left horizontal text.
	Rtl,
	/// Top-to-bottom vertical text.
	Ttb,
}

/// A contiguous text span on a PDF page (mirrors PDF.js `TextItem`).
#[derive(Clone, Debug, PartialEq)]
pub struct TextItem {
	/// Extracted Unicode string for this span.
	pub str:       String,
	/// Detected writing direction.
	pub dir:       TextDir,
	/// Text-rendering transform at the start of the span (in PDF page space).
	pub transform: Affine2,
	/// Span width in PDF page points.
	pub width:     f32,
	/// Span height (font size / line height) in PDF page points.
	pub height:    f32,
	/// PDF font resource or PostScript name.
	pub font_name: Arc<str>,
	/// Whether a line break follows this item.
	pub has_eol:   bool,
	/// Tight bounding box of all characters in PDF page space.
	pub bbox:      Rect,
	/// Per-character positions for selection and hit-testing.
	pub chars:     Vec<TextChar>,
}

/// A search hit returned by [`TextContent::search`].
#[derive(Clone, Debug, PartialEq)]
pub struct TextMatch {
	/// Index of the first [`TextItem`] containing this match.
	pub start_item: usize,
	/// Index of the last [`TextItem`] containing this match (inclusive).
	pub end_item:   usize,
	/// Per-line highlight rectangles in PDF page coordinates.
	pub rects:      Vec<Rect>,
	/// Matched text slice in original casing.
	pub text:       String,
}

/// Extracted text content for a single PDF page (mirrors PDF.js `TextContent`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextContent {
	/// Ordered text items in content-stream reading order.
	pub items:           Vec<TextItem>,
	/// Number of glyphs for which the font decoder supplied no Unicode text.
	pub unmapped_glyphs: usize,
}

impl TextContent {
	/// Extracts positioned, searchable text from a PDF page content stream
	/// using the fast [`InterpretMode::TextOnly`] path.
	pub fn extract_from_page(
		page_content: &[u8],
		resources: Option<&Dict>,
		xref: &XRef,
		_page_rect: Rect,
	) -> Result<Self> {
		let (_, runs) = interpret_content_with_text(
			page_content,
			resources,
			xref,
			Affine2::IDENTITY,
			InterpretMode::TextOnly,
			true,
			None,
			None,
		);
		Ok(Self::from_runs(runs))
	}

	/// Concatenates all items into plain text, inserting `'\n'` after items with
	/// `has_eol`.
	pub fn full_text(&self) -> String {
		let mut out = String::new();
		for (i, item) in self.items.iter().enumerate() {
			out.push_str(&item.str);
			if item.has_eol && i + 1 < self.items.len() {
				out.push('\n');
			}
		}
		out
	}

	/// Searches extracted page text for all non-overlapping occurrences of
	/// `query`.
	pub fn search(&self, query: &str, case_sensitive: bool) -> Vec<TextMatch> {
		if query.is_empty() || self.items.is_empty() {
			return Vec::new();
		}

		// Build a flat character stream with source (item_index, original_char,
		// optional rect).
		struct StreamChar {
			item_idx: usize,
			orig_ch:  char,
			rect:     Option<Rect>,
		}

		let mut folded_haystack = String::new();
		let mut stream_map: Vec<StreamChar> = Vec::new();
		let mut byte_to_char: Vec<usize> = Vec::new();

		for (item_idx, item) in self.items.iter().enumerate() {
			let mut char_iter = item.chars.iter();
			for ch in item.str.chars() {
				let rect = char_iter.next().map(|tc| tc.rect);
				if case_sensitive {
					let char_pos = stream_map.len();
					stream_map.push(StreamChar { item_idx, orig_ch: ch, rect });
					let start_len = folded_haystack.len();
					folded_haystack.push(ch);
					let added = folded_haystack.len() - start_len;
					byte_to_char.extend(std::iter::repeat_n(char_pos, added));
				} else {
					for lc in ch.to_lowercase() {
						let char_pos = stream_map.len();
						stream_map.push(StreamChar { item_idx, orig_ch: ch, rect });
						let start_len = folded_haystack.len();
						folded_haystack.push(lc);
						let added = folded_haystack.len() - start_len;
						byte_to_char.extend(std::iter::repeat_n(char_pos, added));
					}
				}
			}
			if item.has_eol && item_idx + 1 < self.items.len() {
				let char_pos = stream_map.len();
				stream_map.push(StreamChar { item_idx, orig_ch: '\n', rect: None });
				folded_haystack.push('\n');
				byte_to_char.push(char_pos);
			}
		}

		let needle: String = if case_sensitive {
			query.to_owned()
		} else {
			query.to_lowercase()
		};
		if needle.is_empty() {
			return Vec::new();
		}

		let mut matches = Vec::new();
		let mut search_start = 0usize;
		while search_start < folded_haystack.len() {
			let Some(rel) = folded_haystack[search_start..].find(&needle) else {
				break;
			};
			let abs_start = search_start + rel;
			let abs_end = abs_start + needle.len();
			let first_char = byte_to_char[abs_start];
			let last_char = byte_to_char[abs_end - 1];

			let start_item = stream_map[first_char].item_idx;
			let end_item = stream_map[last_char].item_idx;

			let mut matched_text = String::new();
			let mut rects: Vec<Rect> = Vec::new();
			let mut cur_item_for_rect: Option<usize> = None;

			for entry in &stream_map[first_char..=last_char] {
				matched_text.push(entry.orig_ch);
				if let Some(r) = entry.rect {
					if cur_item_for_rect == Some(entry.item_idx)
						&& let Some(prev_rect) = rects.last_mut()
					{
						*prev_rect = prev_rect.union(&r);
					} else {
						rects.push(r);
						cur_item_for_rect = Some(entry.item_idx);
					}
				} else {
					cur_item_for_rect = None;
				}
			}

			matches.push(TextMatch { start_item, end_item, rects, text: matched_text });
			search_start = abs_end;
		}

		matches
	}

	pub(crate) fn from_runs(RawText { runs, unmapped_glyphs }: RawText) -> Self {
		let mut items: Vec<TextItem> = Vec::new();
		let mut prev_meta: Option<PrevRunMeta> = None;

		for run in runs {
			if run.chars.is_empty() {
				continue;
			}
			let run_str: String = run.chars.iter().map(|c| c.ch).collect();
			let run_bbox = union_char_rects(&run.chars);
			let run_dir_vec = run.baseline_dir;
			let run_font_size = run.font_size.max(1.0);
			let run_width = (run.baseline_end - run.baseline_start)
				.length()
				.max(run_bbox.w);

			if let Some(prev) = prev_meta.as_mut()
				&& let Some(last_item) = items.last_mut()
			{
				let same_dir =
					!run.is_vertical && !prev.is_vertical && prev.baseline_dir.dot(run_dir_vec) > 0.95;
				let max_fs = prev.font_size.max(run_font_size);

				if same_dir {
					let delta = run.baseline_start - prev.baseline_end;
					let along = delta.dot(prev.baseline_dir);
					let perp_vec = delta - prev.baseline_dir * along;
					let perp = perp_vec.length();

					if perp <= max_fs * 0.35 && along >= -max_fs * 0.35 {
						let needs_space = along > max_fs * 0.2
							&& !last_item.str.ends_with(char::is_whitespace)
							&& !run_str.starts_with(char::is_whitespace);

						let same_style = last_item.font_name == run.font_name
							&& (prev.font_size - run_font_size).abs() <= max_fs * 0.08;

						if same_style && along < max_fs * 2.5 {
							if needs_space {
								let space_rect = gap_rect(last_item.bbox, run_bbox);
								last_item.str.push(' ');
								last_item.chars.push(TextChar { ch: ' ', rect: space_rect });
							}
							last_item.str.push_str(&run_str);
							last_item.chars.extend(run.chars);
							last_item.bbox = last_item.bbox.union(&run_bbox);
							last_item.width = (run.baseline_end - prev.baseline_start)
								.length()
								.max(last_item.bbox.w);
							last_item.height = last_item.height.max(run_font_size);
							last_item.dir = detect_dir(&last_item.str, false);
							prev.baseline_end = run.baseline_end;
							continue;
						}

						if needs_space {
							let space_rect = gap_rect(last_item.bbox, run_bbox);
							last_item.str.push(' ');
							last_item.chars.push(TextChar { ch: ' ', rect: space_rect });
							last_item.bbox = last_item.bbox.union(&space_rect);
						}
					} else {
						last_item.has_eol = true;
					}
				} else {
					last_item.has_eol = true;
				}
			}

			let dir = detect_dir(&run_str, run.is_vertical);
			items.push(TextItem {
				str: run_str,
				dir,
				transform: run.transform,
				width: run_width,
				height: run_font_size,
				font_name: run.font_name,
				has_eol: false,
				bbox: run_bbox,
				chars: run.chars,
			});
			prev_meta = Some(PrevRunMeta {
				baseline_start: run.baseline_start,
				baseline_end:   run.baseline_end,
				baseline_dir:   run_dir_vec,
				font_size:      run_font_size,
				is_vertical:    run.is_vertical,
			});
		}

		Self { items, unmapped_glyphs }
	}
}

struct PrevRunMeta {
	baseline_start: Vec2,
	baseline_end:   Vec2,
	baseline_dir:   Vec2,
	font_size:      f32,
	is_vertical:    bool,
}

fn union_char_rects(chars: &[TextChar]) -> Rect {
	let Some(first) = chars.first() else {
		return Rect::ZERO;
	};
	let mut acc = first.rect;
	for c in &chars[1..] {
		acc = acc.union(&c.rect);
	}
	acc
}

fn gap_rect(prev: Rect, next: Rect) -> Rect {
	let x0 = prev.right().min(next.x);
	let x1 = prev.right().max(next.x);
	let y0 = prev.y.min(next.y);
	let y1 = prev.bottom().max(next.bottom());
	Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

fn detect_dir(text: &str, is_vertical: bool) -> TextDir {
	if is_vertical {
		return TextDir::Ttb;
	}
	match unicode_bidi::get_base_direction_full(text) {
		Direction::Rtl => TextDir::Rtl,
		_ => TextDir::Ltr,
	}
}
