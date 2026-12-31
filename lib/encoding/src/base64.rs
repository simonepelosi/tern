//! Base64: the workspace's SIMD encoders and decoders.
//!
//! The named engines use `base64`'s SIMD implementations where available and
//! match the corresponding `general_purpose` constants. Kitty graphics uses
//! `base64-simd` to append into spare capacity without zeroing it first.
//!
//! Strict decoding goes through an engine's [`Engine::decode`]. The rest are
//! the lenient dialects formats and protocols speak:
//!
//! | Decoder | Skips | Padding | Trailing bits | For |
//! |---|---|---|---|---|
//! | [`decode_forgiving`] | ASCII whitespace | optional | must be zero | `data:` URLs, PEM, notebooks, `tern.base64` |
//! | [`decode_head`] | ASCII whitespace | optional | must be zero | sniffing a header off a long payload |
//! | [`decode_lenient`] | every non-symbol | optional | ignored | FBX, notebook exports |
//! | [`decode_python`] | every non-symbol but `=` | required | ignored | kitty metadata (Python `b64decode`) |
//! | [`decode_prefix`], [`decode_prefix_into`] | nothing: stops at the first bad byte | either | ignored | kitty graphics payloads |
//! | [`Decoder`] | nothing: fails the chunk | closes the data | ignored | chunked OSC 52, 5522, 99 |
//!
//! ```
//! use stencil_encoding::base64::{Engine as _, STANDARD};
//!
//! assert_eq!(STANDARD.encode(b"<svg/>"), "PHN2Zy8+");
//! assert_eq!(STANDARD.decode("PHN2Zy8+").unwrap(), b"<svg/>");
//! ```

use std::{borrow::Cow, sync::LazyLock};

use ::base64::engine::{GeneralPurposeConfig, general_purpose};
pub use ::base64::{DecodeError, Engine};

/// The engine behind every static: SIMD with runtime detection where the
/// `base64` crate has kernels, its scalar engine elsewhere.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
type Accelerated = ::base64::engine::Simd;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
type Accelerated = ::base64::engine::GeneralPurpose;

/// Standard alphabet; pads when encoding, requires canonical padding when
/// decoding.
pub static STANDARD: LazyLock<Accelerated> = LazyLock::new(|| standard(general_purpose::PAD));

/// Standard alphabet; never pads, rejects padding when decoding.
pub static STANDARD_NO_PAD: LazyLock<Accelerated> =
	LazyLock::new(|| standard(general_purpose::NO_PAD));

/// URL-safe alphabet with canonical padding, as used by direnv's environment
/// exports.
pub static URL_SAFE: LazyLock<Accelerated> = LazyLock::new(|| url_safe(general_purpose::PAD));

/// URL-safe alphabet; never pads, rejects padding when decoding (JWT
/// segments, PKCE).
pub static URL_SAFE_NO_PAD: LazyLock<Accelerated> =
	LazyLock::new(|| url_safe(general_purpose::NO_PAD));

/// Standard alphabet, padding optional.
static STANDARD_PAD_INDIFFERENT: LazyLock<Accelerated> =
	LazyLock::new(|| standard(general_purpose::PAD_INDIFFERENT));

/// URL-safe alphabet, padding optional.
static URL_SAFE_PAD_INDIFFERENT: LazyLock<Accelerated> =
	LazyLock::new(|| url_safe(general_purpose::PAD_INDIFFERENT));

/// Standard alphabet, padding optional, nonzero trailing bits ignored.
static LENIENT: LazyLock<Accelerated> = LazyLock::new(|| {
	standard(general_purpose::PAD_INDIFFERENT.with_decode_allow_trailing_bits(true))
});

