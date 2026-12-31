use stencil_textbuf::{ChangeSet, Rope, Selection, Selections};

use crate::{
	CaretKind, CommentTokens, ExCommand, HostAction, KeyStroke, ScrollCmd, VimContext, VimKey,
	VimMode, VimMods, VimOption, VimOutcome, VimState,
};

struct Harness {
	vim:  VimState,
	rope: Rope,
	sels: Selections,
	ctx:  VimContext,
	last: VimOutcome,
}

impl Harness {
	fn new(text: &str) -> Self {
		Self {
			vim:  VimState::new(),
			rope: Rope::from(text),
			sels: Selections::caret(0),
			ctx:  VimContext {
				indent_unit:   String::from("  "),
				eol:           String::from("\n"),
				comments:      CommentTokens {
					line:  Some(String::from("//")),
					block: Some((String::from("/*"), String::from("*/"))),
				},
				first_line:    0,
				visible_lines: 10,
				clipboard:     None,
			},
			last: VimOutcome::default(),
		}
	}

	fn text(&self) -> String {
		self.rope.text(0..self.rope.len()).into_owned()
	}

	fn head(&self) -> usize {
		self.sels.primary().head
	}

	fn key(&mut self, stroke: KeyStroke) -> VimOutcome {
		let out = self
			.vim
			.handle_key(stroke, &self.rope, &self.sels, &self.ctx);
		if let Some(cs) = &out.changes {
			self.rope.apply(cs);
		}
		if let Some(s) = &out.sels {
			self.sels = s.clone();
		}
		if let Some(clip) = &out.clipboard {
			self.ctx.clipboard = Some(clip.clone());
		}
		if !out.handled && matches!(self.vim.mode(), VimMode::Insert | VimMode::Replace) {
			match stroke.key {
				VimKey::Char(c) if !stroke.mods.ctrl && !stroke.mods.alt => {
					self.type_insert(&c.to_string());
				},
				VimKey::Enter => {
					self.vim.record_insert_special(VimKey::Enter);
					self.apply_raw_insert(&self.ctx.eol.clone());
				},
				VimKey::Tab => {
					self.vim.record_insert_special(VimKey::Tab);
					self.apply_raw_insert(&self.ctx.indent_unit.clone());
				},
				VimKey::Backspace => {
					self.vim.record_insert_special(VimKey::Backspace);
					let mut b = ChangeSet::builder(self.rope.len());
					let mut next = Vec::new();
					let mut delta: isize = 0;
					for s in self.sels.iter() {
						if s.head > 0 {
							let prev = crate::motion::prev_char_boundary(&self.rope, s.head);
							b.delete(prev..s.head);
							next.push(Selection::caret((prev as isize + delta) as usize));
							delta -= (s.head - prev) as isize;
						} else {
							next.push(*s);
						}
					}
					let cs = b.finish();
					if !cs.is_empty() {
						self.rope.apply(&cs);
						self.vim.on_changes(&cs);
						self.sels = Selections::new(next, self.sels.primary_index());
					}
				},
				_ => {},
			}
		}
		self.last = out.clone();
		out
	}

	fn type_insert(&mut self, s: &str) {
		self.vim.record_insert_text(s);
		if self.vim.mode() == VimMode::Replace {
			let mut b = ChangeSet::builder(self.rope.len());
			let mut next = Vec::new();
			let mut delta: isize = 0;
			for sel in self.sels.iter() {
				let line_end = self
					.rope
					.line_range(self.rope.byte_to_line(sel.head.min(self.rope.len())))
					.end;
				let mut end = sel.head;
				for _ in s.chars() {
					if end >= line_end {
						break;
					}
					end = crate::motion::next_char_boundary(&self.rope, end);
				}
				let pos = (sel.head as isize + delta) as usize + s.len();
				delta += s.len() as isize - (end - sel.head) as isize;
				b.replace(sel.head..end, s);
				next.push(Selection::caret(pos));
			}
			let cs = b.finish();
			self.rope.apply(&cs);
			self.vim.on_changes(&cs);
			self.sels = Selections::new(next, self.sels.primary_index());
		} else {
			self.apply_raw_insert(s);
		}
	}

