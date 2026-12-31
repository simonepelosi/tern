//! Word-boundary segmentation on Apple platforms via `CoreFoundation`'s
//! `CFStringTokenizer` so CJK and Southeast Asian runs break into natural words
//! matching AppKit's Option-arrow and double-click behavior.

use objc2_core_foundation::{
	CFRange, CFString, CFStringTokenizer, CFStringTokenizerTokenType, kCFNotFound,
	kCFStringTokenizerUnitWordBoundary,
};

/// Yields each `(start, end)` UTF-8 byte range in `run` reported by
/// `CFStringTokenizer` with `kCFStringTokenizerUnitWordBoundary` until `each`
/// returns `false`.
pub(super) fn for_each_word(run: &str, mut each: impl FnMut(usize, usize) -> bool) {
	if run.is_empty() {
		return;
	}
	let cf_str = CFString::from_str(run);
	let range = CFRange { location: 0, length: cf_str.length() };
	// SAFETY: `alloc` and `locale` are allowed to be `None` (default allocator
	// and automatic locale/script detection per Apple documentation), `cf_str`
	// is a valid `CFString`, and `range` spans its exact UTF-16 length.
	let Some(tokenizer) = (unsafe {
		CFStringTokenizer::new(None, Some(&cf_str), range, kCFStringTokenizerUnitWordBoundary, None)
	}) else {
		return;
	};
	let mut chars = run.char_indices().peekable();
	let mut utf16 = 0usize;
	let mut byte_at = |target_u16: usize| -> usize {
		while utf16 < target_u16 {
			let Some(&(_, c)) = chars.peek() else {
				return run.len();
			};
			utf16 += c.len_utf16();
			chars.next();
		}
		chars.peek().map_or(run.len(), |&(i, _)| i)
	};
	while tokenizer.advance_to_next_token() != CFStringTokenizerTokenType::None {
		let tok = tokenizer.current_token_range();
		if tok.location == kCFNotFound || tok.location < 0 || tok.length <= 0 {
			break;
		}
		let start_u16 = tok.location as usize;
		let Some(end_u16) = start_u16.checked_add(tok.length as usize) else {
			break;
		};
		let start = byte_at(start_u16);
		let end = byte_at(end_u16);
		if start < end && !each(start, end) {
			break;
		}
	}
}
