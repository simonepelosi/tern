//! Kitty `CSI u` decoding: shifted subparameters, associated text, keypads,
//! modifier gating, release events and codepoint guards.

use tern_sdk::keys::{Decoder, Key};

fn decode_all(bytes: &[u8]) -> Vec<Key> {
	let mut d = Decoder::new();
	let mut out = d.feed(bytes);
	out.extend(d.flush());
	out
}

fn assert_splits(bytes: &[u8], want: &[Key]) {
	assert_eq!(decode_all(bytes), want, "whole buffer {bytes:?}");
	for split in 1..bytes.len() {
		let mut d = Decoder::new();
		let mut got = d.feed(&bytes[..split]);
		got.extend(d.feed(&bytes[split..]));
		got.extend(d.flush());
		assert_eq!(got, want, "split {split} of {bytes:?}");
	}
}

fn k(name: &str, text: Option<&str>) -> Key {
	Key { text: text.map(str::to_owned), ..Key::named(name) }
}

#[test]
fn shifted_subparameter_and_us_punctuation() {
	for (seq, want) in [
		(&b"\x1b[49;2u"[..], Key { shift: true, ..k("!", Some("!")) }),
		(b"\x1b[49:33;2u", Key { shift: true, ..k("!", Some("!")) }),
		(b"\x1b[49:64;2u", Key { shift: true, ..k("@", Some("@")) }),
		(b"\x1b[49:13;2u", Key { shift: true, ..k("!", Some("!")) }),
		(b"\x1b[49:133;2u", Key { shift: true, ..k("!", Some("!")) }),
		(b"\x1b[47;2u", Key { shift: true, ..k("?", Some("?")) }),
		(b"\x1b[97;2u", Key { shift: true, ..k("a", Some("A")) }),
		(b"\x1b[97:65;2u", Key { shift: true, ..k("a", Some("A")) }),
		// Shift comes from the modifier bits, not from the codepoint's case.
		(b"\x1b[65u", k("a", Some("A"))),
	] {
		assert_splits(seq, &[want]);
	}
}

#[test]
fn associated_text_wins_and_named_keys_keep_it() {
	for (seq, want) in [
		(&b"\x1b[97;1;98u"[..], k("b", Some("b"))),
		(b"\x1b[97;1;104:105u", k("a", Some("hi"))),
		(b"\x1b[97;3;229u", Key { alt: true, ..k("å", Some("å")) }),
		// Omitted text subparameter falls back to the base character.
		(b"\x1b[97;1;u", k("a", Some("a"))),
		// Explicit NUL (and other C0 controls) are filtered out of text, so
		// they too fall back to `a` and never produce a NUL name or text.
		(b"\x1b[97;1;0u", k("a", Some("a"))),
		(b"\x1b[97;1;27u", k("a", Some("a"))),
		// C1 controls (0x7f..=0x9f) are filtered as well.
		(b"\x1b[97;1;133u", k("a", Some("a"))),
		// Multi-codepoint associated text keeps every printable character.
		(b"\x1b[97;1;120:121u", k("a", Some("xy"))),
		// Named keys drop control payloads rather than typing them.
		(b"\x1b[13;5;13u", Key { ctrl: true, ..k("enter", None) }),
		(b"\x1b[57376;1;120u", k("f13", Some("x"))),
		(b"\x1b[97;1:2u", k("a", Some("a"))),
	] {
		assert_splits(seq, &[want]);
	}
}

#[test]
fn modifier_bits_gate_derived_text_but_locks_do_not() {
	for (seq, want) in [
		(&b"\x1b[97;5u"[..], Key { ctrl: true, ..k("a", None) }),
		(b"\x1b[97;3u", Key { alt: true, ..k("a", None) }),
		(b"\x1b[97;9u", Key { meta: true, ..k("a", None) }),
		(b"\x1b[97;17u", k("a", None)),
		(b"\x1b[97;33u", Key { meta: true, ..k("a", None) }),
		(b"\x1b[97;65u", k("a", Some("a"))),
		(b"\x1b[97;129u", k("a", Some("a"))),
	] {
		assert_splits(seq, &[want]);
	}
}