/// Decodes `text` in the standard or URL-safe alphabet (the first `-` or `_`
/// picks URL-safe), ASCII whitespace skipped and padding optional.
///
/// What browsers accept in `data:` URLs, plus the URL-safe alphabet and minus
/// nonzero trailing bits; also wrapped PEM and MIME bodies and JWT segments.
///
/// # Errors
/// [`DecodeError::InvalidByte`] for a byte outside the alphabet (a symbol of
/// the other alphabet included) or padding before the end,
/// [`DecodeError::InvalidLength`] for symbols one past a multiple of four,
/// [`DecodeError::InvalidPadding`] for more padding than the last quantum
/// takes, [`DecodeError::InvalidLastSymbol`] for nonzero trailing bits.
pub fn decode_forgiving(text: &[u8]) -> Result<Vec<u8>, DecodeError> {
	let text: Cow<'_, [u8]> = if text.iter().any(u8::is_ascii_whitespace) {
		Cow::Owned(
			text
				.iter()
				.copied()
				.filter(|b| !b.is_ascii_whitespace())
				.collect(),
		)
	} else {
		Cow::Borrowed(text)
	};
	let engine = if text.iter().any(|b| matches!(b, b'-' | b'_')) {
		&URL_SAFE_PAD_INDIFFERENT
	} else {
		&STANDARD_PAD_INDIFFERENT
	};
	engine.decode(text)
}

/// Decodes `text` with every byte outside the standard alphabet skipped.
///
/// Line breaks, padding and junk go; what is left decodes with padding
/// optional and trailing bits ignored. Empty when the symbols left are one
/// past a multiple of four, which no encoding produces.
pub fn decode_lenient(text: &[u8]) -> Vec<u8> {
	// Trailing padding is the usual non-symbol; dropping it here keeps
	// well-formed input on the borrowed path.
	let end = text
		.iter()
		.rposition(|&b| b != b'=')
		.map_or_default(|at| at + 1);
	let text = &text[..end];
	let symbols: Cow<'_, [u8]> = if text.iter().all(|&b| is_symbol(b)) {
		Cow::Borrowed(text)
	} else {
		Cow::Owned(text.iter().copied().filter(|&b| is_symbol(b)).collect())
	};
	LENIENT.decode(symbols).unwrap_or_default()
}

/// Decodes `text` the way Python's `base64.b64decode` does without
/// `validate` (kitty's metadata and reply payloads).
///
/// Bytes outside the alphabet, padding aside, are skipped; what remains must
/// be whole quanta, the last one padded when partial. Padding after whole
/// quanta is ignored and trailing bits are too. `None` where Python raises
/// `Incorrect padding`.
pub fn decode_python(text: &[u8]) -> Option<Vec<u8>> {
	decode_python_bounded(text, usize::MAX)
}

/// Like [`decode_python`], rejecting output over `limit` bytes. Ignored
/// characters do not consume the allowance or grow the temporary buffer.
pub fn decode_python_bounded(text: &[u8], limit: usize) -> Option<Vec<u8>> {
	let kept = |b: u8| is_symbol(b) || b == b'=';
	let clean: Cow<'_, [u8]> = if text.iter().all(|&b| kept(b)) {
		Cow::Borrowed(text)
	} else {
		let cap = limit.div_ceil(3).saturating_mul(4).saturating_add(3);
		let clean: Vec<_> = text
			.iter()
			.copied()
			.filter(|&b| kept(b))
			.take(cap)
			.collect();
		if clean.len() == cap {
			return None;
		}
		Cow::Owned(clean)
	};
	let (body, padding) = match clean.iter().position(|&b| b == b'=') {
		None => (&*clean, 0),
		Some(at) => {
			let padding = clean.len() - at;
			// Python tolerates extra padding only after a complete quantum;
			// the tail must be padding only, at most a full quantum.
			if padding > 2 || clean[at..].iter().any(|&b| b != b'=') {
				return None;
			}
			(&clean[..at], padding)
		},
	};
	match body.len() % 4 {
		0 => (),
		// A single left over symbol can never be completed by padding.
		1 => return None,
		2 if padding >= 2 => (),
		3 if padding >= 1 => (),
		_ => return None,
	}
	let bytes = body.len() / 4 * 3 + (body.len() % 4).saturating_sub(1);
	if bytes > limit {
		return None;
	}
	LENIENT.decode(body).ok()
}