	fn apply_raw_insert(&mut self, s: &str) {
		let mut b = ChangeSet::builder(self.rope.len());
		let mut next = Vec::new();
		let mut delta: isize = 0;
		for sel in self.sels.iter() {
			let r = sel.range();
			let pos = (r.start as isize + delta) as usize + s.len();
			delta += s.len() as isize - (r.end - r.start) as isize;
			b.replace(r, s);
			next.push(Selection::caret(pos));
		}
		let cs = b.finish();
		self.rope.apply(&cs);
		self.vim.on_changes(&cs);
		self.sels = Selections::new(next, self.sels.primary_index());
	}

	fn keys(&mut self, seq: &str) {
		let mut chars = seq.chars().peekable();
		while let Some(c) = chars.next() {
			if c == '<' && matches!(chars.peek(), Some('E' | 'C' | 'B' | 'T')) {
				let mut tag = String::new();
				for tc in chars.by_ref() {
					if tc == '>' {
						break;
					}
					tag.push(tc);
				}
				let stroke = match tag.as_str() {
					"Esc" => KeyStroke::esc(),
					"CR" | "Enter" => KeyStroke::enter(),
					"BS" => KeyStroke::key(VimKey::Backspace),
					"Tab" => KeyStroke::key(VimKey::Tab),
					"C-v" => KeyStroke::ctrl('v'),
					"C-r" => KeyStroke::ctrl('r'),
					"C-o" => KeyStroke::ctrl('o'),
					"C-i" => KeyStroke::ctrl('i'),
					"C-d" => KeyStroke::ctrl('d'),
					"C-u" => KeyStroke::ctrl('u'),
					"C-f" => KeyStroke::ctrl('f'),
					"C-b" => KeyStroke::ctrl('b'),
					other => panic!("unknown key tag <{other}>"),
				};
				self.key(stroke);
			} else {
				self.key(KeyStroke::char(c));
			}
		}
	}
}

#[test]
fn modes_and_caret_shapes() {
	let mut h = Harness::new("hello world");
	assert_eq!(h.vim.mode(), VimMode::Normal);
	assert_eq!(h.vim.caret_kind(), CaretKind::Block);
	h.keys("i");
	assert_eq!(h.vim.mode(), VimMode::Insert);
	assert_eq!(h.vim.caret_kind(), CaretKind::Bar);
	h.keys("<Esc>");
	assert_eq!(h.vim.mode(), VimMode::Normal);
	h.keys("R");
	assert_eq!(h.vim.mode(), VimMode::Replace);
	assert_eq!(h.vim.caret_kind(), CaretKind::Underline);
	h.keys("<Esc>d");
	assert_eq!(h.vim.mode(), VimMode::OperatorPending);
	assert_eq!(h.vim.caret_kind(), CaretKind::Underline);
	h.keys("<Esc>v");
	assert_eq!(h.vim.mode(), VimMode::Visual);
	assert_eq!(h.vim.caret_kind(), CaretKind::Block);
	h.keys("V");
	assert_eq!(h.vim.mode(), VimMode::VisualLine);
	h.keys("<C-v>");
	assert_eq!(h.vim.mode(), VimMode::VisualBlock);
	h.keys("<Esc>:");
	assert_eq!(h.vim.mode(), VimMode::CommandLine(crate::CmdPrompt::Ex));
}

