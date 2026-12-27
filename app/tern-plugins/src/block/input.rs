//! What a plugin block's pane sends its program: TSP events (`ESC _
//! tsp;e;<json> ESC \`), kitty keyboard protocol keys (`CSI … u`) and
//! legacy key bytes, decoded into [`Input`]s for the block's Lua.
//!
//! [`LuaLink`] is the block's `stencil_term::Link`: it decodes on the
//! caller's thread and routes through the runtime's [`Router`], so the
//! worker that serves the block after a reload takes its input.

#[cfg(hosts)]
use std::sync::Arc;

#[cfg(hosts)]
use parking_lot::Mutex;
use serde_json::Value;

#[cfg(hosts)]
use crate::host::{In, Router};

/// Largest escape sequence held back waiting for its end (a TSP event may
/// be large; omp's input buffer holds 16 MiB).
const PENDING_MAX: usize = 16 << 20;
/// Longest CSI or SS3 sequence; anything longer is dropped.
const CSI_MAX: usize = 64;

/// A key press, as Lua sees it: `{name, text?, ctrl, alt, shift, meta}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Key {
	/// `"a"`, `"+"`, `"enter"`, `"up"`, `"f5"`, `"space"`, `"paste"`, …
	pub name:  String,
	/// The text the key types, when it types any.
	pub text:  Option<String>,
	/// Ctrl held.
	pub ctrl:  bool,
	/// Alt/Option held.
	pub alt:   bool,
	/// Shift held.
	pub shift: bool,
	/// Cmd/Super (or Meta) held.
	pub meta:  bool,
}

impl Key {
	/// A key named `name` without modifiers or text.
	fn named(name: &str) -> Self {
		Self { name: name.to_owned(), ..Self::default() }
	}

	/// The key typing `c`.
	fn typing(c: char) -> Self {
		if c == ' ' {
			return Self { text: Some(" ".into()), ..Self::named("space") };
		}
		let lower: String = c.to_lowercase().collect();
		let shift = lower != c.to_string();
		Self { name: lower, text: Some(c.to_string()), shift, ..Self::default() }
	}

	/// With the modifiers of a key's `mods` parameter.
	const fn with_mods(mut self, bits: u32) -> Self {
		self.shift |= bits & 1 != 0;
		self.alt |= bits & 2 != 0;
		self.ctrl |= bits & 4 != 0;
		self.meta |= bits & (8 | 32) != 0;
		self
	}
}

/// One decoded piece of a block's input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
	/// A key press.
	Key(Key),
	/// A terminal → program TSP event (`{"ev": …}`).
	Event(Value),
	/// A native canvas update carried on pane input.
	Canvas(Value),
}

/// Decodes a block's input stream; sequences split across writes are held
/// until their end arrives.
#[derive(Debug, Default)]
pub struct Decoder {
	/// The unfinished tail of the last write.
	pending: Vec<u8>,
}

impl Decoder {
	/// The inputs `bytes` complete.
	pub fn feed(&mut self, bytes: &[u8]) -> Vec<Input> {
		let mut buf = std::mem::take(&mut self.pending);
		buf.extend_from_slice(bytes);
		let mut out = Vec::new();
		let mut at = 0;
		while at < buf.len() {
			match step(&buf[at..]) {
				Step::Done(used, input) => {
					out.extend(input);
					at += used;
				},
				Step::More => {
					if buf.len() - at <= PENDING_MAX {
						self.pending = buf[at..].to_vec();
					}
					break;
				},
			}
		}
		out
	}
}

/// What one sequence at the start of a buffer is.
enum Step {
	/// It took this many bytes and gave this input (if any).
	Done(usize, Option<Input>),
	/// It isn't complete yet.
	More,
}