/// Decodes as much of `text` as decodes, the way kitty's graphics payloads
/// are: the first byte outside the alphabet, or misplaced padding, ends the
/// data instead of failing it.
///
/// Each partial quantum before that end still gives its whole bytes (one
/// after two symbols, two after three). The flag is whether `text` was a
/// complete encoding, unpadded included.
pub fn decode_prefix(text: &[u8]) -> (Vec<u8>, bool) {
	let mut out = Vec::new();
	let complete = decode_prefix_into(text, &mut out);
	(out, complete)
}

/// [`decode_prefix`] appending to `out` instead of allocating: the same bytes
/// and the same completeness flag.
///
/// A canonical encoding grows `out` by exactly its decoded length, so a
/// buffer reserved for the whole data never reallocates.
pub fn decode_prefix_into(text: &[u8], out: &mut Vec<u8>) -> bool {
	// Decode canonical chunks (including an unpadded last chunk) straight
	// into spare capacity. Grow amortized for uploads without a size hint:
	// decode_append itself reserves exactly the size of each chunk.
	let (engine, symbols) = if let Some(body) = text.strip_suffix(b"=") {
		(&base64_simd::STANDARD, body.strip_suffix(b"=").unwrap_or(body).len())
	} else {
		(&base64_simd::STANDARD_NO_PAD, text.len())
	};
	out.reserve(symbols / 4 * 3 + (symbols % 4).saturating_sub(1));
	if engine.decode_append(text, out).is_ok() {
		return true;
	}
	// On error the vector length is unchanged. Keep every whole byte up to
	// the first invalid symbol, including noncanonical tail bits.
	let mut carry = 0u32;
	// How many symbols of the current quantum have been read.
	let mut group = 0u32;
	let mut i = 0;
	while i < text.len() {
		let Some(c) = symbol_value(text[i]) else {
			let padded = text[i] == b'='
				&& ((group == 3 && i + 1 == text.len())
					|| (group == 2 && text.get(i + 1) == Some(&b'=') && i + 2 == text.len()));
			return padded;
		};
		let c = u32::from(c);
		match group {
			0 => carry = c << 2,
			1 => {
				out.push((carry | c >> 4) as u8);
				carry = (c & 0xf) << 4;
			},
			2 => {
				out.push((carry | c >> 2) as u8);
				carry = (c & 0x3) << 6;
			},
			_ => out.push((carry | c) as u8),
		}
		group = (group + 1) % 4;
		i += 1;
	}
	group != 1
}

/// The first `len` bytes `text` encodes, for sniffing a file header out of a
/// long payload.
///
/// Fewer when `text` encodes fewer. ASCII whitespace is skipped and only the
/// symbols those bytes need are decoded. `None` when they are not base64.
pub fn decode_head(text: &[u8], len: usize) -> Option<Vec<u8>> {
	let head: Vec<u8> = text
		.iter()
		.copied()
		.filter(|b| !b.is_ascii_whitespace())
		.take(len.div_ceil(3).saturating_mul(4))
		.collect();
	let mut bytes = STANDARD_PAD_INDIFFERENT.decode(head).ok()?;
	bytes.truncate(len);
	Some(bytes)
}

/// A streaming decoder for base64 split across chunks at arbitrary points,
/// as kitty decodes chunked OSC 52, 5522 and 99 payloads.
///
/// Whole quanta decode as they arrive and a partial one waits for the next
/// chunk. A chunk with a byte outside the alphabet, or padding anywhere but
/// closing the last whole quantum, fails as a whole and resets the decoder.
/// Padding finishes the data: the next chunk starts afresh.
///
/// ```
/// use stencil_encoding::base64::Decoder;
///
/// let mut d = Decoder::default();
/// assert_eq!(d.feed(b"aGVsbG").unwrap(), b"hel");
/// assert_eq!(d.feed(b"8=").unwrap(), b"lo");
/// assert_eq!(d.feed(b"aGk!"), None);
/// ```
#[derive(Debug, Default)]
pub struct Decoder {
	/// The symbols of an incomplete quantum carried over from the previous
	/// chunk, at most 3.
	carry:    Vec<u8>,
	/// The previous chunk ended with padding, so the data is complete.
	finished: bool,
}