#[test]
fn basic_and_word_motions_with_counts() {
	let mut h = Harness::new("  alpha beta-gamma delta  \nsecond line\nthird line");
	h.keys("^");
	assert_eq!(h.head(), 2);
	h.keys("3w");
	assert_eq!(h.head(), 13); // "gamma"
	h.keys("b");
	assert_eq!(h.head(), 12); // "-"
	h.keys("B");
	assert_eq!(h.head(), 8); // "beta-gamma"
	h.keys("W");
	assert_eq!(h.head(), 19); // "delta"
	h.keys("e");
	assert_eq!(h.head(), 23); // 'a' of delta
	h.keys("ge");
	assert_eq!(h.head(), 17); // 'a' of gamma
	h.keys("gE");
	assert_eq!(h.head(), 6); // 'a' of alpha
	h.keys("g_");
	assert_eq!(h.head(), 23); // 'a' of delta (ignoring trailing spaces)
	h.keys("$");
	assert_eq!(h.head(), 25); // last space
	h.keys("0");
	assert_eq!(h.head(), 0);
	h.keys("2j");
	assert_eq!(h.rope.byte_to_line(h.head()), 2);
	h.keys("gg");
	assert_eq!(h.rope.byte_to_line(h.head()), 0);
	h.keys("G");
	assert_eq!(h.rope.byte_to_line(h.head()), 2);
	h.keys("2G");
	assert_eq!(h.rope.byte_to_line(h.head()), 1);
}

#[test]
fn find_char_paragraphs_brackets_viewport_and_scroll() {
	let mut h = Harness::new("fn foo(a, (b, c)) {\n  let x = 1;\n}\n\nnext para\n");
	h.keys("f(");
	assert_eq!(h.head(), 6);
	h.keys(";");
	assert_eq!(h.head(), 10);
	h.keys(",");
	assert_eq!(h.head(), 6);
	h.keys("%");
	assert_eq!(h.head(), 16); // matching ')'
	h.keys("t{");
	assert_eq!(h.head(), 17); // space before '{'
	h.keys("}");
	assert_eq!(h.rope.byte_to_line(h.head()), 3); // blank line
	h.keys("{");
	assert_eq!(h.rope.byte_to_line(h.head()), 0);

	// zz / zt / zb
	h.keys("zz");
	assert_eq!(h.last.scroll, Some(ScrollCmd::Center));
	h.keys("zt");
	assert_eq!(h.last.scroll, Some(ScrollCmd::Top));
	h.keys("zb");
	assert_eq!(h.last.scroll, Some(ScrollCmd::Bottom));

	// H / M / L on 20-line document with visible_lines = 10, first_line = 5
	let lines: String = (1..=20).map(|i| format!("line {i}\n")).collect();
	let mut h2 = Harness::new(&lines);
	h2.ctx.first_line = 5;
	h2.ctx.visible_lines = 10;
	h2.keys("H");
	assert_eq!(h2.rope.byte_to_line(h2.head()), 5);
	h2.keys("M");
	assert_eq!(h2.rope.byte_to_line(h2.head()), 9);
	h2.keys("L");
	assert_eq!(h2.rope.byte_to_line(h2.head()), 14);

	h2.keys("<C-d>");
	assert_eq!(h2.last.scroll, Some(ScrollCmd::Lines(5)));
	h2.keys("<C-u>");
	assert_eq!(h2.last.scroll, Some(ScrollCmd::Lines(-5)));
}

#[test]
fn search_forward_backward_star_hash_and_noh() {
	let mut h = Harness::new("foo bar foo baz foo");
	h.keys("/foo<CR>");
	assert_eq!(h.head(), 8);
	assert_eq!(h.vim.status().search.as_deref(), Some("foo"));
	h.keys("n");
	assert_eq!(h.head(), 16);
	h.keys("N");
	assert_eq!(h.head(), 8);
	h.keys("?bar<CR>");
	assert_eq!(h.head(), 4);
	h.keys("0*");
	assert_eq!(h.head(), 8);
	h.keys("#");
	assert_eq!(h.head(), 0);
	h.keys(":noh<CR>");
	assert_eq!(h.vim.status().search, None);
}

