//! Keycaps (`.kbd`, `.kbds`).
//!
//! A chord is one cap. macOS's modifier glyphs run into its key (`⇧⌘C`); a
//! chord PCs name in words draws each key apart (`.kbd-cap`: `Ctrl`, `⇧`,
//! `V`), with symbols for Shift, Enter and Backspace and a logo for the
//! Windows key ([`chord`]).

use stencil_icons::{Icon, IconHandle};
use stencil_ui::{Document, Keymap, NodeId, RetainedComponent, Sheet, Tag, sheet};

/// The [`Kbd`]/[`Kbds`] component sheet (`:host`/`::part`).
pub const KBD_SHEET: Sheet = sheet!("kit-kbd.css", "../../styles/kbd.css");

/// One keycap: a key or a whole chord written as one label (`esc`, `⇧⌘C`,
/// `Ctrl+Shift+T`; [`written_caps`]), drawn as [`chord`] draws it:
/// `<span class="kbd">⇧⌘C</span>`.
#[derive(Clone, Debug, Default)]
pub struct Kbd {
	/// The key or chord as written.
	key: String,
}

impl Kbd {
	/// Sets the key or chord, written as one label.
	#[must_use]
	pub fn key(mut self, key: impl Into<String>) -> Self {
		self.key = key.into();
		self
	}

	/// Appends the keycap `<span class="kbd">` under `parent`.
	pub fn mount_in(self, doc: &mut stencil_ui::Document, parent: NodeId) -> NodeId {
		doc.mount_component::<Kbd>(parent, self)
	}

	/// Draws the keycap into an existing `span.kbd`.
	pub fn mount_into(self, doc: &mut Document, root: NodeId) -> NodeId {
		chord(doc, root, &written_caps(&self.key));
		root
	}
}

impl RetainedComponent for Kbd {
	type Action = std::convert::Infallible;
	type Props<'a> = Kbd;
	type State = String;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("kbd", &KBD_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Kbd) -> (NodeId, String) {
		let root = doc.create(Tag::Span);
		doc.add_class(root, "kbd");
		doc.set_attr(root, "part", "key");
		doc.append(parent, root);
		chord(doc, root, &written_caps(&props.key));
		(root, props.key)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut String, props: Kbd) {
		if *state != props.key {
			chord(doc, root, &written_caps(&props.key));
			*state = props.key;
		}
	}
}

/// How PCs name the Windows key; its cap draws the logo.
const WIN: &str = "Win";

/// macOS's modifier glyphs, which run into the next cap (`⇧⌘C`).
const MODIFIER_GLYPHS: [&str; 4] = ["⌃", "⌥", "⇧", "⌘"];

/// Draws named keys with conventional symbols where available, without
/// changing their spelling in shortcut labels.
fn face(cap: &str) -> &str {
	match cap {
		"Shift" => "⇧",
		"Enter" => "↵",
		"Backspace" => "⌫",
		cap => cap,
	}
}

/// Draws one chord's `caps` into `.kbd` `root`, replacing what it held.
///
/// A chord of macOS's modifier glyphs and a key, or a lone key, is one run
/// of text (`⇧⌘C`, `esc`). A chord PCs name in words gets a `.kbd-cap` per
/// key ([`face`]: `Ctrl`, `⇧`, `V`), the Windows key's holding its logo, so
/// the caps stand apart.
fn chord(doc: &mut Document, root: NodeId, caps: &[impl AsRef<str>]) {
	let run = caps.split_last().is_none_or(|(key, mods)| {
		key.as_ref() != WIN && mods.iter().all(|m| MODIFIER_GLYPHS.contains(&m.as_ref()))
	});
	if run {
		let text: String = caps.iter().map(|cap| face(cap.as_ref())).collect();
		doc.set_text(root, &text);
		return;
	}
	for child in doc.children(root).to_vec() {
		doc.remove(child);
	}
	for cap in caps {
		let cap = cap.as_ref();
		let span = doc.create(Tag::Span);
		doc.add_class(span, "kbd-cap");
		if cap == WIN {
			doc.set_attr(span, "aria-label", WIN);
			IconHandle::mount(Icon::KeyWindows, doc, span);
		} else {
			doc.append_text(span, face(cap));
		}
		doc.append(root, span);
	}
}