/// Decodes the sequence at the start of `buf` (not empty).
fn step(buf: &[u8]) -> Step {
	if buf[0] != 0x1b {
		return match char_at(buf) {
			Some((c, len)) => Step::Done(len, Some(Input::Key(legacy(c)))),
			None if buf.len() < 4 && utf8_lead(buf[0]) => Step::More,
			None => Step::Done(1, None),
		};
	}
	let Some(&next) = buf.get(1) else {
		// A lone ESC at the end of a write is the Escape key.
		return Step::Done(1, Some(Input::Key(Key::named("escape"))));
	};
	match next {
		b'_' => string(buf, 2, false).map_or(Step::More, |(body, used)| {
			let input = if let Some(json) = body.strip_prefix(b"tern-canvas;") {
				(json.len() <= super::canvas::CHANGE_MAX)
					.then(|| serde_json::from_slice::<Value>(json).ok())
					.flatten()
					.filter(Value::is_object)
					.map(Input::Canvas)
			} else {
				event(body, b"tsp;e;")
			};
			Step::Done(used, input)
		}),
		b']' => string(buf, 2, true)
			.map_or(Step::More, |(body, used)| Step::Done(used, event(body, b"877;tsp;e;"))),
		b'P' | b'^' | b'X' => {
			string(buf, 2, false).map_or(Step::More, |(_, used)| Step::Done(used, None))
		},
		b'[' => csi(buf),
		b'O' => match buf.get(2) {
			None => Step::More,
			Some(&f) => Step::Done(3, ss3(f).map(Input::Key)),
		},
		0x1b => Step::Done(2, Some(Input::Key(Key { alt: true, ..Key::named("escape") }))),
		_ => match char_at(&buf[1..]) {
			Some((c, len)) => Step::Done(1 + len, Some(Input::Key(Key { alt: true, ..legacy(c) }))),
			None if buf.len() < 5 && utf8_lead(next) => Step::More,
			None => Step::Done(2, None),
		},
	}
}

/// An APC/DCS/OSC string from `start`: its body and the bytes it takes,
/// `None` while unterminated. `bel` also ends it at BEL (OSC).
fn string(buf: &[u8], start: usize, bel: bool) -> Option<(&[u8], usize)> {
	let rest = &buf[start..];
	for (i, &b) in rest.iter().enumerate() {
		if b == 0x07 && bel {
			return Some((&rest[..i], start + i + 1));
		}
		if b == 0x1b && rest.get(i + 1) == Some(&b'\\') {
			return Some((&rest[..i], start + i + 2));
		}
	}
	None
}

/// The TSP event in string body `body` when it starts with `prefix`.
fn event(body: &[u8], prefix: &[u8]) -> Option<Input> {
	let json = body.strip_prefix(prefix)?;
	match serde_json::from_slice::<Value>(json) {
		Ok(value) if value.is_object() => Some(Input::Event(value)),
		_ => {
			tracing::debug!(bytes = json.len(), "malformed TSP event in block input");
			None
		},
	}
}

/// Whether `b` starts a multi-byte UTF-8 character.
const fn utf8_lead(b: u8) -> bool {
	b >= 0xc0
}

/// The UTF-8 character at the start of `buf` and its length.
fn char_at(buf: &[u8]) -> Option<(char, usize)> {
	let len = match buf[0] {
		0..=0x7f => 1,
		0xc0..=0xdf => 2,
		0xe0..=0xef => 3,
		0xf0..=0xf7 => 4,
		_ => return None,
	};
	let s = std::str::from_utf8(buf.get(..len)?).ok()?;
	s.chars().next().map(|c| (c, len))
}

/// The key a legacy byte (or character) stands for.
fn legacy(c: char) -> Key {
	let ctrl = |name: &str| Key { ctrl: true, ..Key::named(name) };
	match c {
		'\r' | '\n' => Key::named("enter"),
		'\t' => Key::named("tab"),
		'\x7f' => Key::named("backspace"),
		'\x08' => ctrl("backspace"),
		'\0' => ctrl("space"),
		'\x01'..='\x1a' => {
			let letter = char::from(b'a' - 1 + u8::try_from(c).unwrap_or(1));
			ctrl(&letter.to_string())
		},
		'\x1c' => ctrl("\\"),
		'\x1d' => ctrl("]"),
		'\x1e' => ctrl("^"),
		'\x1f' => ctrl("_"),
		c => Key::typing(c),
	}
}

/// An SS3 key (`ESC O <f>`).
fn ss3(f: u8) -> Option<Key> {
	Some(Key::named(match f {
		b'A' => "up",
		b'B' => "down",
		b'C' => "right",
		b'D' => "left",
		b'H' => "home",
		b'F' => "end",
		b'E' => "begin",
		b'M' => "enter",
		b'P' => "f1",
		b'Q' => "f2",
		b'R' => "f3",
		b'S' => "f4",
		_ => return None,
	}))
}

/// A CSI sequence: kitty `CSI … u`, `CSI … ~`, `CSI 1;m A`-style keys;
/// replies and reports are dropped.
fn csi(buf: &[u8]) -> Step {
	let Some(end) = buf[2..].iter().position(|b| (0x40..=0x7e).contains(b)) else {
		return if buf.len() > CSI_MAX {
			Step::Done(buf.len(), None)
		} else {
			Step::More
		};
	};
	let used = 2 + end + 1;
	let params = &buf[2..2 + end];
	let f = buf[2 + end];
	if params
		.first()
		.is_some_and(|b| matches!(b, b'?' | b'>' | b'<' | b'='))
	{
		return Step::Done(used, None);
	}
	let Ok(params) = std::str::from_utf8(params) else {
		return Step::Done(used, None);
	};
	Step::Done(used, csi_key(params, f).map(Input::Key))
}