#[test]
fn operators_shortcuts_and_comment_toggle() {
	let mut h = Harness::new("one\ntwo\nthree\nfour\n");
	h.keys("2dd");
	assert_eq!(h.text(), "three\nfour\n");
	h.keys("p");
	assert_eq!(h.text(), "three\none\ntwo\nfour\n");

	// Indent / outdent
	h.keys("gg2>>");
	assert_eq!(h.text(), "  three\n  one\ntwo\nfour\n");
	h.keys("<<");
	assert_eq!(h.text(), "three\n  one\ntwo\nfour\n");

	// Case operators
	h.keys("gUw");
	assert_eq!(h.text(), "THREE\n  one\ntwo\nfour\n");
	h.keys("guw");
	assert_eq!(h.text(), "three\n  one\ntwo\nfour\n");
	h.keys("~~");
	assert_eq!(h.text(), "THree\n  one\ntwo\nfour\n");

	// Comment toggle (`gcc` and `gcj`)
	let mut c = Harness::new("let a = 1;\nlet b = 2;\n");
	c.keys("gcc");
	assert_eq!(c.text(), "// let a = 1;\nlet b = 2;\n");
	c.keys("gcc");
	assert_eq!(c.text(), "let a = 1;\nlet b = 2;\n");
	c.keys("gcj");
	assert_eq!(c.text(), "// let a = 1;\n// let b = 2;\n");
	c.keys("gcj");
	assert_eq!(c.text(), "let a = 1;\nlet b = 2;\n");

	// Shortcuts: x, X, s, S, D, C, Y, o, O, r, J, u, C-r
	let mut s = Harness::new("abcdef\n  ghij\n");
	s.keys("lxrZ");
	assert_eq!(s.text(), "aZdef\n  ghij\n");
	s.keys("J");
	assert_eq!(s.text(), "aZdef ghij\n");
	s.keys("f D");
	assert_eq!(s.text(), "aZdef\n");
	s.keys("ohello<Esc>");
	assert_eq!(s.text(), "aZdef\nhello\n");
	s.keys("Oworld<Esc>");
	assert_eq!(s.text(), "aZdef\nworld\nhello\n");
	s.keys("u");
	assert_eq!(s.last.action, Some(HostAction::Undo(1)));
	s.keys("<C-r>");
	assert_eq!(s.last.action, Some(HostAction::Redo(1)));
}

#[test]
fn text_objects_all_variants() {
	let mut h = Harness::new("call(\"hello world\", [1, 2], {a: 3}, <div>inner</div>)");
	// di"
	h.keys("f\"ldi\"");
	assert_eq!(h.text(), "call(\"\", [1, 2], {a: 3}, <div>inner</div>)");
	// da[
	h.keys("f[da[");
	assert_eq!(h.text(), "call(\"\", , {a: 3}, <div>inner</div>)");
	// ciB (inner `{}`)
	h.keys("f{lciBxyz<Esc>");
	assert_eq!(h.text(), "call(\"\", , {xyz}, <div>inner</div>)");
	// cit (inner HTML tag)
	h.keys("f>lcitNEW<Esc>");
	assert_eq!(h.text(), "call(\"\", , {xyz}, <div>NEW</div>)");
	// dat (around HTML tag)
	h.keys("dat");
	assert_eq!(h.text(), "call(\"\", , {xyz}, )");

	// iw / aw / ip / ap
	let mut p = Harness::new("first word here\nsecond line\n\nsecond para\n");
	p.keys("wdiw");
	assert_eq!(p.text(), "first  here\nsecond line\n\nsecond para\n");
	p.keys("dap");
	assert_eq!(p.text(), "second para\n");
}

#[test]
fn vim_surround_ys_ds_cs() {
	let mut h = Harness::new("hello world");
	h.keys("ysiw\"");
	assert_eq!(h.text(), "\"hello\" world");
	h.keys("cs\"'");
	assert_eq!(h.text(), "'hello' world");
	h.keys("cs')");
	assert_eq!(h.text(), "(hello) world");
	h.keys("ds)");
	assert_eq!(h.text(), "hello world");
	h.keys("yss]");
	assert_eq!(h.text(), "[hello world]");
}

