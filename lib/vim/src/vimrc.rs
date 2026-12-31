//! A declarative subset of Vim configuration. Parsing never executes commands,
//! reads other files or evaluates expressions.

mod blocks;

use stencil_hash::HashMap;

use crate::{KeyStroke, VimKey, VimMode};

/// Startup preferences and non-recursive, mode-specific mappings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Vimrc {
	/// Share unnamed register operations with the system clipboard.
	pub clipboard: bool,
	/// One-based source lines not imported, including skipped block bodies.
	pub skipped:   Vec<usize>,
	normal:        Mappings,
	visual:        Mappings,
	insert:        Mappings,
}

/// A mapping and its longer alternatives share the same path in the trie.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Mappings {
	next: HashMap<KeyStroke, Self>,
	rhs:  Option<Box<[KeyStroke]>>,
}

/// Match for the original input keys. Feed expansions directly to Vim, not
/// through the mapping resolver again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution<'a> {
	/// No mapping starts with these keys.
	None,
	/// A longer mapping is possible, but there is no exact match yet.
	Prefix,
	/// Complete mapping with no longer alternative.
	Exact(&'a [KeyStroke]),
	/// Complete mapping that could still be extended.
	Ambiguous(&'a [KeyStroke]),
}

impl Vimrc {
	/// Import whole, standalone directives in file order. `<Leader>` is
	/// expanded at definition time; later mappings replace earlier ones.
	#[must_use]
	pub fn parse(source: &str) -> Self {
		let mut rc = Self::default();
		let mut leader = '\\';
		let mut blocks = blocks::Blocks::default();
		let mut lines = source
			.trim_start_matches('\u{feff}')
			.lines()
			.enumerate()
			.peekable();
		while let Some((index, raw)) = lines.next() {
			let line = raw
				.trim_start_matches([':', ' ', '\t'])
				.trim_end_matches([' ', '\t']);
			let blocked = blocks.skip(raw, line);
			if line.is_empty() || line.starts_with('"') {
				continue;
			}
			// A leading backslash continues the *previous* command. Do not
			// import even a seemingly complete first line in isolation.
			if blocked
				|| lines.peek().is_some_and(|(_, s)| {
					let s = s.trim_start();
					s.starts_with('\\') || s.starts_with("\"\\ ")
				})
				|| rc.directive(line, &mut leader).is_none()
			{
				rc.skipped.push(index + 1);
			}
		}
		rc
	}

	fn directive(&mut self, line: &str, leader: &mut char) -> Option<()> {
		let (command, args) = words(line)?;
		let mappings = match command {
			"set" => {
				let (option, tail) = words(args).unwrap_or((args, ""));
				if !tail.is_empty() && !tail.starts_with('"') {
					return None;
				}
				self.clipboard = match option {
					"clipboard=unnamed" | "clipboard=unnamedplus" => true,
					"clipboard=" => false,
					_ => return None,
				};
				return Some(());
			},
			"let" => {
				*leader = parse_leader(args)?;
				return Some(());
			},
			"nnoremap" => &mut self.normal,
			"vnoremap" | "xnoremap" => &mut self.visual,
			"inoremap" => &mut self.insert,
			_ => return None,
		};
		let (lhs, rhs) = words(args)?;
		// Bound trie depth (Vim's MAXMAPLEN) and work per replay. Validate
		// both sides before creating any prefixes or replacing a mapping.
		let lhs = keys(lhs, *leader, 50)?;
		let rhs = keys(rhs, *leader, 256)?;
		if !supported_rhs(&rhs, command == "inoremap") {
			return None;
		}
		let mut node = mappings;
		for key in lhs {
			node = node.next.entry(key).or_default();
		}
		node.rhs = Some(rhs.into_boxed_slice());
		Some(())
	}

	/// Look up one pending sequence without allocating or remapping its keys.
	#[must_use]
	pub fn resolve(&self, mode: VimMode, keys: &[KeyStroke]) -> Resolution<'_> {
		let mut node = match mode {
			VimMode::Normal => &self.normal,
			VimMode::Visual | VimMode::VisualLine | VimMode::VisualBlock => &self.visual,
			VimMode::Insert | VimMode::Replace => &self.insert,
			VimMode::OperatorPending | VimMode::CommandLine(_) => return Resolution::None,
		};
		for &key in keys {
			// Printable keys already reflect the keyboard layout. Shift on
			// punctuation (e.g. `:`) differs between layouts.
			let key = key.plain_char().map_or(key, KeyStroke::char);
			let Some(next) = node.next.get(&key) else {
				return Resolution::None;
			};
			node = next;
		}
		match (node.rhs.as_deref(), node.next.is_empty()) {
			(None, true) => Resolution::None,
			(None, false) => Resolution::Prefix,
			(Some(rhs), true) => Resolution::Exact(rhs),
			(Some(rhs), false) => Resolution::Ambiguous(rhs),
		}
	}
}