/// The key of `CSI <params> <f>`.
fn csi_key(params: &str, f: u8) -> Option<Key> {
	let mut fields = params.split(';');
	let first = fields.next().unwrap_or("");
	let (mods, action) = match fields.next() {
		Some(m) => {
			let mut parts = m.split(':');
			let mods = parts
				.next()
				.and_then(|m| m.parse::<u32>().ok())
				.unwrap_or(1);
			let action = parts
				.next()
				.and_then(|a| a.parse::<u32>().ok())
				.unwrap_or(1);
			(mods.saturating_sub(1), action)
		},
		None => (0, 1),
	};
	if action == 3 {
		return None;
	}
	let text: Option<String> = fields.next().map(|t| {
		t.split(':')
			.filter_map(|c| c.parse::<u32>().ok().and_then(char::from_u32))
			.collect()
	});
	let mut codes = first.split(':');
	let number: u32 = codes.next().and_then(|n| n.parse().ok()).unwrap_or(1);
	let shifted = codes
		.next()
		.and_then(|n| n.parse::<u32>().ok())
		.and_then(char::from_u32);
	let key = match f {
		b'u' => kitty(number, shifted, mods, text.filter(|t| !t.is_empty())),
		b'~' => tilde(number).map(Key::named),
		b'Z' => Some(Key { shift: true, ..Key::named("tab") }),
		b'A' | b'B' | b'C' | b'D' | b'H' | b'F' | b'E' | b'P' | b'Q' | b'S' => ss3(f),
		_ => None,
	}?;
	Some(key.with_mods(mods))
}

/// A `CSI <number> ~` key.
const fn tilde(number: u32) -> Option<&'static str> {
	Some(match number {
		1 | 7 => "home",
		2 => "insert",
		3 => "delete",
		4 | 8 => "end",
		5 => "page_up",
		6 => "page_down",
		11 => "f1",
		12 => "f2",
		13 => "f3",
		14 => "f4",
		15 => "f5",
		17 => "f6",
		18 => "f7",
		19 => "f8",
		20 => "f9",
		21 => "f10",
		23 => "f11",
		24 => "f12",
		29 => "menu",
		_ => return None,
	})
}

/// A kitty `CSI code[:shifted] ; mods ; text u` key. Without a text field,
/// the text of an unmodified (or only shifted) printable key is derived:
/// the reported shifted key, else the US layout's.
fn kitty(code: u32, shifted: Option<char>, mods: u32, text: Option<String>) -> Option<Key> {
	let named = match code {
		27 => Some("escape"),
		13 | 57414 => Some("enter"),
		9 => Some("tab"),
		127 => Some("backspace"),
		57358 => Some("caps_lock"),
		57359 => Some("scroll_lock"),
		57360 => Some("num_lock"),
		57361 => Some("print_screen"),
		57362 => Some("pause"),
		57363 => Some("menu"),
		57417 => Some("left"),
		57418 => Some("right"),
		57419 => Some("up"),
		57420 => Some("down"),
		57421 => Some("page_up"),
		57422 => Some("page_down"),
		57423 => Some("home"),
		57424 => Some("end"),
		57425 => Some("insert"),
		57426 => Some("delete"),
		57427 => Some("begin"),
		_ => None,
	};
	if let Some(name) = named {
		return Some(Key { text, ..Key::named(name) });
	}
	if (57376..=57398).contains(&code) {
		return Some(Key::named(&format!("f{}", code - 57376 + 13)));
	}
	if code == 0 {
		let mut t = text?;
		t.retain(|c| !c.is_control());
		// The modifier field, not the case of the committed text, reports Shift.
		let name = match t.chars().next()? {
			' ' => "space".into(),
			c => c.to_lowercase().collect(),
		};
		return Some(Key { name, text: Some(t), ..Key::default() });
	}
	let base = match code {
		57399..=57408 => char::from_digit(code - 57399, 10)?,
		57409 => '.',
		57410 => '/',
		57411 => '*',
		57412 => '-',
		57413 => '+',
		57415 => '=',
		57416 => ',',
		// Media keys and lone modifiers.
		57344.. => return None,
		_ => char::from_u32(code)?,
	};
	let plain = mods & 0b11_1110 == 0;
	let keypad = matches!(code, 57399..=57413 | 57415..=57416);
	let text = text.or_else(|| {
		plain.then(|| {
			let c = if mods & 1 == 0 || keypad {
				base
			} else {
				shifted.unwrap_or_else(|| tern_sdk::keys::us_shift(base))
			};
			c.to_string()
		})
	});
	Some(match text {
		Some(t) => {
			let mut chars = t.chars();
			match (chars.next(), chars.next()) {
				(Some(c), None) => Key::typing(c),
				_ => Key { text: Some(t), ..Key::typing(base) },
			}
		},
		None => Key { text: None, ..Key::typing(base) },
	})
}