#[test]
fn visual_char_line_and_block_modes() {
	// Characterwise visual
	let mut h = Harness::new("alpha beta gamma");
	h.keys("v4ld");
	assert_eq!(h.text(), " beta gamma");

	// Linewise visual
	let mut l = Harness::new("line1\nline2\nline3\n");
	l.keys("Vj>");
	assert_eq!(l.text(), "  line1\n  line2\nline3\n");

	// Blockwise visual (`⌃V`): produces multi-line Selections and edits all
	// lines
	let mut b = Harness::new("aa11\nbb22\ncc33");
	b.keys("l<C-v>2jl");
	assert_eq!(b.sels.len(), 3, "VisualBlock should produce one Selection per line");
	assert_eq!(b.sels.as_slice()[0].range(), 1..3);
	assert_eq!(b.sels.as_slice()[1].range(), 6..8);
	assert_eq!(b.sels.as_slice()[2].range(), 11..13);
	b.keys("d");
	assert_eq!(b.text(), "a1\nb2\nc3");

	// VisualBlock `I` inserts simultaneously on every selected line
	let mut bi = Harness::new("one\ntwo\nthree");
	bi.keys("<C-v>2jI- <Esc>");
	assert_eq!(bi.text(), "- one\n- two\n- three");
}

#[test]
fn dot_repeat_with_inserted_text_and_counts() {
	let mut h = Harness::new("one two three four");
	h.keys("cwONE<Esc>");
	assert_eq!(h.text(), "ONE two three four");
	h.keys("w.");
	assert_eq!(h.text(), "ONE ONE three four");

	// Count override on `.`
	let mut d = Harness::new("a\nb\nc\nd\ne\n");
	d.keys("dd");
	assert_eq!(d.text(), "b\nc\nd\ne\n");
	d.keys("2.");
	assert_eq!(d.text(), "d\ne\n");
}

#[test]
fn registers_named_append_yank_clipboard_and_blackhole() {
	let mut h = Harness::new("alpha beta gamma");
	h.keys("\"ayw"); // yank "alpha " into a
	h.keys("w\"Ayw"); // append "beta " into A
	h.keys("yw"); // unnamed yank "beta " into "0 and ""
	h.keys("\"_dw"); // delete "beta " into black hole (does NOT clobber unnamed or "0)
	assert_eq!(h.vim.registers().read(Some('a'), None).unwrap().text, "alpha beta ");
	assert_eq!(h.vim.registers().read(Some('0'), None).unwrap().text, "beta ");
	assert_eq!(h.vim.registers().read(None, None).unwrap().text, "beta ");
	// System clipboard register `"+`
	h.keys("\"+yw");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("gamma"));
}

#[test]
fn shared_clipboard_preserves_yank_and_numbered_delete_history() {
	let mut h = Harness::new("one\ntwo\nthree\nfour");
	h.vim.set_clipboard(true);
	h.keys("Gyy");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("four"));
	h.keys("ggdd");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("one\n"));
	h.keys("cc");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("two\n"));
	h.keys("<Esc>\"1P\"2P\"0P");
	assert_eq!(h.text(), "four\none\ntwo\n\nthree\nfour");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("two\n"));
}

#[test]
fn explicit_registers_leave_shared_clipboard_and_its_shape_alone() {
	let mut h = Harness::new("one\ntwo");
	h.vim.set_clipboard(true);
	h.keys("Gyygg\"ayy");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("two"));
	h.keys("p");
	assert_eq!(h.text(), "one\ntwo\ntwo", "the final line had no line break");
	h.keys("V\"_d\"ap");
	assert_eq!(h.text(), "one\ntwo\none");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("two"));

	h.ctx.clipboard = Some("!".into());
	h.keys("p");
	assert_eq!(h.text(), "one\ntwo\no!ne", "an external copy replaces the linewise yank");
	h.vim.set_clipboard(false);
	h.keys("0x");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("!"));
}

#[test]
fn visual_changes_share_only_when_enabled_and_not_using_the_black_hole() {
	let mut h = Harness::new("cat dog");
	h.ctx.clipboard = Some("outside".into());
	h.keys("yy");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("outside"));
	h.vim.set_clipboard(true);
	h.keys("vllc");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("cat"));
	h.keys("<Esc>v\"_d");
	assert_eq!(h.text(), "dog");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("cat"));
}