/// Draws `keys` (caps with [`Kbds::THEN`] between a sequence's chords, or
/// one chord whose keys may include `›` when `literal_then`) into `.kbds`
/// `root`, replacing what it held: a `.kbd` per chord ([`chord`]), with a
/// `.kbd-then` between chords unless `plain` (where CSS spaces them).
pub(crate) fn fill(
	doc: &mut Document,
	root: NodeId,
	keys: &[impl AsRef<str>],
	literal_then: bool,
	plain: bool,
) {
	for child in doc.children(root).to_vec() {
		doc.remove(child);
	}
	let chords = keys
		.split(|key| !literal_then && key.as_ref() == Kbds::THEN)
		.filter(|caps| !caps.is_empty());
	for (nth, caps) in chords.enumerate() {
		if nth > 0 && !plain {
			let then = doc.create(Tag::Span);
			doc.add_class(then, "kbd-then");
			doc.set_attr(then, "part", "then");
			doc.append_text(then, Kbds::THEN);
			doc.append(root, then);
		}
		let kbd = doc.create(Tag::Span);
		doc.add_class(kbd, "kbd");
		doc.set_attr(kbd, "part", "key");
		doc.append(root, kbd);
		chord(doc, kbd, caps);
	}
}

/// A key chord, or a sequence of them.
///
/// Each chord is one cap ([`chord`]) in `<span class="kbds"><span
/// class="kbd">⇧⌘C</span>…</span>`, with [`Kbds::THEN`] between chords
/// (`<span class="kbd-then">›</span>`). [`Kbds::plain`] draws them flat
/// (`<span class="kbds plain">`), the way menus and dense rows show
/// shortcuts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kbds {
	/// The keys in order.
	keys:         Vec<String>,
	/// Whether keys are names rather than a sequence with separators.
	literal_then: bool,
	/// Whether the chord is one plain glyph string rather than caps.
	plain:        bool,
}

/// The viewer's keyboard convention for shortcut labels.
#[cfg(not(wasm))]
pub const fn shortcut_keymap() -> Keymap {
	Keymap::HOST
}

/// The viewer's keyboard convention for shortcut labels. Like the web input
/// driver, read the browser's platform once for the session.
#[cfg(wasm)]
pub fn shortcut_keymap() -> Keymap {
	static MAP: std::sync::LazyLock<Keymap> =
		std::sync::LazyLock::new(stencil_platform::browser_keymap);
	*MAP
}

/// One display key name. `cmd` names the primary shortcut key; `ctrl`
/// names Control and `meta`/`super`/`win` the system key.
pub fn keycap(key: &str) -> String {
	keycap_on(shortcut_keymap(), key)
}

fn keycap_on(map: Keymap, key: &str) -> String {
	if key.chars().count() == 1 {
		return key.to_uppercase();
	}
	let lower = key.to_ascii_lowercase();
	let (apple, pc) = match lower.as_str() {
		"ctrl" | "control" => ("⌃", "Ctrl"),
		"alt" | "option" | "opt" => ("⌥", "Alt"),
		"shift" => ("⇧", "Shift"),
		"cmd" | "command" => ("⌘", "Ctrl"),
		"meta" | "super" | "win" => ("⌘", if cfg!(windows) { WIN } else { "Super" }),
		"enter" | "return" => ("⏎", "Enter"),
		"esc" | "escape" => ("esc", "Esc"),
		"tab" => ("⇥", "Tab"),
		"backspace" => ("⌫", "Backspace"),
		"delete" | "del" => ("⌦", "Delete"),
		"space" => ("space", "space"),
		"up" => ("↑", "↑"),
		"down" => ("↓", "↓"),
		"left" => ("←", "←"),
		"right" => ("→", "→"),
		"pageup" | "page_up" => ("⇞", "PgUp"),
		"pagedown" | "page_down" => ("⇟", "PgDn"),
		"home" => ("↖", "Home"),
		"end" => ("↘", "End"),
		_ if lower.starts_with('f') && lower[1..].bytes().all(|b| b.is_ascii_digit()) => {
			return key.to_ascii_uppercase();
		},
		_ => return key.to_owned(),
	};
	match map {
		Keymap::Apple => apple,
		Keymap::Pc => pc,
	}
	.to_owned()
}

fn named_caps(map: Keymap, keys: &[impl AsRef<str>]) -> Vec<String> {
	let mut caps: Vec<_> = keys
		.iter()
		.map(|key| keycap_on(map, key.as_ref()))
		.collect();
	if map == Keymap::Pc {
		// Use the PC modifier order even for chords supplied in Apple order.
		caps.sort_by_key(|cap| match cap.as_str() {
			"Ctrl" => 0,
			WIN | "Super" => 1,
			"Alt" => 2,
			"Shift" => 3,
			_ => 4,
		});
	}
	caps
}