fn words(input: &str) -> Option<(&str, &str)> {
	let (word, rest) = input.split_once([' ', '\t'])?;
	Some((word, rest.trim_start_matches([' ', '\t'])))
}

fn single(value: &str) -> Option<char> {
	let mut chars = value.chars();
	let c = chars.next()?;
	(chars.next().is_none() && !c.is_control()).then_some(c)
}

fn parse_leader(args: &str) -> Option<char> {
	let (name, value) = args.split_once('=')?;
	if !matches!(name.trim_end(), "mapleader" | "g:mapleader") {
		return None;
	}
	let mut chars = value.trim_start().chars();
	let quote = chars.next()?;
	let (value, tail) = chars.as_str().split_once(quote)?;
	let tail = tail.trim_start();
	if !tail.is_empty() && !tail.starts_with('"') {
		return None;
	}
	match (quote, value) {
		('"', r"\\") => Some('\\'),
		('"', r"\") => None,
		('"', tag) if tag.eq_ignore_ascii_case(r"\<Space>") => Some(' '),
		('\'' | '"', _) => single(value),
		_ => None,
	}
}

fn keys(input: &str, leader: char, limit: usize) -> Option<Vec<KeyStroke>> {
	let mut chars = input.chars();
	let mut keys = Vec::new();
	while let Some(c) = chars.next() {
		if keys.len() == limit || c.is_control() || matches!(c, ' ' | '\\') {
			return None;
		}
		keys.push(if c == '<' {
			let (name, rest) = chars.as_str().split_once('>')?;
			chars = rest.chars();
			named_key(name, leader)?
		} else {
			KeyStroke::char(c)
		});
	}
	(!keys.is_empty()).then_some(keys)
}

fn named_key(name: &str, leader: char) -> Option<KeyStroke> {
	if name.eq_ignore_ascii_case("leader") {
		return Some(KeyStroke::char(leader));
	}
	if let Some(c) = name.strip_prefix("C-").or_else(|| name.strip_prefix("c-")) {
		return Some(KeyStroke::ctrl(single(c)?));
	}
	const KEYS: &[(&str, VimKey)] = &[
		("space", VimKey::Char(' ')),
		("lt", VimKey::Char('<')),
		("bslash", VimKey::Char('\\')),
		("esc", VimKey::Escape),
		("cr", VimKey::Enter),
		("enter", VimKey::Enter),
		("return", VimKey::Enter),
		("bs", VimKey::Backspace),
		("del", VimKey::Delete),
		("tab", VimKey::Tab),
		("s-tab", VimKey::BackTab),
		("left", VimKey::Left),
		("right", VimKey::Right),
		("up", VimKey::Up),
		("down", VimKey::Down),
		("home", VimKey::Home),
		("end", VimKey::End),
		("pageup", VimKey::PageUp),
		("pagedown", VimKey::PageDown),
	];
	let (_, key) = KEYS
		.iter()
		.find(|(tag, _)| tag.eq_ignore_ascii_case(name))?;
	let mut stroke = KeyStroke::key(*key);
	stroke.mods.shift = *key == VimKey::BackTab;
	Some(stroke)
}

fn supported_rhs(keys: &[KeyStroke], insert: bool) -> bool {
	if insert && keys.iter().any(|k| k.mods.ctrl && !k.is_cancel()) {
		return false;
	}
	// Check after expansion, including a possible colon from <Leader>.
	// Never pass arbitrary commands, arguments or paths through to a host.
	if !keys.contains(&KeyStroke::char(':')) {
		return true;
	}
	let keys = keys.strip_prefix(&[KeyStroke::esc()]).unwrap_or(keys);
	[":w", ":write"].iter().any(|command| {
		keys.iter().copied().eq(
			command
				.chars()
				.map(KeyStroke::char)
				.chain([KeyStroke::enter()]),
		)
	})
}

#[cfg(test)]
mod tests {
	use Resolution::{Ambiguous, Exact, Prefix};
	use VimMode::{Insert, Normal, Visual, VisualBlock, VisualLine};

	use super::{KeyStroke as K, Resolution, VimMode, Vimrc};

	fn chars(s: &str) -> Vec<K> {
		s.chars().map(K::char).collect()
	}

	#[test]
	fn clipboard_save_black_hole_and_insert_escape() {
		let rc = Vimrc::parse(
			r#"" Share the system clipboard and use Space as leader
set clipboard=unnamedplus
let mapleader = " "
nnoremap <Leader>w :w<CR>
vnoremap H ^
xnoremap <Leader>d "_d
inoremap jk <Esc>"#,
		);
		assert!(rc.clipboard);
		assert!(rc.skipped.is_empty());
		assert_eq!(
			rc.resolve(Normal, &chars(" w")),
			Exact(&[K::char(':'), K::char('w'), K::enter()])
		);
		for mode in [Visual, VisualLine, VisualBlock] {
			assert_eq!(rc.resolve(mode, &chars("H")), Exact(&chars("^")));
			assert_eq!(rc.resolve(mode, &chars(" d")), Exact(&chars("\"_d")));
		}
		assert_eq!(rc.resolve(Normal, &chars(" d")), Resolution::None);
		assert_eq!(rc.resolve(Insert, &chars("j")), Prefix);
		assert_eq!(rc.resolve(Insert, &chars("jk")), Exact(&[K::esc()]));
		assert_eq!(rc.resolve(Insert, &chars("jx")), Resolution::None);
	}

	#[test]
	fn later_definitions_replace_only_the_exact_mapping_without_recursion() {
		let rc = Vimrc::parse("nnoremap βé x\nnnoremap βéj l\nnnoremap βé k\nnnoremap k βé");
		assert_eq!(rc.resolve(Normal, &chars("β")), Prefix);
		assert_eq!(rc.resolve(Normal, &chars("βé")), Ambiguous(&chars("k")));
		assert_eq!(rc.resolve(Normal, &chars("βéj")), Exact(&chars("l")));
		assert_eq!(rc.resolve(Normal, &chars("k")), Exact(&chars("βé")));
		assert_eq!(rc.resolve(Insert, &chars("k")), Resolution::None);
	}

	#[test]
	fn leader_expands_at_definition_and_printable_keys_follow_the_layout() {
		let rc = Vimrc::parse(
			r#"nnoremap <Leader>b <C-D>
let g:mapleader=','
nnoremap <leader>? <Space>
let mapleader = "\<Space>" " new leader
nnoremap <C-u> <Leader>λ"#,
		);
		assert_eq!(rc.resolve(Normal, &chars("\\b")), Exact(&[K::ctrl('d')]));
		let mut question = K::char('?');
		question.mods.shift = true;
		assert_eq!(rc.resolve(Normal, &[K::char(','), question]), Exact(&chars(" ")));
		assert_eq!(rc.resolve(Normal, &[K::ctrl('u')]), Exact(&chars(" λ")));
	}

	#[test]
	fn unsupported_or_partial_directives_never_take_effect() {
		let rc = Vimrc::parse(
			"\u{feff}:set clipboard=unnamed \" on\r\nset clipboard=\r\nset clipboard=unnamedplus \
			 number\nset clipboard=unnamed\n  \\ ,autoselect\nlet mapleader = tolower('X')\nnmap x \
			 y\nnnoremap <silent> x y\ninoremap jj <Plug>(Quit)\ninoremap xx <C-v>\nnnoremap q \
			 :q!<CR>\nnnoremap p :w<Space>path<CR>\nnnoremap z y|set clipboard=unnamedplus",
		);
		assert!(!rc.clipboard);
		assert_eq!(rc.skipped, (3..=13).collect::<Vec<_>>());
		assert_eq!(rc.resolve(Insert, &chars("j")), Resolution::None);
		assert_eq!(rc.resolve(Normal, &chars("z")), Resolution::None);
	}

	#[test]
	fn every_conditional_branch_and_nested_function_is_inert() {
		let rc = Vimrc::parse(
			"\
			:if has('unix')\nset clipboard=\nelseif has('win32')\nset clipboard=unnamed\nelse\nfu! \
			 F()\nif(1)\nendif\ninoremap jk <Esc>\nendf\nendif\nnnoremap a b",
		);
		assert!(!rc.clipboard);
		assert_eq!(rc.skipped, (1..=11).collect::<Vec<_>>());
		assert_eq!(rc.resolve(Insert, &chars("jk")), Resolution::None);
		assert_eq!(rc.resolve(Normal, &chars("a")), Exact(&chars("b")));
	}

	#[test]
	fn modified_and_chained_blocks_skip_only_their_bodies() {
		for opener in [
			"keepalt if 0",
			"silent! keepalt if 0 | echo 'x|endif|y'",
			r"if 0 | echo x\|endif",
			r#"echo "a\"|endif" | keepalt if 0"#,
			r#"nnoremap x "_d | if 0"#,
		] {
			let rc = Vimrc::parse(&format!("{opener}\nnnoremap a b\nendif\nnnoremap c d"));
			assert_eq!(rc.skipped, [1, 2, 3], "{opener}");
			assert_eq!(rc.resolve(Normal, &chars("a")), Resolution::None, "{opener}");
			assert_eq!(rc.resolve(Normal, &chars("c")), Exact(&chars("d")), "{opener}");
		}
	}

	#[test]
	fn inline_blocks_and_literal_bars_do_not_hide_following_mappings() {
		for line in [
			"if 0 | endif",
			"if 0 | if 1 | endif | endif",
			"if 0 | echo 1 | endif",
			"echo 'it''s | if 0'",
			r#"echo "x|if 0""#,
			r"echo x\|if 0",
			r#"echo 1 | " comment | if 0"#,
		] {
			let rc = Vimrc::parse(&format!("{line}\nnnoremap a b"));
			assert_eq!(rc.skipped, [1], "{line}");
			assert_eq!(rc.resolve(Normal, &chars("a")), Exact(&chars("b")), "{line}");
		}
	}

	#[test]
	fn continuation_and_command_separators_cannot_expose_a_block_body() {
		let rc =
			Vimrc::parse("silent!\n  \\ if 0\n\\ endif\nset clipboard=unnamed\nendif\nnnoremap p {");
		assert!(!rc.clipboard);
		assert_eq!(rc.skipped, [1, 2, 3, 4, 5]);
		assert_eq!(rc.resolve(Normal, &chars("p")), Exact(&chars("{")));
	}

	#[test]
	fn opaque_text_cannot_end_a_block_or_install_settings() {
		let rc = Vimrc::parse(
			"\
			lua << EOF\nset clipboard=unnamed\nEOF\necho 1 | if 0\nlet lines =<< trim END\nendif\nEND\necho \
			 'x|endif'\nset clipboard=unnamed\nendif\nset clipboard=unnamedplus\ntry\nfor i in \
			 items\nendtry\nset clipboard=",
		);
		assert!(rc.clipboard);
		assert_eq!(rc.skipped, (1..=10).chain(12..=15).collect::<Vec<_>>());
	}
}