#[test]
fn visual_puts_save_the_replaced_selection_for_the_next_normal_put() {
	for (put, expected) in [("p", "abbc"), ("P", "abbc"), ("\"aP", "abac")] {
		let mut h = Harness::new("abc");
		h.ctx.clipboard = Some("outside".into());
		h.keys("\"ayl"); // named a = "a"
		h.keys("lyl"); // unnamed = "b"
		h.keys("lv"); // select "c"
		h.keys(put);
		h.keys("p");
		assert_eq!(h.text(), expected, "{put}");
		assert_eq!(h.vim.registers().read(Some('a'), None).unwrap().text, "a");
		assert_eq!(h.ctx.clipboard.as_deref(), Some("outside"));
	}
}

#[test]
fn shared_clipboard_visual_puts_keep_block_rows_and_exchange_only_on_lowercase_p() {
	let mut h = Harness::new("ab\ncd");
	h.vim.set_clipboard(true);
	h.ctx.clipboard = Some("X".into());
	h.keys("<C-v>jp");
	assert_eq!(h.text(), "Xb\nXd");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("a\nc"));
	h.keys("0p");
	assert_eq!(h.text(), "Xab\nXcd");
	h.keys("0<C-v>jP");
	assert_eq!(h.text(), "aab\nccd");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("a\nc"));

	h.keys("0<C-v>jy");
	h.keys("p");
	assert_eq!(h.text(), "aaab\ncccd");
}

#[test]
fn macro_put_observes_the_delete_inside_replay() {
	let mut h = Harness::new("a\nb\nc\nd");
	h.vim.set_clipboard(true);
	h.keys("qaddpqj");
	assert_eq!(h.text(), "b\na\nc\nd");
	h.ctx.clipboard = Some("stale".into());
	h.keys("@a");
	assert_eq!(h.text(), "b\na\nd\nc");
	assert_eq!(h.ctx.clipboard.as_deref(), Some("c\n"));
}

#[test]
fn nested_macros_consult_the_current_register_without_treating_literals_as_puts() {
	let mut h = Harness::new("apple");
	h.vim.set_clipboard(true);
	h.keys("qafpqr.qb@aq@");
	assert!(!h.vim.needs_clipboard(KeyStroke::char('b')));
	h.keys("<Esc>qa\"+Pq@");
	assert!(h.vim.needs_clipboard(KeyStroke::char('b')));
	h.ctx.clipboard = Some("!".into());
	h.keys("b");
	assert_eq!(h.text(), "a.!ple");
}

#[test]
fn only_puts_request_the_clipboard_including_dot_and_macros() {
	let mut h = Harness::new("abc");
	let p = KeyStroke::char('p');
	assert!(!h.vim.needs_clipboard(p));
	h.keys("\"+");
	assert!(h.vim.needs_clipboard(p));
	h.keys("<Esc>");
	h.vim.set_clipboard(true);
	h.keys("q");
	assert!(!h.vim.can_map(p));
	h.keys("a");
	assert!(h.vim.can_map(p));
	assert!(!h.vim.can_map(KeyStroke::char('q')));
	h.ctx.clipboard = Some("X".into());
	h.keys("Pq@");
	assert!(h.vim.needs_clipboard(KeyStroke::char('a')));
	h.ctx.clipboard = Some("Y".into());
	h.keys("a");
	assert!(h.vim.needs_clipboard(KeyStroke::char('.')));
	h.ctx.clipboard = Some("Z".into());
	h.keys(".");
	assert_eq!(h.text(), "ZYXabc");
	for prefix in ["f", "r", "\"", "m", "vF"] {
		h.keys(prefix);
		assert!(!h.vim.can_map(p), "{prefix}");
		assert!(!h.vim.needs_clipboard(p), "{prefix}");
		h.keys("<Esc>");
	}
	for prefix in ["i", "d", ":", "\"a", "v\"1"] {
		h.keys(prefix);
		assert!(!h.vim.needs_clipboard(p), "{prefix}");
		h.keys("<Esc>");
	}
}