/// A chord of display names as a label for a menu, tooltip or inline text.
/// Unlike [`written_caps`], this takes key names, not preformatted text.
pub fn named_chord(keys: &[impl AsRef<str>]) -> String {
	named_chord_on(shortcut_keymap(), keys)
}

fn named_chord_on(map: Keymap, keys: &[impl AsRef<str>]) -> String {
	named_caps(map, keys).join(if map == Keymap::Pc { "+" } else { "" })
}

/// Format already resolved caps as a label, keeping [`Kbds::THEN`]
/// boundaries between chords and using `+` within PC chords.
pub fn caps_label(caps: &[impl AsRef<str>], map: Keymap) -> String {
	let mut label = String::new();
	let mut joined = false;
	for cap in caps {
		let cap = cap.as_ref();
		if cap == Kbds::THEN {
			label.push(' ');
			joined = false;
			continue;
		}
		if map == Keymap::Pc && joined {
			label.push('+');
		}
		label.push_str(cap);
		joined = true;
	}
	label
}

/// The shortcut key with `key` (a name [`keycap`] takes: `Enter`, `A`) as
/// one label [`Kbd`] and tooltips read, the way the viewer's keyboard writes
/// it: `⌘⏎`, `⌘A` on Apple's, `Ctrl+Enter`, `Ctrl+A` on PCs.
pub fn primary_chord(key: &str) -> String {
	primary_chord_on(shortcut_keymap(), key)
}

fn primary_chord_on(map: Keymap, key: &str) -> String {
	match map {
		Keymap::Pc => format!("Ctrl+{key}"),
		Keymap::Apple => format!("⌘{}", keycap_on(map, key)),
	}
}

/// The caps of a chord written as one label, as [`Kbds::keys`] takes them.
///
/// `⇧⌘C`, `⇧Tab`, `esc`, `Ctrl+Shift+T` and `⌃B %` all split: each modifier
/// glyph or `+`-joined name is its own cap, the rest the key, with
/// [`Kbds::THEN`] between a sequence's spaced chords.
pub fn written_caps(written: &str) -> Vec<&str> {
	let mut caps: Vec<&str> = Vec::new();
	for (nth, part) in written.split(' ').filter(|p| !p.is_empty()).enumerate() {
		if nth > 0 {
			caps.push(Kbds::THEN);
		}
		let key = part.trim_start_matches(['⌃', '⌥', '⇧', '⌘']);
		let mods = &part[..part.len() - key.len()];
		caps.extend(
			mods
				.char_indices()
				.map(|(at, glyph)| &mods[at..at + glyph.len_utf8()]),
		);
		caps.extend(key.split('+').filter(|name| !name.is_empty()));
		// The `+` key itself (`⌘+`, `Ctrl++`).
		if key.ends_with('+') {
			caps.push("+");
		}
	}
	caps
}

/// Returns the spoken name of a key.
pub fn spoken_key(key: &str) -> String {
	spoken_key_on(shortcut_keymap(), key)
}

fn spoken_key_on(map: Keymap, key: &str) -> String {
	let lower = key.to_ascii_lowercase();
	let name = match (map, lower.as_str()) {
		(_, "ctrl" | "control") | (Keymap::Pc, "cmd" | "command") => stencil_i18n::tr!("key.control"),
		(Keymap::Apple, "alt" | "option" | "opt") => stencil_i18n::tr!("key.option"),
		(_, "shift") => stencil_i18n::tr!("key.shift"),
		(Keymap::Apple, "cmd" | "command" | "meta" | "super" | "win") => {
			stencil_i18n::tr!("key.command")
		},
		(Keymap::Apple, "enter" | "return") => stencil_i18n::tr!("key.return"),
		(_, "esc" | "escape") => stencil_i18n::tr!("key.escape"),
		_ => return keycap_on(map, key),
	};
	name.into_owned()
}

impl Kbds {
	/// Stands between the chords of a sequence (⌃B, then %) among the keys.
	pub const THEN: &str = "›";

	/// Sets the keys in order.
	#[must_use]
	pub fn keys(mut self, keys: &[impl AsRef<str>]) -> Self {
		self.keys = keys.iter().map(|k| k.as_ref().to_owned()).collect();
		self.literal_then = false;
		self
	}

	/// Sets key names, translating them to platform glyphs.
	#[must_use]
	pub fn named_keys(self, keys: &[impl AsRef<str>]) -> Self {
		self.named_keys_on(shortcut_keymap(), keys)
	}