/// Where a block's process exit status is kept: set by the worker, read by
/// the pane's `Terminal` through [`LuaLink`].
#[cfg(hosts)]
pub(crate) type ExitCell = Arc<Mutex<Option<i32>>>;

/// A plugin block's `stencil_term::Link`: input decoded into keys and
/// events, resizes, pastes and clears, routed to whichever worker serves the
/// block's plugin.
#[cfg(hosts)]
pub struct LuaLink {
	/// The pane.
	pane:    u64,
	/// The block's plugin.
	plugin:  String,
	/// Where its worker is.
	router:  Router,
	/// The input decoder.
	decoder: Decoder,
	/// The block's exit status, once it exited.
	exit:    ExitCell,
}

#[cfg(hosts)]
impl LuaLink {
	/// The link of block pane `pane` of `plugin`.
	pub(crate) fn new(pane: u64, plugin: String, router: Router, exit: ExitCell) -> Self {
		Self { pane, plugin, router, decoder: Decoder::default(), exit }
	}

	/// Sends `input` to the block's worker.
	fn send(&self, input: In) {
		self.router.send(&self.plugin, input);
	}
}

#[cfg(hosts)]
impl std::fmt::Debug for LuaLink {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("LuaLink")
			.field("pane", &self.pane)
			.field("plugin", &self.plugin)
			.finish_non_exhaustive()
	}
}

#[cfg(hosts)]
impl stencil_term::Link for LuaLink {
	fn write(&mut self, bytes: &[u8]) {
		let input = self.decoder.feed(bytes);
		if !input.is_empty() {
			self.send(In::BlockInput { pane: self.pane, input, origin: self.router.origin() });
		}
	}

	fn resize(&mut self, cols: u16, rows: u16, _width: u16, _height: u16) {
		self.router.block_resized(self.pane, cols, rows);
		self.send(In::BlockResize { pane: self.pane, cols, rows });
	}

	// A Lua block reads pastes as text: the clipboard's other flavors stay
	// behind.
	fn paste(&mut self, text: &str, _flavors: Vec<(String, Vec<u8>)>) {
		self.send(In::BlockPaste { pane: self.pane, text: text.to_owned() });
	}

	fn exit_status(&mut self) -> Option<i32> {
		*self.exit.lock()
	}

	fn clear(&mut self) {
		self.send(In::BlockClear { pane: self.pane });
	}
}