impl Decoder {
	/// Decodes one chunk. `None` means the chunk is not valid base64: it is
	/// dropped and the decoder reset.
	pub fn feed(&mut self, chunk: &[u8]) -> Option<Vec<u8>> {
		if self.finished {
			self.reset();
		}
		if chunk.is_empty() {
			return Some(Vec::new());
		}
		let buf: Cow<'_, [u8]> = if self.carry.is_empty() {
			Cow::Borrowed(chunk)
		} else {
			let mut buf = std::mem::take(&mut self.carry);
			buf.extend_from_slice(chunk);
			Cow::Owned(buf)
		};
		let whole = buf.len() / 4 * 4;
		let finished = match buf[..whole].iter().position(|&b| b == b'=') {
			None => false,
			Some(at) => {
				let last = at / 4 * 4 + 4 == buf.len();
				if at % 4 < 2 || !last || buf[at..].iter().any(|&b| b != b'=') {
					self.reset();
					return None;
				}
				true
			},
		};
		let (body, tail) = buf.split_at(whole);
		let Some(out) = tail
			.iter()
			.all(|&b| is_symbol(b) || b == b'=')
			.then(|| LENIENT.decode(body).ok())
			.flatten()
		else {
			self.reset();
			return None;
		};
		self.carry = tail.to_vec();
		self.finished = finished;
		Some(out)
	}

	/// Drops any partial quantum, as at the start of new data.
	pub fn reset(&mut self) {
		self.carry.clear();
		self.finished = false;
	}
}

/// Whether `byte` is a symbol of the standard alphabet (`A-Za-z0-9+/`, not
/// the `=` padding).
const fn is_symbol(byte: u8) -> bool {
	byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/'
}

/// The 6-bit value of a standard alphabet symbol.
const fn symbol_value(byte: u8) -> Option<u8> {
	Some(match byte {
		b'A'..=b'Z' => byte - b'A',
		b'a'..=b'z' => byte - b'a' + 26,
		b'0'..=b'9' => byte - b'0' + 52,
		b'+' => 62,
		b'/' => 63,
		_ => return None,
	})
}

/// A standard-alphabet engine with `config`.
#[cfg_attr(
	not(any(target_arch = "x86_64", target_arch = "aarch64")),
	expect(
		clippy::missing_const_for_fn,
		reason = "const only where the portable engine stands in for the accelerated one"
	)
)]
fn standard(config: GeneralPurposeConfig) -> Accelerated {
	#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
	return Accelerated::standard(config);
	#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
	return Accelerated::new(&::base64::alphabet::STANDARD, config);
}