	fn named_keys_on(mut self, map: Keymap, keys: &[impl AsRef<str>]) -> Self {
		self.keys = named_caps(map, keys);
		self.literal_then = true;
		self
	}

	/// Draws the chords flat (`.kbds.plain`: `⇧⌘C`, `Ctrl ⇧ T`) rather than
	/// as caps; a sequence's chords stand a space apart.
	#[must_use]
	pub const fn plain(mut self, plain: bool) -> Self {
		self.plain = plain;
		self
	}

	/// Mounts keycaps into an existing chord container.
	pub fn mount_into(self, doc: &mut Document, root: NodeId) -> NodeId {
		self.build(doc, root);
		root
	}

	/// Rebuilds the chords inside `root` (the one body mount and patch share).
	fn build(&self, doc: &mut Document, root: NodeId) {
		doc.add_class(root, "kbds");
		doc.toggle_class(root, "plain", self.plain);
		fill(doc, root, &self.keys, self.literal_then, self.plain);
	}
}

impl RetainedComponent for Kbds {
	type Action = std::convert::Infallible;
	type Props<'a> = Kbds;
	type State = Kbds;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("kbds", &KBD_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Kbds) -> (NodeId, Kbds) {
		let root = doc.create(Tag::Span);
		doc.append(parent, root);
		props.build(doc, root);
		(root, props)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut Kbds, props: Kbds) {
		if *state == props {
			return;
		}
		props.build(doc, root);
		*state = props;
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Document, Keymap};

	use super::{
		Kbds, keycap, named_chord_on, primary_chord_on, shortcut_keymap, spoken_key, spoken_key_on,
		written_caps,
	};

	/// `kbds` as drawn: each chord's caps (one run of text is one cap; the
	/// Windows logo reads `[Win]`), and whether a `›` stands between chords.
	fn drawn(kbds: Kbds) -> (Vec<Vec<String>>, bool) {
		let mut doc = Document::new();
		let body = doc.body();
		let root = doc.mount_component::<Kbds>(body, kbds);
		let doc = &doc;
		let chords = doc
			.children(root)
			.iter()
			.filter(|&&n| doc.has_class(n, "kbd"))
			.map(|&kbd| {
				let caps: Vec<_> = doc
					.children(kbd)
					.iter()
					.copied()
					.filter(|&c| doc.has_class(c, "kbd-cap"))
					.collect();
				if caps.is_empty() {
					return vec![doc.text_content(kbd)];
				}
				caps
					.into_iter()
					.map(|cap| match doc.text_content(cap) {
						text if text.is_empty() => {
							let label = doc.attr(cap, "aria-label").and_then(|v| v.text());
							format!("[{}]", label.as_deref().unwrap_or("?"))
						},
						text => text,
					})
					.collect()
			})
			.collect();
		let then = doc
			.children(root)
			.iter()
			.any(|&n| doc.has_class(n, "kbd-then"));
		(chords, then)
	}

	#[test]
	fn a_written_chord_splits_into_its_caps() {
		assert_eq!(written_caps("⇧⌘C"), ["⇧", "⌘", "C"]);
		assert_eq!(written_caps("Ctrl+Shift+T"), ["Ctrl", "Shift", "T"]);
		assert_eq!(written_caps("⌃B %"), ["⌃", "B", Kbds::THEN, "%"]);
		assert_eq!(written_caps("⌘+"), ["⌘", "+"]);
		assert_eq!(written_caps("Ctrl++"), ["Ctrl", "+"]);
		assert_eq!(written_caps("esc"), ["esc"]);
		assert!(written_caps("").is_empty());
	}

	#[test]
	fn a_chord_is_one_cap_and_pc_keys_stand_apart_in_it() {
		let caps = |written: &str| drawn(Kbds::default().keys(&written_caps(written))).0;
		assert_eq!(caps("⇧⌘C"), [["⇧⌘C"]]);
		assert_eq!(caps("esc"), [["esc"]]);
		assert_eq!(caps("Ctrl+Shift+Enter"), [["Ctrl", "⇧", "↵"]]);
		assert_eq!(caps("Backspace"), [["⌫"]]);
		assert_eq!(caps("Ctrl+Backspace"), [["Ctrl", "⌫"]]);
		assert_eq!(caps("Ctrl++"), [["Ctrl", "+"]]);
		assert_eq!(caps("Win+D"), [["[Win]", "D"]]);
		assert_eq!(caps("Shift"), [["⇧"]]);
		let named = drawn(Kbds::default().named_keys(&["cmd", "shift", "p"])).0;
		match shortcut_keymap() {
			Keymap::Apple => assert_eq!(named, [["⌘⇧P"]]),
			Keymap::Pc => assert_eq!(named, [["Ctrl", "⇧", "P"]]),
		}
	}