#[cfg(hosts)]
impl Drop for LuaLink {
	fn drop(&mut self) {
		if self.router.forget_block(self.pane) {
			self.send(In::BlockStop { pane: self.pane });
		}
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	fn keys(d: &mut Decoder, bytes: &[u8]) -> Vec<Key> {
		d.feed(bytes)
			.into_iter()
			.map(|i| match i {
				Input::Key(k) => k,
				Input::Event(e) => panic!("unexpected event {e}"),
				Input::Canvas(c) => panic!("unexpected canvas update {c}"),
			})
			.collect()
	}

	fn key(bytes: &[u8]) -> Key {
		let mut all = keys(&mut Decoder::default(), bytes);
		assert_eq!(all.len(), 1, "{bytes:?} gave {all:?}");
		all.remove(0)
	}

	fn k(name: &str, text: Option<&str>) -> Key {
		Key { name: name.into(), text: text.map(Into::into), ..Key::default() }
	}

	#[test]
	fn tsp_event_split_across_writes() {
		let mut d = Decoder::default();
		let wire = b"a\x1b_tsp;e;{\"ev\":\"action\",\"id\":\"main.0\",\"act\":\"flip\"}\x1b\\b";
		let (one, rest) = wire.split_at(9);
		let (two, three) = rest.split_at(20);
		assert_eq!(d.feed(one), [Input::Key(k("a", Some("a")))]);
		assert!(d.feed(two).is_empty());
		// The terminator itself split: ESC at the end, `\` next.
		let (three_a, three_b) = three.split_at(three.len() - 2);
		assert!(d.feed(three_a).is_empty());
		assert_eq!(d.feed(three_b), [
			Input::Event(json!({"ev": "action", "id": "main.0", "act": "flip"})),
			Input::Key(k("b", Some("b"))),
		]);
		// Replies and other strings are dropped; OSC 877 events count too.
		assert!(d.feed(b"\x1b_tsp;r;{\"r\":\"hello\"}\x1b\\").is_empty());
		assert_eq!(d.feed(b"\x1b]877;tsp;e;{\"ev\":\"focus\",\"id\":\"x\"}\x1b\\"), [Input::Event(
			json!({"ev": "focus", "id": "x"})
		)]);
		assert!(d.feed(b"\x1b_tsp;e;not json\x1b\\").is_empty());
	}

	#[test]
	fn kitty_keys() {
		assert_eq!(key(b"\x1b[97;5u"), Key { ctrl: true, ..k("a", None) });
		assert_eq!(key(b"\x1b[97u"), k("a", Some("a")));
		assert_eq!(key(b"\x1b[97;2u"), Key { shift: true, ..k("a", Some("A")) });
		assert_eq!(key(b"\x1b[61;2u"), Key { shift: true, ..k("+", Some("+")) });
		assert_eq!(key(b"\x1b[49:33;2u"), Key { shift: true, ..k("!", Some("!")) });
		assert_eq!(key(b"\x1b[97;2;65u"), Key { shift: true, ..k("a", Some("A")) });
		assert_eq!(key(b"\x1b[43u"), k("+", Some("+")));
		assert_eq!(key(b"\x1b[13u"), k("enter", None));
		assert_eq!(key(b"\x1b[27u"), k("escape", None));
		assert_eq!(key(b"\x1b[32u"), k("space", Some(" ")));
		assert_eq!(key(b"\x1b[1;3A"), Key { alt: true, ..k("up", None) });
		assert_eq!(key(b"\x1b[3;9~"), Key { meta: true, ..k("delete", None) });
		assert_eq!(key(b"\x1b[57399u"), k("0", Some("0")));
		assert_eq!(key(b"\x1b[57413u"), k("+", Some("+")));
		assert_eq!(key(b"\x1b[57415;2u"), Key { shift: true, ..k("=", Some("=")) });
		assert_eq!(key(b"\x1b[0;65;65:66u"), k("a", Some("AB")));
		assert_eq!(key(b"\x1b[57376u"), k("f13", None));
		assert_eq!(key(b"\x1b[99;13u"), Key { ctrl: true, meta: true, ..k("c", None) });
		let mut d = Decoder::default();
		assert!(keys(&mut d, b"\x1b[0u\x1b[0;;13u").is_empty());
		// Releases, lone modifiers and reports send nothing.
		assert!(keys(&mut d, b"\x1b[97;1:3u\x1b[57441;2u\x1b[?9u\x1b[12;40R").is_empty());
		// A sequence split across writes.
		assert!(keys(&mut d, b"\x1b[97;").is_empty());
		assert_eq!(keys(&mut d, b"5u"), [Key { ctrl: true, ..k("a", None) }]);
	}

	#[test]
	fn legacy_keys() {
		assert_eq!(key(b"+"), k("+", Some("+")));
		assert_eq!(key(b"A"), Key { shift: true, ..k("a", Some("A")) });
		assert_eq!(key(b"\r"), k("enter", None));
		assert_eq!(key(b"\t"), k("tab", None));
		assert_eq!(key(b"\x7f"), k("backspace", None));
		assert_eq!(key(b"\x03"), Key { ctrl: true, ..k("c", None) });
		assert_eq!(key(b"\x1bx"), Key { alt: true, ..k("x", Some("x")) });
		assert_eq!(key(b"\x1b"), k("escape", None));
		assert_eq!(key(b"\x1b[A"), k("up", None));
		assert_eq!(key(b"\x1bOP"), k("f1", None));
		assert_eq!(key(b"\x1b[3~"), k("delete", None));
		assert_eq!(key(b"\x1b[Z"), Key { shift: true, ..k("tab", None) });
		let mut d = Decoder::default();
		assert_eq!(keys(&mut d, b"ab"), [k("a", Some("a")), k("b", Some("b"))]);
		// UTF-8 split across writes.
		let e = "é".as_bytes();
		assert!(keys(&mut d, &e[..1]).is_empty());
		assert_eq!(keys(&mut d, &e[1..]), [k("é", Some("é"))]);
	}
}
