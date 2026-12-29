//! URI percent escapes: `%XX` encodes one byte; `+` is literal.

use std::borrow::Cow;

/// Decodes `%XX` escapes, leaving malformed escapes as written.
pub fn decode(bytes: &[u8]) -> Cow<'_, [u8]> {
	decode_impl::<false>(bytes).expect("lenient percent decoding cannot fail")
}

/// Decodes `%XX` escapes, rejecting any `%` not followed by two hex digits.
pub fn decode_strict(bytes: &[u8]) -> Option<Cow<'_, [u8]>> {
	decode_impl::<true>(bytes)
}

/// Decodes a URI component, rejecting malformed escapes and invalid UTF-8.
pub fn decode_str_strict(text: &str) -> Option<Cow<'_, str>> {
	match decode_strict(text.as_bytes())? {
		Cow::Borrowed(_) => Some(Cow::Borrowed(text)),
		Cow::Owned(bytes) => String::from_utf8(bytes).ok().map(Cow::Owned),
	}
}

/// Decodes `%XX` escapes, preserving malformed escapes but rejecting invalid
/// UTF-8.
pub fn decode_str(text: &str) -> Option<Cow<'_, str>> {
	match decode(text.as_bytes()) {
		Cow::Borrowed(_) => Some(Cow::Borrowed(text)),
		Cow::Owned(bytes) => String::from_utf8(bytes).ok().map(Cow::Owned),
	}
}

/// Decodes `%XX` escapes, preserving malformed escapes and replacing invalid
/// UTF-8.
pub fn decode_str_lossy(text: &str) -> Cow<'_, str> {
	match decode(text.as_bytes()) {
		Cow::Borrowed(_) => Cow::Borrowed(text),
		Cow::Owned(bytes) => Cow::Owned(String::from_utf8_lossy_owned(bytes)),
	}
}

fn decode_impl<const STRICT: bool>(bytes: &[u8]) -> Option<Cow<'_, [u8]>> {
	let mut decoded = None;
	let mut start = 0;
	let mut next = 0;
	while let Some(offset) = bytes[next..].iter().position(|&byte| byte == b'%') {
		let at = next + offset;
		next = at + 1;
		let byte = match bytes[next..] {
			[hi, lo, ..] => nibble(hi).zip(nibble(lo)).map(|(hi, lo)| hi << 4 | lo),
			_ => None,
		};
		if let Some(byte) = byte {
			let out = decoded.get_or_insert_with(|| Vec::with_capacity(bytes.len() - 2));
			out.extend_from_slice(&bytes[start..at]);
			out.push(byte);
			next += 2;
			start = next;
		} else if STRICT {
			return None;
		}
	}
	Some(match decoded {
		Some(mut out) => {
			out.extend_from_slice(&bytes[start..]);
			Cow::Owned(out)
		},
		None => Cow::Borrowed(bytes),
	})
}

const fn nibble(byte: u8) -> Option<u8> {
	match byte {
		b'0'..=b'9' => Some(byte - b'0'),
		b'a'..=b'f' => Some(byte - b'a' + 10),
		b'A'..=b'F' => Some(byte - b'A' + 10),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn percent_escapes_decode_bytes_once_without_form_semantics() {
		assert_eq!(decode(b"raw+%2B%ff%2520\x80").as_ref(), b"raw++\xff%20\x80");
		assert_eq!(decode_str("caf%C3%a9").as_deref(), Some("café"));
		assert!(decode_str("a%FFb").is_none());
		assert_eq!(decode_str_lossy("a%FFb"), "a\u{fffd}b");
	}

	#[test]
	fn malformed_escapes_are_literal_unless_validation_is_requested() {
		assert_eq!(decode(b"%%41:%+a:%z0:%4:%").as_ref(), b"%A:%+a:%z0:%4:%");
		for input in ["%%41", "%+a", "%z0", "%4", "%"] {
			assert!(decode_strict(input.as_bytes()).is_none(), "{input}");
		}
		assert_eq!(decode_strict(b"a%FFb+").as_deref(), Some(&b"a\xffb+"[..]));
		assert!(decode_str_strict("a%FFb+").is_none());
		assert_eq!(decode_str_strict("%C3%A9+").as_deref(), Some("é+"));
	}
}
