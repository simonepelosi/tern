from __future__ import annotations

import pytest

from tern_sdk.keys import Key, KeyDecoder


def decode(data: bytes) -> list[Key]:
    d = KeyDecoder()
    return d.feed(data) + d.flush()


@pytest.mark.parametrize(
    ("seq", "want"),
    [
        # Shifted subparameter and US shift table for digits and punctuation.
        (b"\x1b[49;2u", Key(name="!", text="!", shift=True)),
        (b"\x1b[49:33;2u", Key(name="!", text="!", shift=True)),
        (b"\x1b[47;2u", Key(name="?", text="?", shift=True)),
        (b"\x1b[97;2u", Key(name="a", text="A", shift=True)),
        (b"\x1b[97:65;2u", Key(name="a", text="A", shift=True)),
        (b"\x1b[65u", Key(name="a", text="A")),
        # Associated text wins, including on named keys; empty fields fall back.
        (b"\x1b[97;1;98u", Key(name="b", text="b")),
        (b"\x1b[97;1;104:105u", Key(name="a", text="hi")),
        (b"\x1b[97;1;u", Key(name="a", text="a")),
        (b"\x1b[13;5;13u", Key(name="enter", ctrl=True)),
        (b"\x1b[97;1:2u", Key(name="a", text="a")),
        # Control/Alt/Meta/Super suppress derived text; locks do not.
        (b"\x1b[97;5u", Key(name="a", ctrl=True)),
        (b"\x1b[97;3u", Key(name="a", alt=True)),
        (b"\x1b[97;9u", Key(name="a", meta=True)),
        (b"\x1b[97;17u", Key(name="a")),
        (b"\x1b[97;33u", Key(name="a", meta=True)),
        (b"\x1b[97;65u", Key(name="a", text="a")),
        (b"\x1b[97;129u", Key(name="a", text="a")),
        # Keypad characters and named functional keys.
        (b"\x1b[57399u", Key(name="0", text="0")),
        (b"\x1b[57400;5u", Key(name="1", ctrl=True)),
        (b"\x1b[57409u", Key(name=".", text=".")),
        (b"\x1b[57414u", Key(name="enter")),
        (b"\x1b[57415u", Key(name="=", text="=")),
        (b"\x1b[57416u", Key(name=",", text=",")),
        (b"\x1b[57417u", Key(name="left")),
        (b"\x1b[27u", Key(name="escape")),
        (b"\x1b[13u", Key(name="enter")),
        (b"\x1b[9u", Key(name="tab")),
        (b"\x1b[127u", Key(name="backspace")),
        (b"\x1b[8u", Key(name="backspace")),
        (b"\x1b[57358u", Key(name="caps_lock")),
        (b"\x1b[57376u", Key(name="f13")),
        (b"\x1b[57398u", Key(name="f35")),
        # Lowercase folding and space.
        (b"\x1b[223u", Key(name="ß", text="ß")),
        (b"\x1b[223;2u", Key(name="ß", text="ß", shift=True)),
        (b"\x1b[233:201;2u", Key(name="é", text="É", shift=True)),
        (b"\x1b[32u", Key(name="space", text=" ")),
        (b"\x1b[32;2u", Key(name="space", text=" ", shift=True)),
        # Invalid subparameters fall back to base behavior.
        (b"\x1b[97:55296;2u", Key(name="a", text="A", shift=True)),
        (b"\x1b[97:27;2u", Key(name="a", text="A", shift=True)),
        (b"\x1b[49:127;2u", Key(name="!", text="!", shift=True)),
        (b"\x1b[47:155;2u", Key(name="?", text="?", shift=True)),
        (b"\x1b[97;1;55296u", Key(name="a", text="a")),
        # Shift on non-ASCII letters uppercases to one code point (never expanding).
        (b"\x1b[233;2u", Key(name="é", text="É", shift=True)),
        (b"\x1b[241;2u", Key(name="ñ", text="Ñ", shift=True)),
        (b"\x1b[1092;2u", Key(name="ф", text="Ф", shift=True)),
        # Keyless associated text from input methods; missing or control-only text drops.
        (b"\x1b[0;;228u", Key(name="ä", text="ä")),
        (b"\x1b[0;;20320:22909u", Key(name="你", text="你好")),
        # Control codes in associated text are filtered, never becoming key names or text.
        (b"\x1b[97;5;1u", Key(name="a", ctrl=True)),
        (b"\x1b[97;1;0u", Key(name="a", text="a")),
        (b"\x1b[127;1;127u", Key(name="backspace")),
        # Shifted keypad keys keep their unshifted keypad character.
        (b"\x1b[57399;2u", Key(name="0", text="0", shift=True)),
        (b"\x1b[57415;2u", Key(name="=", text="=", shift=True)),
        (b"\x1b[57416;2u", Key(name=",", text=",", shift=True)),
        # Associated text is preserved on F-keys too.
        (b"\x1b[57376;1;120u", Key(name="f13", text="x")),
        # Lock modifiers keep shift=False and associated text is not renamed by case.
        (b"\x1b[97;65;65u", Key(name="a", text="A")),
        # Zero-padded modifyOtherKeys code 27 matches unpadded form.
        (b"\x1b[027;2;65~", Key(name="a", text="A", shift=True)),
    ],
)
def test_kitty_sequences_and_byte_splits(seq: bytes, want: Key) -> None:
    assert decode(seq) == [want]
    for split in range(1, len(seq)):
        d = KeyDecoder()
        assert d.feed(seq[:split]) + d.feed(seq[split:]) + d.flush() == [want], f"split {split}"


