"""Key decoder: turns the key bytes the input parser passes through into keys
named as in Tern's plugin API."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Final

from .input import csi_final
from .wire import Json


@dataclass(frozen=True, slots=True)
class Key:
    """One key press: its name, the text it types and the modifiers held.

    `name` is a lowercase character (`"a"`, `"é"`), `"space"`, a named key
    (`"enter"`, `"up"`, `"f5"`, …) or `"paste"` with the pasted `text`.
    """

    name: str
    text: str | None = None
    ctrl: bool = False
    alt: bool = False
    shift: bool = False
    meta: bool = False

    def to_json(self) -> dict[str, Json]:
        """The key as JSON: `text` only when present, modifiers only when held."""
        out: dict[str, Json] = {"name": self.name}
        if self.text is not None:
            out["text"] = self.text
        for mod in ("ctrl", "alt", "shift", "meta"):
            if getattr(self, mod):
                out[mod] = True
        return out


_PASTE_START: Final = b"\x1b[200~"
_PASTE_END: Final = b"\x1b[201~"

_CSI_LETTER: Final = {
    "A": "up", "B": "down", "C": "right", "D": "left", "E": "begin", "H": "home", "F": "end",
    "P": "f1", "Q": "f2", "R": "f3", "S": "f4",
}  # fmt: skip
_F3_MODS: Final = frozenset(str(m) for m in range(2, 17))
_TILDE: Final = {
    1: "home", 2: "insert", 3: "delete", 4: "end", 5: "page_up", 6: "page_down", 7: "home",
    8: "end", 11: "f1", 12: "f2", 13: "f3", 14: "f4", 15: "f5", 17: "f6", 18: "f7", 19: "f8",
    20: "f9", 21: "f10", 23: "f11", 24: "f12", 25: "f13", 26: "f14", 28: "f15", 29: "menu",
    31: "f17", 32: "f18", 33: "f19", 34: "f20",
}  # fmt: skip
_KITTY: Final = {
    9: "tab", 13: "enter", 27: "escape", 127: "backspace", 8: "backspace",
    57358: "caps_lock", 57359: "scroll_lock", 57360: "num_lock", 57361: "print_screen",
    57362: "pause", 57363: "menu", 57414: "enter", 57417: "left", 57418: "right", 57419: "up",
    57420: "down", 57421: "page_up", 57422: "page_down", 57423: "home", 57424: "end",
    57425: "insert", 57426: "delete", 57427: "begin",
}  # fmt: skip
_KEYPAD_TEXT: Final = {
    **{57399 + d: str(d) for d in range(10)},
    57409: ".", 57410: "/", 57411: "*", 57412: "-", 57413: "+", 57415: "=", 57416: ",",
}  # fmt: skip
_US_SHIFT: Final = {
    "1": "!", "2": "@", "3": "#", "4": "$", "5": "%", "6": "^", "7": "&", "8": "*", "9": "(", "0": ")",
    "-": "_", "=": "+", "[": "{", "]": "}", "\\": "|", ";": ":", "'": '"', ",": "<", ".": ">", "/": "?", "`": "~",
}  # fmt: skip


def _us_shift(base: str) -> str:
    """The character Shift gives on a US layout, else a single-code-point uppercase."""
    mapped = _US_SHIFT.get(base)
    if mapped is not None:
        return mapped
    upper = base.upper()
    return upper if len(upper) == 1 else base


def _mods(param: str) -> tuple[bool, bool, bool, bool, int] | None:
    """`(shift, alt, ctrl, meta, bits)` for a press or repeat, never a kitty release."""
    if not param:
        return False, False, False, False, 0
    head, _, event = param.partition(":")
    n = _uint(head, 10)
    ev_head = event.partition(":")[0]
    if n is None or (_digits(ev_head) and ev_head.lstrip("0") == "3"):
        return None
    m = max(n - 1, 0)
    return bool(m & 1), bool(m & 2), bool(m & 4), bool(m & 8 or m & 32), m


def _char_key(ch: str) -> Key:
    """The key typing the printable character `ch`."""
    if ch == " ":
        return Key("space", " ")
    lower = ch.lower()
    return Key(lower if len(lower) == 1 else ch, ch, shift=ch != lower)


def _control_key(c: int) -> Key:
    """The key for C0 control byte `c` (or DEL)."""
    if c in (0x0D, 0x0A):
        return Key("enter")
    if c == 0x09:
        return Key("tab")
    if c in (0x7F, 0x08):
        return Key("backspace", ctrl=c == 0x08)
    if c == 0x1B:
        return Key("escape")
    if c == 0x00:
        return Key("space", ctrl=True)
    if c <= 0x1A:
        return Key(chr(c + 0x60), ctrl=True)
    return Key(chr(c + 0x40), ctrl=True)


def _with_alt(key: Key) -> Key:
    return Key(key.name, None, key.ctrl, True, key.shift, key.meta)


def _other_key(code: int, mods: tuple[bool, bool, bool, bool]) -> Key | None:
    """The key of a `modifyOtherKeys` sequence (`CSI 27;mods;code ~`)."""
    shift, alt, ctrl, meta = mods
    named = {27: "escape", 13: "enter", 9: "tab", 8: "backspace", 127: "backspace"}.get(code)
    if named is not None:
        return Key(named, ctrl=ctrl, alt=alt, shift=shift, meta=meta)
    if code == 32:
        text = None if (ctrl or alt or meta) else " "
        return Key("space", text, ctrl=ctrl, alt=alt, shift=shift, meta=meta)
    if code < 32 or 0x7F <= code < 0xA0 or code > 0x10FFFF:
        return None
    if 0xD800 <= code <= 0xDFFF or 57344 <= code <= 57454:
        return None
    ch = chr(code)
    lower = ch.lower()
    shift = shift or ch != lower
    name = lower if len(lower) == 1 else ch
    if ctrl or alt or meta:
        return Key(name, ctrl=ctrl, alt=alt, shift=shift, meta=meta)
    text = ch.upper() if shift else ch
    return Key(name, text, shift=shift)


def _csi(seq: str) -> Key | None:
    """Decodes the body of a CSI sequence (between `ESC [` and its end)."""
    final, body = seq[-1], seq[:-1]
    if body[:1] in ("?", "<", ">", "="):
        return None
    params = body.split(";") if body else []
    # `CSI row;col R` is a cursor report, except tmux's modified F3, `CSI 1;mods R`.
    if final == "R" and not (len(params) == 2 and params[0] == "1" and params[1] in _F3_MODS):
        return None
    if final in _CSI_LETTER or final == "Z":
        mods = _mods(params[1]) if len(params) > 1 else _mods("")
        if mods is None:
            return None
        shift, alt, ctrl, meta, _ = mods
        if final == "Z":
            return Key("tab", shift=True, alt=alt, ctrl=ctrl, meta=meta)
        return Key(_CSI_LETTER[final], ctrl=ctrl, alt=alt, shift=shift, meta=meta)
    if final == "~":
        if not params:
            return None
        code = _uint(params[0])
        mods = _mods(params[1]) if len(params) > 1 else _mods("")
        if code is None or mods is None:
            return None
        shift, alt, ctrl, meta, _ = mods
        if code == 27:
            char_code = _uint(params[2]) if len(params) > 2 else None
            if char_code is None:
                return None
            return _other_key(char_code, (shift, alt, ctrl, meta))
        name = _TILDE.get(code)
        if name is None:
            return None
        return Key(name, ctrl=ctrl, alt=alt, shift=shift, meta=meta)
    if final == "u":
        return _kitty(params)
    return None


def _digits(s: str) -> bool:
    return bool(s) and s.isascii() and s.isdigit()


def _uint(s: str, max_digits: int = 7) -> int | None:
    """Non-negative ASCII decimal bounded to `max_digits` significant digits, or `None`."""
    if not _digits(s):
        return None
    digits = s.lstrip("0") or "0"
    if len(digits) > max_digits:
        return None
    return int(digits)


def _kitty_text_code(cp: int) -> bool:
    return 0x20 <= cp <= 0x10FFFF and not 0x7F <= cp <= 0x9F and not 0xD800 <= cp <= 0xDFFF


def _kitty_assoc(param: str) -> str | None:
    """The associated text of a kitty key, or `None` when it has no valid character."""
    chars: list[str] = []
    for part in param.split(":"):
        cp = _uint(part)
        if cp is not None and _kitty_text_code(cp):
            chars.append(chr(cp))
    text = "".join(chars)
    return text or None


def _kitty_char(ch: str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> Key:
    """A kitty key typing single character `ch` under its lowercase name."""
    if ch == " ":
        return Key("space", ch, ctrl=ctrl, alt=alt, shift=shift, meta=meta)
    lower = ch.lower()
    name = lower if len(lower) == 1 else ch
    return Key(name, ch, ctrl=ctrl, alt=alt, shift=shift, meta=meta)


def _kitty(params: list[str]) -> Key | None:
    """Decodes a kitty `CSI code[:shifted][;mods[:event]][;text] u` key."""
    if not params:
        return None
    codes = params[0].split(":")
    code = _uint(codes[0])
    if code is None:
        return None
    shifted: int | None = None
    if len(codes) > 1:
        sc = _uint(codes[1])
        if sc is not None and _kitty_text_code(sc):
            shifted = sc
    parsed_mods = _mods(params[1] if len(params) > 1 else "")
    if parsed_mods is None:
        return None
    shift, alt, ctrl, meta, bits = parsed_mods
    assoc = _kitty_assoc(params[2]) if len(params) > 2 else None
    name = _KITTY.get(code)
    if name is not None:
        return Key(name, assoc, ctrl=ctrl, alt=alt, shift=shift, meta=meta)
    if 57376 <= code <= 57398:
        return Key(f"f{code - 57376 + 13}", assoc, ctrl=ctrl, alt=alt, shift=shift, meta=meta)
    keypad = _KEYPAD_TEXT.get(code)
    if keypad is not None:
        base = keypad
        fallback = keypad
    else:
        if code == 0:
            if assoc is None:
                return None
            bk = _kitty_char(assoc[0], ctrl, alt, shift, meta)
            if len(assoc) == 1:
                return bk
            return Key(bk.name, assoc, ctrl=ctrl, alt=alt, shift=shift, meta=meta)
        if 57344 <= code <= 57454 or not _kitty_text_code(code):
            return None
        base = chr(code)
        fallback = (chr(shifted) if shifted is not None else _us_shift(base)) if shift else base
    typed = assoc
    if typed is None and bits & 62 == 0:
        typed = fallback
    if typed is not None and len(typed) == 1:
        return _kitty_char(typed, ctrl, alt, shift, meta)
    bk = _kitty_char(base, ctrl, alt, shift, meta)
    return Key(bk.name, typed, ctrl=ctrl, alt=alt, shift=shift, meta=meta)


class KeyDecoder:
    """Turns key bytes into keys: legacy xterm input, kitty `CSI u` keys and
    bracketed paste. Incomplete sequences are held until more bytes arrive or
    `flush` drops them (a lone ESC is then Escape); unknown sequences are
    dropped, and a paste always waits for its end."""

    def __init__(self) -> None:
        self._buf = bytearray()
        self._paste: bytearray | None = None
        self._resume = 0  # where the scan for the end of a held CSI resumes

    @property
    def pending(self) -> bool:
        """Whether bytes are held waiting for more input."""
        return bool(self._buf) or self._paste is not None

    def feed(self, data: bytes) -> list[Key]:
        """Decodes `data`, returning the keys it completes."""
        self._buf += data
        return self._run(final=False)

    def flush(self) -> list[Key]:
        """Releases held bytes: a lone ESC is Escape."""
        return self._run(final=True)

    def _run(self, *, final: bool) -> list[Key]:
        buf = self._buf
        out: list[Key] = []
        i = 0
        n = len(buf)
        while i < n:
            if self._paste is not None:
                j = buf.find(_PASTE_END, i)
                if j < 0:
                    keep = _partial_suffix(buf, i, _PASTE_END)
                    self._paste += buf[i : n - keep]
                    i = n - keep
                    break
                self._paste += buf[i:j]
                out.append(Key("paste", self._paste.decode("utf-8", "replace")))
                self._paste = None
                i = j + len(_PASTE_END)
                continue
            key, used = self._one(buf, i, final)
            if used == 0:
                self._resume = max(self._resume - i, 0)
                break
            self._resume = 0
            if key is not None:
                out.append(key)
            i += used
        del buf[:i]
        return out

    def _one(self, buf: bytearray, i: int, final: bool) -> tuple[Key | None, int]:
        """The key at `i` and the bytes it takes; 0 bytes means wait for more."""
        n = len(buf)
        c = buf[i]
        if c != 0x1B:
            return _plain(buf, i, final)
        if i + 1 >= n:
            return (Key("escape"), 1) if final else (None, 0)
        nxt = buf[i + 1]
        if nxt == 0x5B:  # CSI
            j = csi_final(buf, max(i + 2, self._resume))
            if j >= n:
                self._resume = j
                return (None, n - i) if final else (None, 0)
            if not 0x40 <= buf[j] <= 0x7E:
                return None, j - i
            seq = bytes(buf[i : j + 1])
            if seq == _PASTE_START:
                self._paste = bytearray()
                return None, j + 1 - i
            return _csi(seq[2:].decode("ascii")), j + 1 - i
        if nxt == 0x4F:  # SS3
            if i + 2 >= n:
                return (None, n - i) if final else (None, 0)
            ch = chr(buf[i + 2])
            name = "enter" if ch == "M" else _CSI_LETTER.get(ch)
            return (Key(name) if name else None), 3
        if nxt == 0x1B:
            if i + 2 >= n:
                return (Key("escape", alt=True), 2) if final else (None, 0)
            if buf[i + 2] in (0x5B, 0x4F):
                # One non-final call decodes a complete sequence once. On flush a
                # bare introducer is Alt+Escape and a literal `[`/`O`; a sequence
                # cut in its parameters is dropped, not typed.
                key, used = self._one(buf, i + 1, False)
                if used == 0:
                    if not final:
                        return None, 0
                    return (Key("escape", alt=True), 2) if n == i + 3 else (None, n - i)
                return (_with_alt(key) if key is not None else None), used + 1
            return Key("escape", alt=True), 2
        key, used = _plain(buf, i + 1, final)
        if used == 0:
            return None, 0
        return (_with_alt(key) if key is not None else None), used + 1


def _plain(buf: bytearray, i: int, final: bool) -> tuple[Key | None, int]:
    """A control byte or one UTF-8 character at `i`."""
    c = buf[i]
    if c < 0x20 or c == 0x7F:
        return _control_key(c), 1
    if c < 0x80:
        return _char_key(chr(c)), 1
    size = 2 if c >> 5 == 0b110 else 3 if c >> 4 == 0b1110 else 4 if c >> 3 == 0b11110 else 0
    if size == 0:
        return None, 1
    if i + size > len(buf):
        return (None, len(buf) - i) if final else (None, 0)
    try:
        ch = bytes(buf[i : i + size]).decode("utf-8")
    except UnicodeDecodeError:
        return None, 1
    return _char_key(ch), size


def _partial_suffix(buf: bytearray, start: int, needle: bytes) -> int:
    """Length of the longest suffix of `buf` (from `start`) that begins `needle`."""
    n = len(buf)
    for k in range(max(start, n - len(needle) + 1), n):
        if needle.startswith(bytes(buf[k:])):
            return n - k
    return 0