	#[test]
	fn a_sequence_draws_a_cap_per_chord_with_then_only_between_caps() {
		let keys = written_caps("Ctrl+B %");
		assert_eq!(super::caps_label(&keys, Keymap::Pc), "Ctrl+B %");
		assert_eq!(super::caps_label(&["⌘", "K", Kbds::THEN, "⌘", "S"], Keymap::Apple), "⌘K ⌘S");
		let boxed = drawn(Kbds::default().keys(&keys));
		assert_eq!(
			boxed,
			(vec![vec!["Ctrl".to_owned(), "B".to_owned()], vec!["%".to_owned()]], true)
		);
		let plain = drawn(Kbds::default().keys(&keys).plain(true));
		assert_eq!(plain, (boxed.0, false));
	}

	#[test]
	fn modifiers_and_named_keys_take_platform_glyphs() {
		let caps: Vec<String> =
			["ctrl", "Shift", "cmd", "enter", "o", "f5", "f12", "fn", "up", "Space"]
				.iter()
				.map(|k| keycap(k))
				.collect();
		match shortcut_keymap() {
			Keymap::Apple => {
				assert_eq!(caps, ["⌃", "⇧", "⌘", "⏎", "O", "F5", "F12", "fn", "↑", "space"]);
			},
			Keymap::Pc => {
				assert_eq!(caps, [
					"Ctrl", "Shift", "Ctrl", "Enter", "O", "F5", "F12", "fn", "↑", "space"
				]);
				assert_eq!(spoken_key("cmd"), "Control");
			},
		}
		assert_eq!(spoken_key("ctrl"), "Control");
	}

	#[test]
	fn named_caps_and_spoken_names_follow_the_viewers_keyboard() {
		let caps = |map, keys: &[&str]| drawn(Kbds::default().named_keys_on(map, keys)).0;
		let keys = ["shift", "cmd", "return"];
		assert_eq!(caps(Keymap::Apple, &keys), [["⇧⌘⏎"]]);
		assert_eq!(caps(Keymap::Pc, &keys), [["Ctrl", "⇧", "↵"]]);
		assert_eq!(primary_chord_on(Keymap::Apple, "Enter"), "⌘⏎");
		assert_eq!(primary_chord_on(Keymap::Pc, "Enter"), "Ctrl+Enter");

		let system = if cfg!(windows) { "[Win]" } else { "Super" };
		for key in ["meta", "super", "win"] {
			assert_eq!(caps(Keymap::Apple, &[key, "k"]), [["⌘K"]]);
			assert_eq!(caps(Keymap::Pc, &[key, "k"]), [[system, "K"]]);
		}
		stencil_i18n::with_locale(stencil_i18n::Locale::EN, || {
			let names = ["cmd", "command", "ctrl", "option", "return", "meta", "super", "win"];
			assert_eq!(names.map(|key| spoken_key_on(Keymap::Apple, key)), [
				"Command", "Command", "Control", "Option", "Return", "Command", "Command", "Command"
			]);
			let system = if cfg!(windows) { "Win" } else { "Super" };
			assert_eq!(names.map(|key| spoken_key_on(Keymap::Pc, key)), [
				"Control", "Control", "Control", "Alt", "Enter", system, system, system
			]);
		});
	}

	#[test]
	fn named_chords_distinguish_primary_control_and_system_keys() {
		let pc = |keys: &[&str]| named_chord_on(Keymap::Pc, keys);
		let apple = |keys: &[&str]| named_chord_on(Keymap::Apple, keys);
		assert_eq!(pc(&["shift", "cmd", "c"]), "Ctrl+Shift+C");
		assert_eq!(apple(&["shift", "cmd", "c"]), "⇧⌘C");
		assert_eq!(pc(&["ctrl", "o"]), "Ctrl+O");
		assert_eq!(apple(&["ctrl", "o"]), "⌃O");
		assert_eq!(pc(&["option", "return"]), "Alt+Enter");
		assert_eq!(apple(&["option", "return"]), "⌥⏎");
		assert_eq!(pc(&["meta", "x"]), if cfg!(windows) { "Win+X" } else { "Super+X" });
		assert_eq!(pc(&["cmd", "+"]), "Ctrl++");
		assert_eq!(apple(&["cmd", "+"]), "⌘+");
	}
}