#[test]
fn marks_jump_exact_linewise_and_remap_through_edits() {
	let mut h = Harness::new("first\n  second\nthird");
	h.keys("jllma"); // mark 'a' on 's' of "  second" (offset 8)
	h.keys("ggOprepended<Esc>"); // insert a line above: shifts mark 'a' down by 10 bytes!
	h.keys("G");
	h.keys("`a");
	assert_eq!(h.rope.byte_to_line(h.head()), 2);
	assert_eq!(h.rope.text(h.head()..h.head() + 6), "second");
	h.keys("''"); // jump back to last jump (G -> line 3 "third")
	assert_eq!(h.rope.byte_to_line(h.head()), 3);
}

#[test]
fn macros_record_replay_and_count() {
	let mut h = Harness::new("a\nb\nc\nd\n");
	// Record macro `a`: wrap current line in `[...]` and move down.
	h.keys("qaI[<Esc>A]<Esc>jq");
	assert_eq!(h.text(), "[a]\nb\nc\nd\n");
	h.keys("2@a");
	assert_eq!(h.text(), "[a]\n[b]\n[c]\nd\n");
	h.keys("@@");
	assert_eq!(h.text(), "[a]\n[b]\n[c]\n[d]\n");
}

#[test]
fn nested_macros_share_one_event_budget_per_replay() {
	let mut h = Harness::new(&"x".repeat(128));
	h.keys("qblq");
	h.keys("qa100@b0q");
	h.keys("100@a");
	// Each iteration costs 106 events: `100@b`, 100 moves, then `0`.
	// After 94 iterations only the prefix and 31 moves fit, not the `0`.
	assert_eq!(h.head(), 31);
	h.keys("@b");
	assert_eq!(h.head(), 32);
}

#[test]
fn macro_dot_repeats_keep_only_edits_within_the_shared_budget() {
	// Each replay costs two events: `.` and the `x` it repeats. The initial
	// `x` and recording the macro also delete one character each.
	let edits = crate::MAX_MACRO_STEPS / 2;
	let mut h = Harness::new(&format!("{}end", "x".repeat(edits + 2)));
	h.keys("xqa.q");
	h.keys(&format!("{}@a", edits + 1));
	assert_eq!(h.text(), "end");
}

#[test]
fn truncated_visual_macro_returns_a_normal_mode_caret() {
	let mut h = Harness::new("abcdef");
	h.keys("qa0vll<Esc>0q");
	// Six events per iteration. The final `0vll` selects `abc` but the
	// recorded Escape does not fit, so replay must cancel at the `c`.
	h.keys("2000@a");
	assert_eq!(h.vim.mode(), VimMode::Normal);
	assert_eq!(h.sels.primary().range(), 2..2);
}

#[test]
fn truncated_macro_does_not_consume_the_next_key() {
	let mut h = Harness::new("abc");
	h.keys("qblq");
	h.keys("qa@bq");
	// Three events per iteration (`@`, `b`, `l`), cut off after a lone `@`.
	h.keys("4000@a");
	assert_eq!(h.head(), 2);
	h.keys("0");
	assert_eq!(h.head(), 0);
}

#[test]
fn swallows_exactly_the_chords_without_a_command() {
	for start in ["20j", "20jv"] {
		for c in 'a'..='z' {
			for alt in [false, true] {
				let mut h = Harness::new(&"alpha beta\n".repeat(40));
				h.keys(start);
				let stroke =
					KeyStroke { key: VimKey::Char(c), mods: VimMods { ctrl: true, alt, shift: false } };
				let swallows = h.vim.swallows(stroke);
				let mode = h.vim.mode();
				let out = h.key(stroke);
				let cancels = stroke.is_cancel();
				let ran = cancels || out.sels.is_some() || out.action.is_some() || h.vim.mode() != mode;
				assert_eq!(swallows, !ran, "{start} then {stroke}");
			}
		}
	}
	let mut h = Harness::new("alpha\n");
	let free = KeyStroke::ctrl('k');
	assert!(h.vim.swallows(free));
	h.keys("d");
	assert!(!h.vim.swallows(free), "it ends the operator");
	h.keys("<Esc>i");
	assert!(!h.vim.swallows(free), "Insert mode leaves it to the host");
}