/// A URL-safe-alphabet engine with `config`.
#[cfg_attr(
	not(any(target_arch = "x86_64", target_arch = "aarch64")),
	expect(
		clippy::missing_const_for_fn,
		reason = "const only where the portable engine stands in for the accelerated one"
	)
)]
fn url_safe(config: GeneralPurposeConfig) -> Accelerated {
	#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
	return Accelerated::url_safe(config);
	#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
	return Accelerated::new(&::base64::alphabet::URL_SAFE, config);
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn forgiving_skips_whitespace_and_takes_either_alphabet() {
		assert_eq!(decode_forgiving(b"PHN2\n Zy8+").unwrap(), b"<svg/>");
		assert_eq!(decode_forgiving(b"AP_6aGk_Pg").unwrap(), b"\0\xff\xfahi?>");
		assert_eq!(decode_forgiving(b"YWI").unwrap(), b"ab");
		assert_eq!(decode_forgiving(b"YQ==").unwrap(), b"a");
		assert!(decode_forgiving(b"YQ==YQ==").is_err());
		assert!(decode_forgiving(b"AP/6aGk_Pg").is_err(), "one alphabet per text");
		assert!(decode_forgiving(b"YWJjZ").is_err());
		assert!(
			matches!(decode_forgiving(b"YR=="), Err(DecodeError::InvalidLastSymbol { .. })),
			"trailing bits must be zero"
		);
	}

	#[test]
	fn lenient_skips_everything_outside_the_alphabet() {
		assert_eq!(decode_lenient(b"PHN2\r\nZy8+\n"), b"<svg/>");
		assert_eq!(decode_lenient(b"Y=W I"), b"ab");
		assert_eq!(decode_lenient(b"YWJ"), b"ab", "trailing bits are ignored");
		assert_eq!(decode_lenient(b"YWJjZ"), b"", "five symbols are no encoding");
		assert_eq!(decode_lenient(b"===="), b"");
	}

	#[test]
	fn python_skips_junk_but_requires_padding() {
		assert_eq!(decode_python(b"aGVsbG8=").unwrap(), b"hello");
		assert_eq!(decode_python(b"aGVs bG8=").unwrap(), b"hello");
		assert_eq!(decode_python(b"aGVs\nbG8=").unwrap(), b"hello");
		assert_eq!(decode_python(b"AA==").unwrap(), b"\x00");
		assert_eq!(decode_python(b"AAAA=").unwrap(), b"\x00\x00\x00");
		assert_eq!(decode_python(b"AAAAAA==").unwrap(), b"\x00\x00\x00\x00");
		assert_eq!(decode_python(b"").unwrap(), b"");
		// Python raises Incorrect padding for all of these.
		for bad in ["aGVsbG8", "AA", "AAA", "AA=", "AAAAA", "AAAAAA=", "A===", "=AAA", "AA=A"] {
			assert_eq!(decode_python(bad.as_bytes()), None, "{bad}");
		}
	}

	#[test]
	fn prefix_keeps_what_decodes_before_the_first_bad_byte() {
		assert_eq!(decode_prefix(b"YWJjZA=="), (b"abcd".to_vec(), true));
		assert_eq!(decode_prefix(b"YWJjZA"), (b"abcd".to_vec(), true));
		assert_eq!(decode_prefix(b""), (Vec::new(), true));
		assert_eq!(decode_prefix(b"YWI="), (b"ab".to_vec(), true));
		assert_eq!(decode_prefix(b"YWJj!!ZA=="), (b"abc".to_vec(), false));
		// Padding in the wrong place stops it as well.
		assert_eq!(decode_prefix(b"Y=Jj"), (Vec::new(), false));
		assert_eq!(decode_prefix(b"="), (Vec::new(), false));
		assert_eq!(decode_prefix(b"YWI=x"), (b"ab".to_vec(), false));
		assert_eq!(decode_prefix(b"YWJj="), (b"abc".to_vec(), false));
		assert_eq!(decode_prefix(b"YWJj ZA=="), (b"abc".to_vec(), false));
		assert_eq!(decode_prefix(b"Y"), (Vec::new(), false));
		assert_eq!(decode_prefix(b"YWJjZ"), (b"abc".to_vec(), false));
		// Noncanonical trailing bits are still allowed in complete quanta.
		assert_eq!(decode_prefix(b"YR"), (b"a".to_vec(), true));
		assert_eq!(decode_prefix(b"YWJ"), (b"ab".to_vec(), true));
	}

	#[test]
	fn prefix_decodes_long_payloads_and_stops_at_any_position() {
		let raw: Vec<u8> = (0..100u8).map(|i| i.wrapping_mul(37)).collect();
		for len in 0..raw.len() {
			let text = STANDARD.encode(&raw[..len]);
			assert_eq!(decode_prefix(text.as_bytes()), (raw[..len].to_vec(), true), "{len} bytes");
		}
		// An invalid byte anywhere keeps exactly the bytes its whole quanta
		// before it decode to, plus what the symbols of its own quantum give.
		let text = STANDARD.encode(&raw[..48]);
		for at in 0..text.len() {
			let mut bad = text.clone().into_bytes();
			bad[at] = b'!';
			let kept = at / 4 * 3 + (at % 4).saturating_sub(1);
			assert_eq!(decode_prefix(&bad), (raw[..kept].to_vec(), false), "invalid at {at}");
		}
	}

	#[test]
	fn prefix_into_appends_to_what_the_vec_holds() {
		let raw: Vec<u8> = (0..100u8).map(|i| i.wrapping_mul(37)).collect();
		let check = |text: &[u8], want: &[u8], complete: bool| {
			let mut out = b"head".to_vec();
			assert_eq!(decode_prefix_into(text, &mut out), complete, "{text:?}");
			assert_eq!(&out[..4], b"head");
			assert_eq!(&out[4..], want, "{text:?}");
		};
		for len in 0..raw.len() {
			let padded = STANDARD.encode(&raw[..len]).into_bytes();
			check(&padded, &raw[..len], true);
			// Unpadded: every length mod 4 the encoder can produce.
			let bare: Vec<u8> = padded.iter().copied().filter(|&b| b != b'=').collect();
			check(&bare, &raw[..len], true);
			// An invalid byte mid-chunk keeps its whole quanta before it.
			for at in 0..bare.len() {
				let mut bad = padded.clone();
				bad[at] = b'!';
				let kept = at / 4 * 3 + (at % 4).saturating_sub(1);
				check(&bad, &raw[..kept], false);
			}
		}
		check(b"=", b"", false);
		check(b"Y=Jj", b"", false);
		check(b"YWI=x", b"ab", false);
		check(b"YWJj====", b"abc", false);
		check(b"Y", b"", false);
		check(b"YWJjZ", b"abc", false);
	}

	#[test]
	fn prefix_into_fills_a_reserved_buffer_without_growing_it() {
		let raw: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
		let mut out = Vec::with_capacity(raw.len());
		for chunk in raw.chunks(96) {
			assert!(decode_prefix_into(STANDARD.encode(chunk).as_bytes(), &mut out));
		}
		assert_eq!(out, raw);
		assert_eq!(out.capacity(), raw.len());
	}

	#[test]
	fn head_decodes_only_the_bytes_asked_for() {
		let raw: Vec<u8> = (0..=255).collect();
		let text = STANDARD.encode(&raw).replace('A', "A\n");
		assert_eq!(decode_head(text.as_bytes(), 24).unwrap(), raw[..24]);
		assert_eq!(decode_head(b"YWI", 24).unwrap(), b"ab");
		// Junk past the head is never read.
		assert_eq!(decode_head(b"YWJjZGVm!!", 4).unwrap(), b"abcd");
		assert_eq!(decode_head(b"YW!j", 3), None);
		for len in [(usize::MAX / 4) * 3 + 1, usize::MAX] {
			assert_eq!(decode_head(b"SGVsbG8=", len).as_deref(), Some(&b"Hello"[..]));
			assert_eq!(decode_head(b"SGVs\nbG8=", len).as_deref(), Some(&b"Hello"[..]));
			assert_eq!(decode_head(b"YW!j", len), None);
		}
	}

	#[test]
	fn decoder_carries_partial_quanta_and_resets_on_bad_chunks() {
		let mut d = Decoder::default();
		assert_eq!(d.feed(b"aGVsbG").unwrap(), b"hel");
		assert!(!d.carry.is_empty());
		assert_eq!(d.feed(b"8=").unwrap(), b"lo");
		// After padding, new data decodes from a clean state.
		assert_eq!(d.feed(b"aGVs").unwrap(), b"hel");
		assert_eq!(d.feed(b"bG8=").unwrap(), b"lo");
		// Whitespace is not in the alphabet: the whole chunk is dropped.
		d.feed(b"aGVsbG").unwrap();
		assert_eq!(d.feed(b"8=\n"), None);
		assert!(d.carry.is_empty(), "a failed chunk drops the partial quantum");
		assert_eq!(d.feed(b"\xff\xff"), None);
		assert_eq!(d.feed(b"aGVsbG8=").unwrap(), b"hello");
		// Padding may close a quantum split across chunks.
		assert_eq!(d.feed(b"aGVsbG8").unwrap(), b"hel");
		assert_eq!(d.feed(b"=").unwrap(), b"lo");
		assert_eq!(d.feed(b"YWJjZA=").unwrap(), b"abc");
		assert_eq!(d.feed(b"=").unwrap(), b"d");
		// Misplaced padding in a partial quantum fails once the quantum is
		// whole, not before: the whole quanta ahead of it still decode.
		assert_eq!(d.feed(b"YWJjZ=").unwrap(), b"abc");
		assert_eq!(d.feed(b"=="), None);
	}
}