#[test]
fn keypad_characters_and_named_functional_keys() {
	for (seq, want) in [
		(&b"\x1b[57399u"[..], k("0", Some("0"))),
		(b"\x1b[57400;5u", Key { ctrl: true, ..k("1", None) }),
		(b"\x1b[57409u", k(".", Some("."))),
		(b"\x1b[57414u", k("enter", None)),
		(b"\x1b[57415u", k("=", Some("="))),
		(b"\x1b[57416u", k(",", Some(","))),
		// Shift on keypad keys keeps their own name and default text, never
		// the main US keyboard's shifted symbol (which would turn `=` into
		// keypad Add `+` or `,` into `<`); explicit associated text still wins.
		(b"\x1b[57415;2u", Key { shift: true, ..k("=", Some("=")) }),
		(b"\x1b[57416;2u", Key { shift: true, ..k(",", Some(",")) }),
		(b"\x1b[57399;2u", Key { shift: true, ..k("0", Some("0")) }),
		(b"\x1b[57415;2;43u", Key { shift: true, ..k("+", Some("+")) }),
		(b"\x1b[57417u", k("left", None)),
		(b"\x1b[27u", k("escape", None)),
		(b"\x1b[13u", k("enter", None)),
		(b"\x1b[9u", k("tab", None)),
		(b"\x1b[127u", k("backspace", None)),
		(b"\x1b[8u", k("backspace", None)),
		(b"\x1b[57358u", k("caps_lock", None)),
		(b"\x1b[57376u", k("f13", None)),
		(b"\x1b[57398u", k("f35", None)),
	] {
		assert_splits(seq, &[want]);
	}
	assert!(decode_all(b"\x1b[57415;2u")[0].is("shift+="));
	assert!(decode_all(b"\x1b[57416;2u")[0].is("shift+,"));
	assert!(decode_all(b"\x1b[57399;2u")[0].is("shift+0"));
}

#[test]
fn text_only_code_zero_reports_decode_and_empty_ones_drop() {
	for (seq, want) in [
		(&b"\x1b[0;;229u"[..], k("å", Some("å"))),
		(b"\x1b[0;;228u", k("ä", Some("ä"))),
		(b"\x1b[0;1;120:121u", k("x", Some("xy"))),
	] {
		assert_splits(seq, &[want]);
		let got = decode_all(seq);
		assert!(!got[0].name.is_empty() && !got[0].name.contains('\0'));
	}
	for seq in [&b"\x1b[0u"[..], b"\x1b[0;1u", b"\x1b[0;;0u", b"\x1b[0;;1u"] {
		assert_splits(seq, &[]);
	}
}

#[test]
fn associated_text_never_invents_shift() {
	for (seq, want) in [
		// Caps Lock modifier (65 = 1 + 64) with explicit uppercase text.
		(&b"\x1b[97;65;65u"[..], k("a", Some("A"))),
		// Control with a C0 associated text codepoint drops the control text.
		(b"\x1b[97;5;1u", Key { ctrl: true, ..k("a", None) }),
	] {
		assert_splits(seq, &[want]);
	}
	let caps_upper = decode_all(b"\x1b[97;65;65u");
	assert!(!caps_upper[0].shift);
	assert!(caps_upper[0].is("a"));
	assert!(!caps_upper[0].is("shift+a"));
	assert_eq!(caps_upper[0].text.as_deref(), Some("A"));
	let ctrl_assoc = decode_all(b"\x1b[97;5;1u");
	assert_eq!(ctrl_assoc[0].name, "a");
	assert_eq!(ctrl_assoc[0].text, None);
}

#[test]
fn releases_guards_and_invalid_subparameters() {
	for seq in [
		&b"\x1b[97;1:3u"[..],
		b"\x1b[97;1:3:1u",
		b"\x1b[57344u",
		b"\x1b[55296u",
		b"\x1b[1114112u",
		b"\x1b[128u",
		b"\x1b[13;4294967296u",
		b"\x1b[27;4294967296;13~",
		b"\x1b[1 A",
	] {
		assert_splits(seq, &[]);
	}
	assert_splits(b"\x1b[97:55296;2u", &[Key { shift: true, ..k("a", Some("A")) }]);
	assert_splits(b"\x1b[97;1;55296u", &[k("a", Some("a"))]);
}

#[test]
fn lowercase_folding_and_space_text() {
	assert_splits(b"\x1b[223u", &[k("ß", Some("ß"))]);
	assert_splits(b"\x1b[223;2u", &[Key { shift: true, ..k("ß", Some("ß")) }]);
	assert_splits(b"\x1b[233:201;2u", &[Key { shift: true, ..k("é", Some("É")) }]);
	assert_splits(b"\x1b[233;2u", &[Key { shift: true, ..k("é", Some("É")) }]);
	assert_splits(b"\x1b[1092;2u", &[Key { shift: true, ..k("ф", Some("Ф")) }]);
	assert_splits(b"\x1b[32u", &[k("space", Some(" "))]);
	assert_splits(b"\x1b[32;2u", &[Key { shift: true, ..k("space", Some(" ")) }]);
}