#[test]
fn ex_commands_substitute_sort_goto_and_host_cmds() {
	let mut h = Harness::new("foo bar foo\nFOO baz\nalpha\n");
	h.keys(":%s/foo/qux/gi<CR>");
	assert_eq!(h.text(), "qux bar qux\nqux baz\nalpha\n");

	// Visual range substitution `:'<,'>s/...`
	h.keys("ggVj:s/qux/X/g<CR>");
	assert_eq!(h.text(), "X bar X\nX baz\nalpha\n");

	// Sort
	let mut s = Harness::new("charlie\nalpha\nbravo\nalpha\n");
	s.keys(":sort u<CR>");
	assert_eq!(s.text(), "alpha\nbravo\ncharlie\n");

	// Line jump
	s.keys(":3<CR>");
	assert_eq!(s.rope.byte_to_line(s.head()), 2);

	// Host commands
	s.keys(":w<CR>");
	assert_eq!(s.last.ex, Some(ExCommand::Write { path: None }));
	s.keys(":wq<CR>");
	assert_eq!(s.last.ex, Some(ExCommand::WriteQuit));
	s.keys(":q!<CR>");
	assert_eq!(s.last.ex, Some(ExCommand::Quit { force: true }));
	s.keys(":e foo.rs<CR>");
	assert_eq!(s.last.ex, Some(ExCommand::Edit(String::from("foo.rs"))));
	s.keys(":vs bar.rs<CR>");
	assert_eq!(
		s.last.ex,
		Some(ExCommand::Split { vertical: true, path: Some(String::from("bar.rs")) })
	);
	s.keys(":sp<CR>");
	assert_eq!(s.last.ex, Some(ExCommand::Split { vertical: false, path: None }));
	s.keys(":set relativenumber<CR>");
	assert_eq!(s.last.ex, Some(ExCommand::SetOption(VimOption::RelativeNumber(true))));
	assert!(s.vim.relative_numbers());
	s.keys(":set nowrap<CR>");
	assert_eq!(s.last.ex, Some(ExCommand::SetOption(VimOption::Wrap(false))));
}

#[test]
fn a_pending_block_surround_follows_edits() {
	let edit = |text: &str, range: std::ops::Range<usize>, new: &str, notify: bool| {
		let mut h = Harness::new(text);
		h.keys("<C-v>jS");
		let cs = ChangeSet::replace(h.rope.len(), range, new);
		h.rope.apply(&cs);
		if notify {
			h.vim.on_changes(&cs);
		}
		h.sels = Selections::caret(0);
		h.keys(")");
		h.text()
	};
	assert_eq!(edit("hello\nworld", 0..0, "", true), "(h)ello\n(w)orld");
	assert_eq!(edit("hello\nworld", 0..0, "ab\n", true), "ab\n(h)ello\n(w)orld");
	assert_eq!(edit("hello\nworld", 1..1, "é", true), "(h)éello\n(w)orld");
	// The second line goes, then both.
	assert_eq!(edit("hello\nworld", 5..11, "", true), "(h)ello");
	assert_eq!(edit("hello\nworld", 0..11, "", true), "");
	// Ranges that were not remapped stay inside the text, on char boundaries.
	assert_eq!(edit("hello\nworld", 5..11, "", false), "(h)ello()");
	assert_eq!(edit("hello\nworld", 0..11, "ééé", false), "()ééé()");
}

#[test]
fn a_deleted_block_surround_keeps_the_caret_and_last_edit() {
	let mut h = Harness::new("xkeep\nalpha\nbeta\ntail");
	h.keys("xj<C-v>jS");
	let cs = ChangeSet::delete(h.rope.len(), 5..16);
	h.rope.apply(&cs);
	h.sels.map(&cs);
	h.vim.on_changes(&cs);
	h.keys(")");
	assert_eq!(h.head(), 5);
	h.keys(".");
	assert_eq!(h.text(), "keep\nail");
}