@pytest.mark.parametrize(
    "seq",
    [
        b"\x1b[97;1:3u",
        b"\x1b[97;1:3:1u",
        b"\x1b[57344u",
        b"\x1b[55296u",
        b"\x1b[1114112u",
        b"\x1b[128u",
        b"\x1b[97;1:03u",
        b"\x1b[1;1:03A",
        b"\x1b[1;1:3:1A",
        b"\x1b[3;1:03~",
        b"\x1b[1;1:03~",
        b"\x1b[0u",
        b"\x1b[0;1u",
        b"\x1b[0;;1u",
    ],
)
def test_kitty_dropped_sequences_and_splits(seq: bytes) -> None:
    assert decode(seq) == []
    for split in range(1, len(seq)):
        d = KeyDecoder()
        assert d.feed(seq[:split]) + d.feed(seq[split:]) + d.flush() == [], f"split {split}"


def test_kitty_huge_associated_and_event_numbers_do_not_raise() -> None:
    huge = b"9" * 5000
    many_zeros_release = b"0" * 5000 + b"3"
    zero_padded_assoc = b"0" * 5000 + b"65:66"

    for seq in (
        b"\x1b[97;1;" + huge + b"u",
        b"\x1b[97;1:" + huge + b"u",
        b"\x1b[97;1;" + zero_padded_assoc + b"u",
    ):
        d = KeyDecoder()
        assert d.feed(seq) == [Key(name="a", text="AB" if seq.endswith(b":66u") else "a")]

    release = b"\x1b[97;1:" + many_zeros_release + b"u"
    assert KeyDecoder().feed(release) == []


def test_kitty_huge_code_shifted_mods_and_tilde_numbers_do_not_raise() -> None:
    huge = b"9" * 5000
    zeros = b"0" * 5000

    for seq in (
        b"\x1b[" + huge + b"u",
        b"\x1b[" + huge + b";2u",
        b"\x1b[97;" + huge + b"u",
        b"\x1b[" + huge + b"~",
    ):
        d = KeyDecoder()
        assert d.feed(seq) == [], seq[:16]
        assert d.feed(b"\x1b[97u") == [Key(name="a", text="a")]

    for seq, want in [
        (b"\x1b[" + zeros + b"97;2u", Key(name="a", text="A", shift=True)),
        (b"\x1b[97:" + zeros + b"65;2u", Key(name="a", text="A", shift=True)),
        (b"\x1b[97;" + zeros + b"2u", Key(name="a", text="A", shift=True)),
        (b"\x1b[97:" + huge + b";2u", Key(name="a", text="A", shift=True)),
        (b"\x1b[97;2:" + huge + b"u", Key(name="a", text="A", shift=True)),
    ]:
        assert KeyDecoder().feed(seq) == [want], seq[:24]
