//! Pure Vim modal editing state machine over `stencil-textbuf`.
//!
//! Zero UI dependencies: operates directly on [`Rope`], [`Selections`], and
//! [`ChangeSet`], returning a structured [`VimOutcome`] for the host editor
//! view to apply.

pub mod ex;
pub mod key;
pub mod marks;
pub mod mode;
pub mod motion;
pub mod operator;
pub mod registers;
pub mod textobj;
pub mod vimrc;
pub mod visual;

#[cfg(test)]
mod tests;

use std::ops::Range;

use stencil_hash::HashMap;
use stencil_textbuf::{Bias, ChangeSet, Rope, Selection, Selections};

pub use self::{
	ex::{ExCommand, VimOption},
	key::{KeyStroke, VimKey, VimMods},
	marks::Marks,
	mode::{CaretKind, CmdPrompt, VimMode},
	motion::{CharFind, MotionKind, SearchDir, SearchState},
	operator::{CommentTokens, Operator},
	registers::{RegisterBank, RegisterEntry, RegisterKind},
	textobj::{TextObj, TextObjKind},
	visual::VisualState,
};
use self::{
	motion::{
		MotionResult, clamp_normal, first_non_blank, line_span_with_break, motion_range,
		next_char_boundary, prev_char_boundary,
	},
	visual::{build_selections, operator_ranges},
};

/// Maximum nested macro replay depth to guard against recursive macros.
const MAX_MACRO_DEPTH: usize = 16;

/// Maximum events in one replay, including nested macros and dot-repeats.
const MAX_MACRO_STEPS: usize = 10_000;

/// Read-only context supplied by the host view on each key event.
#[derive(Clone, Debug)]
pub struct VimContext {
	/// Indentation unit (e.g. `"\t"` or `"    "`).
	pub indent_unit:   String,
	/// Dominant line ending (`"\n"`, `"\r\n"`, or `"\r"`).
	pub eol:           String,
	/// Grammar comment delimiters for `gc` / `gcc`.
	pub comments:      CommentTokens,
	/// First visible 0-based document line in the viewport (for `H`/`M`/`L`).
	pub first_line:    usize,
	/// Number of visible lines in the viewport (for `H`/`M`/`L`, `⌃D`/`⌃U`,
	/// `⌃F`/`⌃B`).
	pub visible_lines: usize,
	/// System clipboard text, if available (see [`VimState::needs_clipboard`]).
	pub clipboard:     Option<String>,
}

impl Default for VimContext {
	fn default() -> Self {
		Self {
			indent_unit:   String::from("\t"),
			eol:           String::from("\n"),
			comments:      CommentTokens::default(),
			first_line:    0,
			visible_lines: 30,
			clipboard:     None,
		}
	}
}

/// Viewport scroll directive emitted by `zz`, `zt`, `zb`, `⌃D`, `⌃U`, `⌃F`,
/// `⌃B`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollCmd {
	/// `zz`: center the cursor line in the viewport.
	Center,
	/// `zt`: place the cursor line at the top of the viewport.
	Top,
	/// `zb`: place the cursor line at the bottom of the viewport.
	Bottom,
	/// Relative line scroll delta (positive = down, negative = up).
	Lines(i32),
}

/// Undo / redo / jump-list host action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostAction {
	/// `u`: undo `count` steps.
	Undo(usize),
	/// `⌃R`: redo `count` steps.
	Redo(usize),
	/// `⌃O`: jump backward in the global jump list.
	JumpBack,
	/// `⌃I`: jump forward in the global jump list.
	JumpForward,
}

/// Result returned by [`VimState::handle_key`].
#[derive(Clone, Debug, Default)]
pub struct VimOutcome {
	/// Whether Vim consumed the key stroke (`false` lets normal Insert typing
	/// flow through).
	pub handled:    bool,
	/// Document edits to apply as a single undoable transaction.
	pub changes:    Option<ChangeSet>,
	/// Updated selections to set on the view.
	pub sels:       Option<Selections>,
	/// Viewport scroll command (`zz`/`zt`/`zb`, `⌃D`/`⌃U`, `⌃F`/`⌃B`).
	pub scroll:     Option<ScrollCmd>,
	/// Host action (`u`, `⌃R`, `⌃O`, `⌃I`).
	pub action:     Option<HostAction>,
	/// Ex command for the host (`:w`, `:q`, `:wq`, `:e`, `:vs`, `:sp`, `:set`,
	/// `:noh`).
	pub ex:         Option<ExCommand>,
	/// Text to place on the system clipboard after accepting the command.
	pub clipboard:  Option<String>,
	/// If `Some(from_offset)`, a large jump motion occurred starting from
	/// `from_offset`.
	pub jump_from:  Option<usize>,
	/// Whether the document was modified in a way that requires writable access.
	pub needs_edit: bool,
}

/// Snapshot of Vim status for toolbars, status bars, and command bars.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VimStatus {
	/// Current mode.
	pub mode:      VimMode,
	/// Caret shape for the current mode.
	pub caret:     CaretKind,
	/// Pending operator / count / prefix keys (e.g. `"2d"`, `"g"`, `"\"a"`).
	pub pending:   String,
	/// Macro register currently being recorded (`Some('a')` => `recording @a`).
	pub recording: Option<char>,
	/// Active command-line prompt and buffer text, when in
	/// [`VimMode::CommandLine`].
	pub cmdline:   Option<(CmdPrompt, String)>,
	/// Transient status or error message.
	pub message:   Option<String>,
	/// Whether `message` is an error.
	pub is_error:  bool,
	/// Active search highlight pattern (cleared by `:noh`).
	pub search:    Option<String>,
}

/// A recorded input event for dot-repeat (`.`) and macros (`q`/`@`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum RecordedEvent {
	/// A keystroke dispatched through `handle_key`.
	Key(KeyStroke),
	/// A put and its register, so replay can request the clipboard without
	/// mistaking a literal `p` (a register name, `fp`, etc.) for a put.
	Put(KeyStroke, Option<char>),
	/// Dot repeat or the register after `@`, not a literal `.` or `@`.
	Replay(KeyStroke),
	/// Committed text inserted while in Insert or Replace mode.
	InsertText(String),
	/// Backspace while in Insert mode.
	InsertBackspace,
	/// Enter while in Insert mode.
	InsertNewline,
	/// Tab while in Insert mode.
	InsertTab,
}

/// Multi-key prefix currently being awaited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingPrefix {
	/// Expecting a register name after `"`.
	Register,
	/// Expecting second key after `g` (e.g. `gg`, `ge`, `gE`, `g_`, `gu`, `gU`,
	/// `g~`, `gc`, `gJ`).
	G,
	/// Expecting second key after `z` (`zz`, `zt`, `zb`).
	Z,
	/// Expecting a character for `f`/`F`/`t`/`T`.
	FindChar { forward: bool, till: bool },
	/// Expecting a replacement character after `r`.
	ReplaceChar,
	/// Expecting a mark name after `m`.
	SetMark,
	/// Expecting a mark name after `'` (linewise) or `` ` `` (exact).
	GotoMark { linewise: bool },
	/// Expecting a macro register name after `q`.
	StartMacro,
	/// Expecting a macro register name after `@`.
	PlayMacro,
	/// Expecting a text object char after `i` or `a` (in `OperatorPending` or
	/// Visual).
	TextObj { around: bool },
	/// Expecting the surrounding char after `ys<motion/textobj>` or visual `S`.
	SurroundChar { range: (usize, usize), kind: MotionKind, block: bool },
	/// Expecting target delimiter after `ds`.
	SurroundDelete,
	/// Expecting old delimiter after `cs`.
	SurroundChangeOld,
	/// Expecting new delimiter after `cs<old>`.
	SurroundChangeNew(char),
}

/// Pending operator state when in [`VimMode::OperatorPending`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingOp {
	op:    Operator,
	count: Option<usize>,
}

/// Stateful Vim modal editing engine for a single editor view.
#[derive(Clone, Debug)]
pub struct VimState {
	mode:             VimMode,
	/// Count accumulated before a motion or operator.
	count:            Option<usize>,
	/// Selected register (`"x`).
	register:         Option<char>,
	/// Pending multi-key prefix.
	prefix:           Option<PendingPrefix>,
	/// Pending operator (`d`, `c`, `y`, ...).
	pending_op:       Option<PendingOp>,
	/// Visual selection anchor/head.
	visual:           VisualState,
	/// Last visual selection line bounds (for `:'<,'>`).
	last_visual:      Option<(usize, usize)>,
	/// Goal character column for vertical motions (`j`/`k`).
	goal_col:         Option<u32>,
	/// Last `f`/`F`/`t`/`T` character find (for `;` and `,`).
	last_find:        Option<CharFind>,
	/// Persistent search state (`/`, `?`, `*`, `#`, `n`, `N`).
	search:           SearchState,
	/// Register bank.
	registers:        RegisterBank,
	/// Buffer-local marks.
	marks:            Marks,
	/// Command-line buffer (for `:`, `/`, `?`).
	cmdline:          String,
	/// Command-line history.
	cmd_history:      Vec<String>,
	/// Transient status/error message.
	message:          Option<(String, bool)>,
	/// Pending visual block ranges for `VisualBlock` `I`/`A` multi-line insert
	/// or `S` surround.
	block_ranges:     Vec<Range<usize>>,
	/// Active dot-repeat capture buffer while an editing command / Insert
	/// session is in progress.
	dot_capture:      Option<Vec<RecordedEvent>>,
	/// Current command's raw key buffer (promoted to `dot_capture` when an edit
	/// occurs).
	cmd_keys:         Vec<RecordedEvent>,
	/// Last completed editing command sequence (replayed by `.`).
	last_dot:         Option<Vec<RecordedEvent>>,
	/// Active macro recording: `(register_lowercase, append, events)`.
	recording:        Option<(char, bool, Vec<RecordedEvent>)>,
	/// Stored macros by lowercase register name `a`–`z`.
	macros:           HashMap<char, Vec<RecordedEvent>>,
	/// Last replayed macro register (for `@@`).
	last_macro:       Option<char>,
	/// Current replay recursion depth (disables dot/macro recording while
	/// replaying).
	replaying:        usize,
	/// Events consumed across all frames of the current replay.
	replay_steps:     usize,
	/// A replay's writes aren't delivered to the host until it returns.
	replay_clipboard: Option<String>,
	/// Whether the view is currently showing relative line numbers.
	relative_numbers: bool,
}

impl Default for VimState {
	fn default() -> Self {
		Self::new()
	}
}

impl VimState {
	/// Creates a fresh Vim state in [`VimMode::Normal`].
	#[must_use]
	pub fn new() -> Self {
		Self {
			mode:             VimMode::Normal,
			count:            None,
			register:         None,
			prefix:           None,
			pending_op:       None,
			visual:           VisualState::default(),
			last_visual:      None,
			goal_col:         None,
			last_find:        None,
			search:           SearchState::default(),
			registers:        RegisterBank::default(),
			marks:            Marks::default(),
			cmdline:          String::new(),
			cmd_history:      Vec::new(),
			message:          None,
			block_ranges:     Vec::new(),
			dot_capture:      None,
			cmd_keys:         Vec::new(),
			last_dot:         None,
			recording:        None,
			macros:           HashMap::default(),
			last_macro:       None,
			replaying:        0,
			replay_steps:     0,
			replay_clipboard: None,
			relative_numbers: false,
		}
	}

	/// Current Vim mode.
	#[must_use]
	pub const fn mode(&self) -> VimMode {
		self.mode
	}

	/// Caret shape for the current mode.
	#[must_use]
	pub const fn caret_kind(&self) -> CaretKind {
		self.mode.caret_kind()
	}

	/// Whether relative line numbers were enabled via `:set relativenumber`.
	#[must_use]
	pub const fn relative_numbers(&self) -> bool {
		self.relative_numbers
	}

	/// Sets relative line numbers state.
	pub const fn set_relative_numbers(&mut self, on: bool) {
		self.relative_numbers = on;
	}

	/// Mirrors unnamed writes to the system clipboard and uses it for puts.
	pub const fn set_clipboard(&mut self, enabled: bool) {
		self.registers.share_clipboard = enabled;
	}

	/// Whether the host should supply clipboard text for this key. A dot
	/// repeat or macro can put too, including from a nested replay.
	#[must_use]
	pub fn needs_clipboard(&self, stroke: KeyStroke) -> bool {
		match self.recorded_key(stroke) {
			RecordedEvent::Put(_, reg) => self.registers.uses_clipboard(reg),
			RecordedEvent::Replay(key) => self.replay_needs_clipboard(key, &mut 0),
			_ => false,
		}
	}

	fn replay_needs_clipboard(&self, key: KeyStroke, visited: &mut u32) -> bool {
		let events = match key.plain_char() {
			Some('.') => self.last_dot.as_ref(),
			Some(ch) => {
				let Some(reg) = self.macro_register(ch) else {
					return false;
				};
				// Look at each register once, even in recursive macros.
				let bit = 1 << (reg as u32 - 'a' as u32);
				if *visited & bit != 0 {
					return false;
				}
				*visited |= bit;
				self.macros.get(&reg)
			},
			None => return false,
		};
		events.is_some_and(|events| {
			events.iter().any(|event| match event {
				RecordedEvent::Put(_, reg) => self.registers.uses_clipboard(*reg),
				RecordedEvent::Replay(key) => self.replay_needs_clipboard(*key, visited),
				_ => false,
			})
		})
	}

	fn macro_register(&self, ch: char) -> Option<char> {
		match ch {
			'@' => self.last_macro,
			'a'..='z' | 'A'..='Z' => Some(ch.to_ascii_lowercase()),
			_ => None,
		}
	}

	fn put_register(&mut self, ctx: &VimContext) -> Option<RegisterEntry> {
		let clipboard = self
			.replay_clipboard
			.as_deref()
			.or(ctx.clipboard.as_deref());
		self.registers.read(self.register.take(), clipboard)
	}

	/// Access to the register bank.
	#[must_use]
	pub const fn registers(&self) -> &RegisterBank {
		&self.registers
	}

	/// Access to the buffer marks.
	#[must_use]
	pub const fn marks(&self) -> &Marks {
		&self.marks
	}

	/// Current search state.
	#[must_use]
	pub const fn search(&self) -> &SearchState {
		&self.search
	}

	/// Resets mode to Normal (clearing pending operators/counts/cmdline).
	pub fn reset_to_normal(&mut self) {
		self.mode = VimMode::Normal;
		self.count = None;
		self.register = None;
		self.prefix = None;
		self.block_ranges = Vec::new();
		self.pending_op = None;
		self.cmdline.clear();
		self.cmd_keys.clear();
		self.dot_capture = None;
	}

	/// Remaps marks, visual anchors and the ranges of a pending block surround
	/// through an external or local edit.
	pub fn on_changes(&mut self, changes: &ChangeSet) {
		self.marks.map_changes(changes);
		self.visual.map_changes(changes);
		// Text inserted at the edge of a range stays outside it; a range whose
		// text is gone goes with it.
		let mut mapper = changes.mapper();
		self.block_ranges.retain_mut(|r| {
			let was_empty = r.start == r.end;
			r.start = mapper.map(r.start, Bias::After);
			r.end = mapper.map(r.end, Bias::Before).max(r.start);
			was_empty || r.start < r.end
		});
	}

	/// Records text inserted while in Insert or Replace mode for `.` and macros.
	pub fn record_insert_text(&mut self, text: &str) {
		if self.replaying > 0 || text.is_empty() {
			return;
		}
		if matches!(self.mode, VimMode::Insert | VimMode::Replace) {
			if let Some(buf) = &mut self.dot_capture {
				if let Some(RecordedEvent::InsertText(prev)) = buf.last_mut() {
					prev.push_str(text);
				} else {
					buf.push(RecordedEvent::InsertText(text.to_owned()));
				}
			}
			if let Some((_, _, rec)) = &mut self.recording {
				if let Some(RecordedEvent::InsertText(prev)) = rec.last_mut() {
					prev.push_str(text);
				} else {
					rec.push(RecordedEvent::InsertText(text.to_owned()));
				}
			}
		}
	}

	/// Records an Insert-mode special edit (`Backspace`, `Enter`, `Tab`) for `.`
	/// and macros.
	pub fn record_insert_special(&mut self, key: VimKey) {
		if self.replaying > 0 || !matches!(self.mode, VimMode::Insert | VimMode::Replace) {
			return;
		}
		let ev = match key {
			VimKey::Backspace => RecordedEvent::InsertBackspace,
			VimKey::Enter => RecordedEvent::InsertNewline,
			VimKey::Tab => RecordedEvent::InsertTab,
			_ => return,
		};
		if let Some(buf) = &mut self.dot_capture {
			buf.push(ev.clone());
		}
		if let Some((_, _, rec)) = &mut self.recording {
			rec.push(ev);
		}
	}

	/// Returns a status snapshot for the UI.
	#[must_use]
	pub fn status(&self) -> VimStatus {
		let pending = self.format_pending();
		let cmdline = match self.mode {
			VimMode::CommandLine(prompt) => Some((prompt, self.cmdline.clone())),
			_ => None,
		};
		let (message, is_error) = match &self.message {
			Some((m, e)) => (Some(m.clone()), *e),
			None => (None, false),
		};
		let search = (self.search.highlight && !self.search.pattern.is_empty())
			.then(|| self.search.pattern.clone());
		VimStatus {
			mode: self.mode,
			caret: self.mode.caret_kind(),
			pending,
			recording: self.recording.as_ref().map(|(c, ..)| *c),
			cmdline,
			message,
			is_error,
			search,
		}
	}

	fn format_pending(&self) -> String {
		let mut out = String::new();
		if let Some(r) = self.register {
			out.push('"');
			out.push(r);
		}
		if let Some(op) = self.pending_op {
			if let Some(n) = op.count {
				out.push_str(&n.to_string());
			}
			out.push_str(match op.op {
				Operator::Delete => "d",
				Operator::Change => "c",
				Operator::Yank => "y",
				Operator::Indent => ">",
				Operator::Outdent => "<",
				Operator::Lowercase => "gu",
				Operator::Uppercase => "gU",
				Operator::SwapCase => "g~",
				Operator::Comment => "gc",
				Operator::SurroundAdd => "ys",
			});
		}
		if let Some(n) = self.count {
			out.push_str(&n.to_string());
		}
		if let Some(p) = self.prefix {
			match p {
				PendingPrefix::Register => out.push('"'),
				PendingPrefix::G => out.push('g'),
				PendingPrefix::Z => out.push('z'),
				PendingPrefix::FindChar { forward: true, till: false } => out.push('f'),
				PendingPrefix::FindChar { forward: false, till: false } => out.push('F'),
				PendingPrefix::FindChar { forward: true, till: true } => out.push('t'),
				PendingPrefix::FindChar { forward: false, till: true } => out.push('T'),
				PendingPrefix::ReplaceChar => out.push('r'),
				PendingPrefix::SetMark => out.push('m'),
				PendingPrefix::GotoMark { linewise: true } => out.push('\''),
				PendingPrefix::GotoMark { linewise: false } => out.push('`'),
				PendingPrefix::StartMacro => out.push('q'),
				PendingPrefix::PlayMacro => out.push('@'),
				PendingPrefix::TextObj { around: false } => out.push('i'),
				PendingPrefix::TextObj { around: true } => out.push('a'),
				PendingPrefix::SurroundChar { .. } => {},
				PendingPrefix::SurroundDelete => out.push_str("ds"),
				PendingPrefix::SurroundChangeOld => out.push_str("cs"),
				PendingPrefix::SurroundChangeNew(old) => {
					out.push_str("cs");
					out.push(old);
				},
			}
		}
		out
	}

	/// Whether the current mode has no command for the Ctrl or Alt chord
	/// `stroke` and [`Self::handle_key`] would only keep it from the text: a
	/// host may run its own command on it instead. Never while a command is
	/// under way, which the stroke would end.
	#[must_use]
	pub const fn swallows(&self, stroke: KeyStroke) -> bool {
		let visual = match self.mode {
			VimMode::Normal => false,
			VimMode::Visual | VimMode::VisualLine | VimMode::VisualBlock => true,
			VimMode::Insert
			| VimMode::Replace
			| VimMode::OperatorPending
			| VimMode::CommandLine(_) => return false,
		};
		if !(stroke.mods.ctrl || stroke.mods.alt)
			|| stroke.is_cancel()
			|| self.prefix.is_some()
			|| self.pending_op.is_some()
			|| self.count.is_some()
			|| self.register.is_some()
		{
			return false;
		}
		match stroke.ctrl_char() {
			Some('v' | 'd' | 'u' | 'f' | 'b') => false,
			Some('r' | 'o' | 'i') => visual,
			// The motion keys move whatever is held with them.
			_ => !matches!(
				stroke.key,
				VimKey::Left
					| VimKey::Right
					| VimKey::Up
					| VimKey::Down
					| VimKey::Home
					| VimKey::End
					| VimKey::PageUp
					| VimKey::PageDown
			),
		}
	}

	/// Literal arguments to a command and the key that ends a recording
	/// must reach Vim without being remapped, and so must a `0` that extends
	/// a count.
	#[must_use]
	pub fn can_map(&self, stroke: KeyStroke) -> bool {
		self.prefix.is_none()
			&& !self.stops_recording(stroke)
			&& !(self.count.is_some() && stroke.plain_char() == Some('0'))
	}

	fn stops_recording(&self, stroke: KeyStroke) -> bool {
		self.mode == VimMode::Normal
			&& self.prefix.is_none()
			&& self.recording.is_some()
			&& stroke.plain_char() == Some('q')
	}

	fn recorded_key(&self, stroke: KeyStroke) -> RecordedEvent {
		match (self.mode, self.prefix, stroke.plain_char()) {
			(mode, None, Some('p' | 'P')) if mode == VimMode::Normal || mode.is_visual() => {
				RecordedEvent::Put(stroke, self.register)
			},
			(VimMode::Normal, None, Some('.'))
			| (VimMode::Normal, Some(PendingPrefix::PlayMacro), Some('@' | 'a'..='z' | 'A'..='Z')) => {
				RecordedEvent::Replay(stroke)
			},
			_ => RecordedEvent::Key(stroke),
		}
	}

	/// Processes a single key stroke against `rope` and `sels`.
	pub fn handle_key(
		&mut self,
		stroke: KeyStroke,
		rope: &Rope,
		sels: &Selections,
		ctx: &VimContext,
	) -> VimOutcome {
		// Record into active macro unless we are stopping macro recording (`q` in
		// Normal).
		if self.replaying == 0
			&& self.recording.is_some()
			&& !self.stops_recording(stroke)
			&& (!matches!(self.mode, VimMode::Insert | VimMode::Replace) || stroke.is_cancel())
		{
			let event = self.recorded_key(stroke);
			if let Some((_, _, rec)) = &mut self.recording {
				rec.push(event);
			}
		}

		// Clear transient message on next key unless we're in command-line mode.
		if !matches!(self.mode, VimMode::CommandLine(_)) {
			self.message = None;
		}

		match self.mode {
			VimMode::Insert | VimMode::Replace => self.handle_insert_or_replace(stroke, rope, sels),
			VimMode::CommandLine(prompt) => self.handle_cmdline(stroke, prompt, rope, sels, ctx),
			VimMode::Normal | VimMode::OperatorPending => self.handle_normal(stroke, rope, sels, ctx),
			VimMode::Visual | VimMode::VisualLine | VimMode::VisualBlock => {
				self.handle_visual(stroke, rope, sels, ctx)
			},
		}
	}

	fn handle_insert_or_replace(
		&mut self,
		stroke: KeyStroke,
		rope: &Rope,
		sels: &Selections,
	) -> VimOutcome {
		if stroke.is_cancel() {
			// Finalize dot-repeat capture if active.
			if self.replaying == 0
				&& let Some(mut buf) = self.dot_capture.take()
			{
				buf.push(RecordedEvent::Key(KeyStroke::esc()));
				self.last_dot = Some(buf);
			}
			self.mode = VimMode::Normal;
			self.cmd_keys.clear();
			self.goal_col = None;
			// Vim moves the caret one character left on leaving Insert (if not at
			// line start).
			let head = sels.primary().head;
			let line_start = rope.line_to_byte(rope.byte_to_line(head.min(rope.len())));
			let next_pos = if head > line_start {
				clamp_normal(rope, prev_char_boundary(rope, head))
			} else {
				clamp_normal(rope, head)
			};
			return VimOutcome {
				handled: true,
				sels: Some(Selections::caret(next_pos)),
				..VimOutcome::default()
			};
		}
		// Let the host handle actual Insert/Replace typing and editing keys.
		VimOutcome::default()
	}

	fn handle_cmdline(
		&mut self,
		stroke: KeyStroke,
		prompt: CmdPrompt,
		rope: &Rope,
		sels: &Selections,
		ctx: &VimContext,
	) -> VimOutcome {
		if stroke.is_cancel() {
			self.mode = VimMode::Normal;
			self.cmdline.clear();
			return VimOutcome { handled: true, ..VimOutcome::default() };
		}
		match stroke.key {
			VimKey::Backspace => {
				if self.cmdline.pop().is_none() {
					self.mode = VimMode::Normal;
				}
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			VimKey::Enter => {
				let line = std::mem::take(&mut self.cmdline);
				self.mode = VimMode::Normal;
				if !line.is_empty() {
					self.cmd_history.push(line.clone());
				}
				match prompt {
					CmdPrompt::Ex => self.execute_ex(&line, rope, sels, ctx),
					CmdPrompt::SearchForward | CmdPrompt::SearchBackward => {
						let dir = if prompt == CmdPrompt::SearchForward {
							SearchDir::Forward
						} else {
							SearchDir::Backward
						};
						self.execute_search(&line, dir, false, rope, sels)
					},
				}
			},
			VimKey::Char(c) if !stroke.mods.ctrl && !stroke.mods.alt => {
				self.cmdline.push(c);
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			_ => VimOutcome { handled: true, ..VimOutcome::default() },
		}
	}

	fn execute_ex(
		&mut self,
		line: &str,
		rope: &Rope,
		sels: &Selections,
		ctx: &VimContext,
	) -> VimOutcome {
		let cur = sels.primary().head.min(rope.len());
		let cur_line = rope.byte_to_line(cur);
		let res = ex::execute(line, rope, cur_line, self.last_visual, &ctx.eol);
		if let Some(msg) = res.message {
			self.message = Some((msg, res.error));
		}
		if res.command == Some(ExCommand::NoHlSearch) {
			self.search.highlight = false;
		}
		if let Some(ExCommand::SetOption(VimOption::RelativeNumber(on))) = res.command {
			self.relative_numbers = on;
		}
		if let Some(cs) = &res.changes {
			self.on_changes(cs);
		}
		let jump_from = if res.jump {
			self.marks.set_last_jump(cur);
			Some(cur)
		} else {
			None
		};
		let needs_edit = res.changes.is_some();
		VimOutcome {
			handled: true,
			changes: res.changes,
			sels: res.sels,
			ex: res.command,
			jump_from,
			needs_edit,
			..VimOutcome::default()
		}
	}

	fn execute_search(
		&mut self,
		pattern: &str,
		dir: SearchDir,
		whole_word: bool,
		rope: &Rope,
		sels: &Selections,
	) -> VimOutcome {
		let pat = if pattern.is_empty() {
			self.search.pattern.clone()
		} else {
			pattern.clone_into(&mut self.search.pattern);
			self.search.dir = dir;
			self.search.whole_word = whole_word;
			pattern.to_owned()
		};
		if pat.is_empty() {
			return VimOutcome { handled: true, ..VimOutcome::default() };
		}
		self.search.highlight = true;
		let cur = sels.primary().head.min(rope.len());
		if let Some(hit) = motion::search_next(rope, cur, &pat, dir, self.search.whole_word, 1) {
			self.marks.set_last_jump(cur);
			VimOutcome {
				handled: true,
				sels: Some(Selections::caret(clamp_normal(rope, hit.start))),
				jump_from: Some(cur),
				..VimOutcome::default()
			}
		} else {
			self.message = Some((format!("E486: Pattern not found: {pat}"), true));
			VimOutcome { handled: true, ..VimOutcome::default() }
		}
	}

	fn handle_normal(
		&mut self,
		stroke: KeyStroke,
		rope: &Rope,
		sels: &Selections,
		ctx: &VimContext,
	) -> VimOutcome {
		if stroke.is_cancel() {
			self.reset_to_normal();
			return VimOutcome { handled: true, ..VimOutcome::default() };
		}

		// Track raw keys for dot-repeat unless we're pressing `.` itself or
		// replaying.
		let is_dot_trigger =
			self.prefix.is_none() && self.pending_op.is_none() && stroke.plain_char() == Some('.');
		if self.replaying == 0 && !is_dot_trigger {
			self.cmd_keys.push(self.recorded_key(stroke));
		}

		let cur = clamp_normal(rope, sels.primary().head);

		// 1. Resolve active multi-key prefix first.
		if let Some(prefix) = self.prefix.take() {
			return self.resolve_normal_prefix(prefix, stroke, rope, cur, ctx);
		}

		// 2. Count digits (`1`-`9`, and `0` when count already started).
		if let Some(ch @ '0'..='9') = stroke.plain_char()
			&& (ch != '0' || self.count.is_some())
		{
			let digit = (ch as usize) - ('0' as usize);
			let next = self
				.count
				.unwrap_or(0)
				.saturating_mul(10)
				.saturating_add(digit)
				.min(100_000);
			self.count = Some(next);
			return VimOutcome { handled: true, ..VimOutcome::default() };
		}

		// 3. Ctrl chords.
		if let Some(c) = stroke.ctrl_char() {
			let count = self.take_total_count();
			self.clear_pending();
			return match c {
				'v' => {
					self.mode = VimMode::VisualBlock;
					self.visual = VisualState::start(rope, cur);
					self.goal_col = None;
					VimOutcome {
						handled: true,
						sels: Some(build_selections(rope, VimMode::VisualBlock, &self.visual)),
						..VimOutcome::default()
					}
				},
				'r' => VimOutcome {
					handled: true,
					action: Some(HostAction::Redo(count)),
					..VimOutcome::default()
				},
				'o' => VimOutcome {
					handled: true,
					action: Some(HostAction::JumpBack),
					..VimOutcome::default()
				},
				'i' => VimOutcome {
					handled: true,
					action: Some(HostAction::JumpForward),
					..VimOutcome::default()
				},
				'd' | 'u' | 'f' | 'b' => self.handle_ctrl_scroll(c, count, rope, cur, ctx),
				_ => VimOutcome { handled: true, ..VimOutcome::default() },
			};
		}

		// 4. Special navigation keys (arrows, Home, End, PageUp/Down).
		if let Some(m) = self.try_special_motion(stroke, rope, cur, ctx) {
			return self.finish_motion(m, rope, cur, ctx);
		}

		let Some(ch) = stroke.plain_char() else {
			return VimOutcome { handled: true, ..VimOutcome::default() };
		};

		// 5. Operator-pending specific commands (doubled linewise, text objects
		//    `i`/`a`, surround).
		if let Some(pending) = self.pending_op {
			if Self::is_doubled_operator(pending.op, ch) {
				let count = self.take_total_count();
				let op = pending.op;
				let reg = self.register.take();
				self.pending_op = None;
				self.mode = VimMode::Normal;
				let first = rope.byte_to_line(cur);
				let last = first
					.saturating_add(count.saturating_sub(1))
					.min(rope.len_lines().saturating_sub(1));
				let range = line_span_with_break(rope, first, last);
				if op == Operator::SurroundAdd {
					self.prefix = Some(PendingPrefix::SurroundChar {
						range: (range.start, range.end),
						kind:  MotionKind::Linewise,
						block: false,
					});
					return VimOutcome { handled: true, ..VimOutcome::default() };
				}
				return self.finish_operator_range(
					op,
					range,
					MotionKind::Linewise,
					reg,
					None,
					1,
					rope,
					ctx,
				);
			}
			// `ds` (delete surround) when `d` followed by `s`.
			if pending.op == Operator::Delete && ch == 's' {
				self.pending_op = None;
				self.mode = VimMode::Normal;
				self.prefix = Some(PendingPrefix::SurroundDelete);
				return VimOutcome { handled: true, ..VimOutcome::default() };
			}
			// `cs` (change surround) when `c` followed by `s`.
			if pending.op == Operator::Change && ch == 's' {
				self.pending_op = None;
				self.mode = VimMode::Normal;
				self.prefix = Some(PendingPrefix::SurroundChangeOld);
				return VimOutcome { handled: true, ..VimOutcome::default() };
			}
			// `ys` (add surround) when `y` followed by `s`.
			if pending.op == Operator::Yank && ch == 's' {
				self.pending_op =
					Some(PendingOp { op: Operator::SurroundAdd, count: pending.count });
				return VimOutcome { handled: true, ..VimOutcome::default() };
			}
			// Text object prefixes `i` / `a`.
			if ch == 'i' || ch == 'a' {
				self.prefix = Some(PendingPrefix::TextObj { around: ch == 'a' });
				return VimOutcome { handled: true, ..VimOutcome::default() };
			}
		}

		// 6. Prefix starters.
		match ch {
			'"' => {
				self.prefix = Some(PendingPrefix::Register);
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			'g' => {
				self.prefix = Some(PendingPrefix::G);
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			'z' if self.pending_op.is_none() => {
				self.prefix = Some(PendingPrefix::Z);
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			'f' | 'F' | 't' | 'T' => {
				self.prefix = Some(PendingPrefix::FindChar {
					forward: matches!(ch, 'f' | 't'),
					till:    matches!(ch, 't' | 'T'),
				});
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			'\'' | '`' => {
				self.prefix = Some(PendingPrefix::GotoMark { linewise: ch == '\'' });
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			_ => {},
		}

		// 7. Motions (work in both Normal and OperatorPending).
		if let Some(m) = self.try_char_motion(ch, rope, cur, ctx) {
			return self.finish_motion(m, rope, cur, ctx);
		}

		// If an operator was pending and the key wasn't a valid motion/textobj,
		// cancel it.
		if self.pending_op.is_some() {
			self.reset_to_normal();
			return VimOutcome { handled: true, ..VimOutcome::default() };
		}

		// 8. Pure Normal-mode commands & operators.
		match ch {
			// Operators.
			'd' => self.begin_operator(Operator::Delete),
			'c' => self.begin_operator(Operator::Change),
			'y' => self.begin_operator(Operator::Yank),
			'>' => self.begin_operator(Operator::Indent),
			'<' => self.begin_operator(Operator::Outdent),

			// Mode switches.
			'v' => {
				self.clear_pending();
				self.mode = VimMode::Visual;
				self.visual = VisualState::start(rope, cur);
				self.goal_col = None;
				VimOutcome {
					handled: true,
					sels: Some(build_selections(rope, VimMode::Visual, &self.visual)),
					..VimOutcome::default()
				}
			},
			'V' => {
				self.clear_pending();
				self.mode = VimMode::VisualLine;
				self.visual = VisualState::start(rope, cur);
				self.goal_col = None;
				VimOutcome {
					handled: true,
					sels: Some(build_selections(rope, VimMode::VisualLine, &self.visual)),
					..VimOutcome::default()
				}
			},
			'i' => self.enter_insert_at(cur, false),
			'a' => {
				let line_end = rope.line_range(rope.byte_to_line(cur)).end;
				let pos = if cur < line_end {
					next_char_boundary(rope, cur)
				} else {
					cur
				};
				self.enter_insert_at(pos, false)
			},
			'I' => {
				let line = rope.byte_to_line(cur);
				self.enter_insert_at(first_non_blank(rope, line), false)
			},
			'A' => {
				let line = rope.byte_to_line(cur);
				self.enter_insert_at(rope.line_range(line).end, false)
			},
			'R' => self.enter_insert_at(cur, true),
			'o' => self.open_line(rope, cur, false, ctx),
			'O' => self.open_line(rope, cur, true, ctx),

			// Command line & search prompts.
			':' => {
				self.clear_pending();
				self.mode = VimMode::CommandLine(CmdPrompt::Ex);
				self.cmdline.clear();
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			'/' => {
				self.clear_pending();
				self.mode = VimMode::CommandLine(CmdPrompt::SearchForward);
				self.cmdline.clear();
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			'?' => {
				self.clear_pending();
				self.mode = VimMode::CommandLine(CmdPrompt::SearchBackward);
				self.cmdline.clear();
				VimOutcome { handled: true, ..VimOutcome::default() }
			},

			// Single-key editing shortcuts.
			'x' => {
				let count = self.take_total_count();
				let reg = self.register.take();
				let line_end = rope.line_range(rope.byte_to_line(cur)).end;
				let mut end = cur;
				for _ in 0..count {
					if end >= line_end {
						break;
					}
					end = next_char_boundary(rope, end);
				}
				self.finish_operator_range(
					Operator::Delete,
					cur..end,
					MotionKind::CharwiseExclusive,
					reg,
					None,
					1,
					rope,
					ctx,
				)
			},
			'X' => {
				let count = self.take_total_count();
				let reg = self.register.take();
				let line_start = rope.line_to_byte(rope.byte_to_line(cur));
				let mut start = cur;
				for _ in 0..count {
					if start <= line_start {
						break;
					}
					start = prev_char_boundary(rope, start);
				}
				self.finish_operator_range(
					Operator::Delete,
					start..cur,
					MotionKind::CharwiseExclusive,
					reg,
					None,
					1,
					rope,
					ctx,
				)
			},
			's' => {
				let count = self.take_total_count();
				let reg = self.register.take();
				let line_end = rope.line_range(rope.byte_to_line(cur)).end;
				let mut end = cur;
				for _ in 0..count {
					if end >= line_end {
						break;
					}
					end = next_char_boundary(rope, end);
				}
				self.finish_operator_range(
					Operator::Change,
					cur..end,
					MotionKind::CharwiseExclusive,
					reg,
					None,
					1,
					rope,
					ctx,
				)
			},
			'S' => {
				let count = self.take_total_count();
				let reg = self.register.take();
				let first = rope.byte_to_line(cur);
				let last = first
					.saturating_add(count.saturating_sub(1))
					.min(rope.len_lines().saturating_sub(1));
				let range = line_span_with_break(rope, first, last);
				self.finish_operator_range(
					Operator::Change,
					range,
					MotionKind::Linewise,
					reg,
					None,
					1,
					rope,
					ctx,
				)
			},
			'D' => {
				let count = self.take_total_count();
				let reg = self.register.take();
				let end = motion::line_end(rope, cur, count, true).target;
				self.finish_operator_range(
					Operator::Delete,
					cur..end,
					MotionKind::CharwiseExclusive,
					reg,
					None,
					1,
					rope,
					ctx,
				)
			},
			'C' => {
				let count = self.take_total_count();
				let reg = self.register.take();
				let end = motion::line_end(rope, cur, count, true).target;
				self.finish_operator_range(
					Operator::Change,
					cur..end,
					MotionKind::CharwiseExclusive,
					reg,
					None,
					1,
					rope,
					ctx,
				)
			},
			'Y' => {
				let count = self.take_total_count();
				let reg = self.register.take();
				let first = rope.byte_to_line(cur);
				let last = first
					.saturating_add(count.saturating_sub(1))
					.min(rope.len_lines().saturating_sub(1));
				let range = line_span_with_break(rope, first, last);
				self.finish_operator_range(
					Operator::Yank,
					range,
					MotionKind::Linewise,
					reg,
					None,
					1,
					rope,
					ctx,
				)
			},
			'p' | 'P' => {
				let count = self.take_total_count();
				let after = ch == 'p';
				if let Some(entry) = self.put_register(ctx)
					&& let Some(op_res) = operator::put(rope, cur, &entry, after, count, &ctx.eol)
				{
					self.finalize_immediate_edit();
					return self.emit_op_result(op_res);
				}
				self.cmd_keys.clear();
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			'r' => {
				self.prefix = Some(PendingPrefix::ReplaceChar);
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			'~' => {
				let count = self.take_total_count();
				let line_end = rope.line_range(rope.byte_to_line(cur)).end;
				let mut end = cur;
				for _ in 0..count {
					if end >= line_end {
						break;
					}
					end = next_char_boundary(rope, end);
				}
				let mut out = self.finish_operator_range(
					Operator::SwapCase,
					cur..end,
					MotionKind::CharwiseExclusive,
					None,
					None,
					1,
					rope,
					ctx,
				);
				if end > cur {
					let next_pos = if let Some(cs) = &out.changes {
						let mut next_rope = rope.clone();
						next_rope.apply(cs);
						clamp_normal(&next_rope, end)
					} else {
						clamp_normal(rope, end)
					};
					out.sels = Some(Selections::caret(next_pos));
				}
				out
			},
			'J' => {
				let count = self.count.take().unwrap_or(1);
				let first = rope.byte_to_line(cur);
				let last = first.saturating_add(count.max(2) - 1);
				if let Some(res) = operator::join_lines(rope, first, last, true) {
					self.finalize_immediate_edit();
					self.emit_op_result(res)
				} else {
					self.cmd_keys.clear();
					VimOutcome { handled: true, ..VimOutcome::default() }
				}
			},
			'u' => {
				let count = self.take_total_count();
				self.clear_pending();
				VimOutcome {
					handled: true,
					action: Some(HostAction::Undo(count)),
					..VimOutcome::default()
				}
			},
			'm' => {
				self.prefix = Some(PendingPrefix::SetMark);
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			'q' => {
				if let Some((reg, append, mut events)) = self.recording.take() {
					// Commit recorded macro.
					if append {
						self.macros.entry(reg).or_default().append(&mut events);
					} else {
						self.macros.insert(reg, events);
					}
					self.clear_pending();
				} else {
					self.prefix = Some(PendingPrefix::StartMacro);
				}
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			'@' => {
				self.prefix = Some(PendingPrefix::PlayMacro);
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			'.' => {
				let override_count = self.count.take();
				self.clear_pending();
				self.replay_dot(override_count, rope, sels, ctx)
			},
			'*' | '#' => {
				let count = self.take_total_count();
				self.clear_pending();
				let dir = if ch == '*' {
					SearchDir::Forward
				} else {
					SearchDir::Backward
				};
				if let Some(word) = motion::word_under_cursor(rope, cur) {
					self.search.pattern.clone_from(&word);
					self.search.dir = dir;
					self.search.whole_word = true;
					self.search.highlight = true;
					if let Some(hit) = motion::search_next(rope, cur, &word, dir, true, count) {
						self.marks.set_last_jump(cur);
						return VimOutcome {
							handled: true,
							sels: Some(Selections::caret(clamp_normal(rope, hit.start))),
							jump_from: Some(cur),
							..VimOutcome::default()
						};
					}
					self.message = Some((format!("E486: Pattern not found: {word}"), true));
				}
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			_ => {
				self.clear_pending();
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
		}
	}

	fn resolve_normal_prefix(
		&mut self,
		prefix: PendingPrefix,
		stroke: KeyStroke,
		rope: &Rope,
		cur: usize,
		ctx: &VimContext,
	) -> VimOutcome {
		let Some(ch) = stroke.plain_char() else {
			self.reset_to_normal();
			return VimOutcome { handled: true, ..VimOutcome::default() };
		};
		match prefix {
			PendingPrefix::Register => {
				if RegisterBank::is_valid_name(ch) {
					self.register = Some(ch);
				} else {
					self.clear_pending();
				}
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			PendingPrefix::G => match ch {
				'g' => {
					let count = self.count.take();
					let m = motion::goto_first_line(rope, count);
					self.finish_motion(m, rope, cur, ctx)
				},
				'e' | 'E' => {
					let count = self.take_total_count();
					let m = motion::word_end_backward(rope, cur, count, ch == 'E');
					self.finish_motion(m, rope, cur, ctx)
				},
				'_' => {
					let count = self.take_total_count();
					let m = motion::last_non_blank(rope, cur, count);
					self.finish_motion(m, rope, cur, ctx)
				},
				'u' => {
					if self.pending_op.is_some_and(|p| p.op == Operator::Lowercase) {
						let count = self.take_total_count();
						self.pending_op = None;
						self.mode = VimMode::Normal;
						let first = rope.byte_to_line(cur);
						let last = first.saturating_add(count.saturating_sub(1));
						let range = line_span_with_break(rope, first, last);
						self.finish_operator_range(
							Operator::Lowercase,
							range,
							MotionKind::Linewise,
							None,
							None,
							1,
							rope,
							ctx,
						)
					} else {
						self.begin_operator(Operator::Lowercase)
					}
				},
				'U' => {
					if self.pending_op.is_some_and(|p| p.op == Operator::Uppercase) {
						let count = self.take_total_count();
						self.pending_op = None;
						self.mode = VimMode::Normal;
						let first = rope.byte_to_line(cur);
						let last = first.saturating_add(count.saturating_sub(1));
						let range = line_span_with_break(rope, first, last);
						self.finish_operator_range(
							Operator::Uppercase,
							range,
							MotionKind::Linewise,
							None,
							None,
							1,
							rope,
							ctx,
						)
					} else {
						self.begin_operator(Operator::Uppercase)
					}
				},
				'~' => {
					if self.pending_op.is_some_and(|p| p.op == Operator::SwapCase) {
						let count = self.take_total_count();
						self.pending_op = None;
						self.mode = VimMode::Normal;
						let first = rope.byte_to_line(cur);
						let last = first.saturating_add(count.saturating_sub(1));
						let range = line_span_with_break(rope, first, last);
						self.finish_operator_range(
							Operator::SwapCase,
							range,
							MotionKind::Linewise,
							None,
							None,
							1,
							rope,
							ctx,
						)
					} else {
						self.begin_operator(Operator::SwapCase)
					}
				},
				'c' => {
					if self.pending_op.is_some_and(|p| p.op == Operator::Comment) {
						let count = self.take_total_count();
						self.pending_op = None;
						self.mode = VimMode::Normal;
						let first = rope.byte_to_line(cur);
						let last = first.saturating_add(count.saturating_sub(1));
						let range = line_span_with_break(rope, first, last);
						self.finish_operator_range(
							Operator::Comment,
							range,
							MotionKind::Linewise,
							None,
							None,
							1,
							rope,
							ctx,
						)
					} else {
						self.begin_operator(Operator::Comment)
					}
				},
				'J' => {
					let count = self.count.take().unwrap_or(1);
					let first = rope.byte_to_line(cur);
					let last = first.saturating_add(count.max(2) - 1);
					if let Some(res) = operator::join_lines(rope, first, last, false) {
						self.finalize_immediate_edit();
						self.emit_op_result(res)
					} else {
						self.clear_pending();
						VimOutcome { handled: true, ..VimOutcome::default() }
					}
				},
				_ => {
					self.reset_to_normal();
					VimOutcome { handled: true, ..VimOutcome::default() }
				},
			},
			PendingPrefix::Z => {
				self.clear_pending();
				let scroll = match ch {
					'z' => Some(ScrollCmd::Center),
					't' => Some(ScrollCmd::Top),
					'b' => Some(ScrollCmd::Bottom),
					_ => None,
				};
				VimOutcome { handled: true, scroll, ..VimOutcome::default() }
			},
			PendingPrefix::FindChar { forward, till } => {
				let find = CharFind { ch, forward, till };
				self.last_find = Some(find);
				let count = self.take_total_count();
				if let Some(m) = motion::find_char(rope, cur, find, count) {
					self.finish_motion(m, rope, cur, ctx)
				} else {
					self.reset_to_normal();
					VimOutcome { handled: true, ..VimOutcome::default() }
				}
			},
			PendingPrefix::ReplaceChar => {
				let count = self.take_total_count();
				let line_end = rope.line_range(rope.byte_to_line(cur)).end;
				let mut end = cur;
				let mut matched = 0usize;
				for _ in 0..count {
					if end >= line_end {
						break;
					}
					end = next_char_boundary(rope, end);
					matched += 1;
				}
				if matched == count && end > cur {
					let replacement: String = std::iter::repeat_n(ch, count).collect();
					let changes = ChangeSet::replace(rope.len(), cur..end, replacement.as_str());
					let caret = cur + replacement.len() - ch.len_utf8();
					self.finalize_immediate_edit();
					self.on_changes(&changes);
					VimOutcome {
						handled: true,
						changes: Some(changes),
						sels: Some(Selections::caret(caret)),
						needs_edit: true,
						..VimOutcome::default()
					}
				} else {
					self.clear_pending();
					VimOutcome { handled: true, ..VimOutcome::default() }
				}
			},
			PendingPrefix::SetMark => {
				self.marks.set(ch, cur);
				self.clear_pending();
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			PendingPrefix::GotoMark { linewise } => {
				let Some(pos) = self.marks.get(ch, rope) else {
					self.reset_to_normal();
					self.message = Some((format!("E20: Mark not set: {ch}"), true));
					return VimOutcome { handled: true, ..VimOutcome::default() };
				};
				let target = if linewise {
					first_non_blank(rope, rope.byte_to_line(pos))
				} else {
					clamp_normal(rope, pos)
				};
				let kind = if linewise {
					MotionKind::Linewise
				} else {
					MotionKind::CharwiseExclusive
				};
				self.finish_motion(MotionResult { target, kind, jump: true }, rope, cur, ctx)
			},
			PendingPrefix::StartMacro => {
				self.clear_pending();
				if ch.is_ascii_alphabetic() {
					let reg = ch.to_ascii_lowercase();
					let append = ch.is_ascii_uppercase();
					self.recording = Some((reg, append, Vec::new()));
				}
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			PendingPrefix::PlayMacro => {
				let count = self.take_total_count();
				self.clear_pending();
				if let Some(reg) = self.macro_register(ch) {
					self.last_macro = Some(reg);
					return self.replay_macro(reg, count, rope, &Selections::caret(cur), ctx);
				}
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			PendingPrefix::TextObj { around } => {
				let Some(obj) = TextObj::from_char(around, ch) else {
					self.reset_to_normal();
					return VimOutcome { handled: true, ..VimOutcome::default() };
				};
				let count = self.take_total_count();
				let Some(pending) = self.pending_op.take() else {
					self.reset_to_normal();
					return VimOutcome { handled: true, ..VimOutcome::default() };
				};
				let reg = self.register.take();
				self.mode = VimMode::Normal;
				let Some((range, kind)) = textobj::resolve(rope, cur, obj, count) else {
					self.cmd_keys.clear();
					return VimOutcome { handled: true, ..VimOutcome::default() };
				};
				if pending.op == Operator::SurroundAdd {
					self.prefix = Some(PendingPrefix::SurroundChar {
						range: (range.start, range.end),
						kind,
						block: false,
					});
					return VimOutcome { handled: true, ..VimOutcome::default() };
				}
				self.finish_operator_range(pending.op, range, kind, reg, None, 1, rope, ctx)
			},
			PendingPrefix::SurroundChar { range: (a, b), kind, block } => {
				self.mode = VimMode::Normal;
				if block {
					let ranges = std::mem::take(&mut self.block_ranges);
					let mut res = operator::apply_block(
						rope,
						Operator::SurroundAdd,
						&ranges,
						None,
						&mut self.registers,
						&ctx.indent_unit,
						&ctx.comments,
						Some(ch),
					);
					if res.changes.is_some() {
						self.finalize_immediate_edit();
					} else {
						self.cmd_keys.clear();
						res.sels = Selections::caret(cur);
					}
					self.emit_op_result(res)
				} else {
					self.finish_operator_range(
						Operator::SurroundAdd,
						a..b,
						kind,
						None,
						Some(ch),
						1,
						rope,
						ctx,
					)
				}
			},
			PendingPrefix::SurroundDelete => {
				if let Some(res) = operator::surround_delete(rope, cur, ch) {
					self.finalize_immediate_edit();
					self.emit_op_result(res)
				} else {
					self.clear_pending();
					VimOutcome { handled: true, ..VimOutcome::default() }
				}
			},
			PendingPrefix::SurroundChangeOld => {
				self.prefix = Some(PendingPrefix::SurroundChangeNew(ch));
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			PendingPrefix::SurroundChangeNew(old) => {
				if let Some(res) = operator::surround_change(rope, cur, old, ch) {
					self.finalize_immediate_edit();
					self.emit_op_result(res)
				} else {
					self.clear_pending();
					VimOutcome { handled: true, ..VimOutcome::default() }
				}
			},
		}
	}

	fn handle_visual(
		&mut self,
		stroke: KeyStroke,
		rope: &Rope,
		sels: &Selections,
		ctx: &VimContext,
	) -> VimOutcome {
		if stroke.is_cancel() {
			self.last_visual = Some(self.visual.line_bounds(rope));
			let head = clamp_normal(rope, self.visual.head);
			self.reset_to_normal();
			return VimOutcome {
				handled: true,
				sels: Some(Selections::caret(head)),
				..VimOutcome::default()
			};
		}

		let mode = self.mode;
		let head = clamp_normal(rope, self.visual.head);

		// Handle pending prefix inside Visual mode (`g`, `f`/`F`/`t`/`T`,
		// `i`/`a`, `"`).
		if let Some(prefix) = self.prefix.take() {
			return self.resolve_visual_prefix(prefix, stroke, rope, head, ctx);
		}

		// Count digits.
		if let Some(ch @ '0'..='9') = stroke.plain_char()
			&& (ch != '0' || self.count.is_some())
		{
			let digit = (ch as usize) - ('0' as usize);
			self.count = Some(
				self
					.count
					.unwrap_or(0)
					.saturating_mul(10)
					.saturating_add(digit)
					.min(100_000),
			);
			return VimOutcome { handled: true, ..VimOutcome::default() };
		}

		// Ctrl chords in Visual.
		if let Some(c) = stroke.ctrl_char() {
			let count = self.take_total_count();
			return match c {
				'v' => {
					if mode == VimMode::VisualBlock {
						self.last_visual = Some(self.visual.line_bounds(rope));
						self.reset_to_normal();
						VimOutcome {
							handled: true,
							sels: Some(Selections::caret(head)),
							..VimOutcome::default()
						}
					} else {
						self.mode = VimMode::VisualBlock;
						VimOutcome {
							handled: true,
							sels: Some(build_selections(rope, VimMode::VisualBlock, &self.visual)),
							..VimOutcome::default()
						}
					}
				},
				'd' | 'u' | 'f' | 'b' => self.handle_ctrl_scroll(c, count, rope, head, ctx),
				_ => VimOutcome { handled: true, ..VimOutcome::default() },
			};
		}

		// Special motion keys.
		if let Some(m) = self.try_special_motion(stroke, rope, head, ctx) {
			return self.extend_visual(m, rope);
		}

		let Some(ch) = stroke.plain_char() else {
			return VimOutcome { handled: true, ..VimOutcome::default() };
		};

		// Visual mode toggles / switches.
		match ch {
			'v' => {
				if mode == VimMode::Visual {
					self.last_visual = Some(self.visual.line_bounds(rope));
					self.reset_to_normal();
					return VimOutcome {
						handled: true,
						sels: Some(Selections::caret(head)),
						..VimOutcome::default()
					};
				}
				self.mode = VimMode::Visual;
				return VimOutcome {
					handled: true,
					sels: Some(build_selections(rope, VimMode::Visual, &self.visual)),
					..VimOutcome::default()
				};
			},
			'V' => {
				if mode == VimMode::VisualLine {
					self.last_visual = Some(self.visual.line_bounds(rope));
					self.reset_to_normal();
					return VimOutcome {
						handled: true,
						sels: Some(Selections::caret(head)),
						..VimOutcome::default()
					};
				}
				self.mode = VimMode::VisualLine;
				return VimOutcome {
					handled: true,
					sels: Some(build_selections(rope, VimMode::VisualLine, &self.visual)),
					..VimOutcome::default()
				};
			},
			'o' | 'O' => {
				self.visual.swap();
				return VimOutcome {
					handled: true,
					sels: Some(build_selections(rope, mode, &self.visual)),
					..VimOutcome::default()
				};
			},
			':' => {
				self.last_visual = Some(self.visual.line_bounds(rope));
				self.mode = VimMode::CommandLine(CmdPrompt::Ex);
				self.cmdline = String::from("'<,'>");
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			'"' => {
				self.prefix = Some(PendingPrefix::Register);
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			'g' => {
				self.prefix = Some(PendingPrefix::G);
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			'f' | 'F' | 't' | 'T' => {
				self.prefix = Some(PendingPrefix::FindChar {
					forward: matches!(ch, 'f' | 't'),
					till:    matches!(ch, 't' | 'T'),
				});
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			'i' | 'a' => {
				self.prefix = Some(PendingPrefix::TextObj { around: ch == 'a' });
				return VimOutcome { handled: true, ..VimOutcome::default() };
			},
			// Visual-block `I` / `A` places carets on every selected line at the
			// start/end of the column!
			'I' | 'A' if mode == VimMode::VisualBlock => {
				let ranges = operator_ranges(rope, VimMode::VisualBlock, &self.visual);
				let carets: Vec<Selection> = ranges
					.iter()
					.map(|r| Selection::caret(if ch == 'I' { r.start } else { r.end }))
					.collect();
				self.last_visual = Some(self.visual.line_bounds(rope));
				self.clear_pending();
				self.mode = VimMode::Insert;
				if self.replaying == 0 {
					self.dot_capture = Some(std::mem::take(&mut self.cmd_keys));
				}
				return VimOutcome {
					handled: true,
					sels: Some(if carets.is_empty() {
						sels.clone()
					} else {
						Selections::new(carets, 0)
					}),
					..VimOutcome::default()
				};
			},
			// Visual operators.
			'd' | 'x' | 'c' | 's' | 'y' | '>' | '<' | 'u' | 'U' | '~' | 'S' | 'J' | 'p' | 'P' => {
				return self.apply_visual_operator(ch, rope, ctx);
			},
			_ => {},
		}

		// Visual motions.
		if ch == '$' && mode == VimMode::VisualBlock {
			self.visual.block_eol = true;
		} else if matches!(ch, 'h' | 'l' | '0' | '^' | 'w' | 'b' | 'e')
			&& mode == VimMode::VisualBlock
		{
			self.visual.block_eol = false;
		}
		if let Some(m) = self.try_char_motion(ch, rope, head, ctx) {
			return self.extend_visual(m, rope);
		}
		VimOutcome { handled: true, ..VimOutcome::default() }
	}

	fn resolve_visual_prefix(
		&mut self,
		prefix: PendingPrefix,
		stroke: KeyStroke,
		rope: &Rope,
		head: usize,
		ctx: &VimContext,
	) -> VimOutcome {
		let Some(ch) = stroke.plain_char() else {
			return VimOutcome { handled: true, ..VimOutcome::default() };
		};
		match prefix {
			PendingPrefix::Register => {
				if RegisterBank::is_valid_name(ch) {
					self.register = Some(ch);
				}
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			PendingPrefix::G => match ch {
				'g' => {
					let count = self.count.take();
					let m = motion::goto_first_line(rope, count);
					self.extend_visual(m, rope)
				},
				'e' | 'E' => {
					let count = self.take_total_count();
					let m = motion::word_end_backward(rope, head, count, ch == 'E');
					self.extend_visual(m, rope)
				},
				'_' => {
					let count = self.take_total_count();
					let m = motion::last_non_blank(rope, head, count);
					self.extend_visual(m, rope)
				},
				'c' => self.apply_visual_op_enum(Operator::Comment, rope, ctx),
				'u' => self.apply_visual_op_enum(Operator::Lowercase, rope, ctx),
				'U' => self.apply_visual_op_enum(Operator::Uppercase, rope, ctx),
				'~' => self.apply_visual_op_enum(Operator::SwapCase, rope, ctx),
				_ => VimOutcome { handled: true, ..VimOutcome::default() },
			},
			PendingPrefix::FindChar { forward, till } => {
				let find = CharFind { ch, forward, till };
				self.last_find = Some(find);
				let count = self.take_total_count();
				if let Some(m) = motion::find_char(rope, head, find, count) {
					self.extend_visual(m, rope)
				} else {
					VimOutcome { handled: true, ..VimOutcome::default() }
				}
			},
			PendingPrefix::TextObj { around } => {
				let count = self.take_total_count();
				if let Some(obj) = TextObj::from_char(around, ch)
					&& let Some((range, kind)) = textobj::resolve(rope, head, obj, count)
					&& !range.is_empty()
				{
					self.visual.anchor = range.start;
					self.visual.head = prev_char_boundary(rope, range.end).max(range.start);
					self.visual.anchor_col = motion::char_col(rope, self.visual.anchor);
					self.visual.head_col = motion::char_col(rope, self.visual.head);
					if kind == MotionKind::Linewise {
						self.mode = VimMode::VisualLine;
					}
					return VimOutcome {
						handled: true,
						sels: Some(build_selections(rope, self.mode, &self.visual)),
						..VimOutcome::default()
					};
				}
				VimOutcome { handled: true, ..VimOutcome::default() }
			},
			_ => VimOutcome { handled: true, ..VimOutcome::default() },
		}
	}

	fn apply_visual_operator(&mut self, ch: char, rope: &Rope, ctx: &VimContext) -> VimOutcome {
		if ch == 'J' {
			let (first, last) = self.visual.line_bounds(rope);
			let last = if first == last { last + 1 } else { last };
			self.last_visual = Some((first, last));
			self.mode = VimMode::Normal;
			self.clear_pending();
			return if let Some(res) = operator::join_lines(rope, first, last, true) {
				self.emit_op_result(res)
			} else {
				VimOutcome { handled: true, ..VimOutcome::default() }
			};
		}
		if ch == 'S' {
			let mode = self.mode;
			self.last_visual = Some(self.visual.line_bounds(rope));
			let ranges = operator_ranges(rope, mode, &self.visual);
			self.mode = VimMode::Normal;
			if mode == VimMode::VisualBlock {
				self.block_ranges = ranges;
				self.prefix = Some(PendingPrefix::SurroundChar {
					range: (0, 0),
					kind:  MotionKind::CharwiseExclusive,
					block: true,
				});
			} else if let Some(r) = ranges.first() {
				let kind = if mode == VimMode::VisualLine {
					MotionKind::Linewise
				} else {
					MotionKind::CharwiseExclusive
				};
				self.prefix =
					Some(PendingPrefix::SurroundChar { range: (r.start, r.end), kind, block: false });
			}
			return VimOutcome { handled: true, ..VimOutcome::default() };
		}
		if ch == 'p' || ch == 'P' {
			let mode = self.mode;
			self.last_visual = Some(self.visual.line_bounds(rope));
			self.mode = VimMode::Normal;
			let entry = self.put_register(ctx);
			self.clear_pending();
			if let Some(entry) = entry
				&& let Some(result) = operator::put_visual(
					rope,
					mode,
					&operator_ranges(rope, mode, &self.visual),
					entry,
					(ch == 'p' || !self.registers.share_clipboard).then_some(&mut self.registers),
					&ctx.eol,
				) {
				return self.emit_op_result(result);
			}
			return VimOutcome { handled: true, ..VimOutcome::default() };
		}
		let op = match ch {
			'd' | 'x' => Operator::Delete,
			'c' | 's' => Operator::Change,
			'y' => Operator::Yank,
			'>' => Operator::Indent,
			'<' => Operator::Outdent,
			'u' => Operator::Lowercase,
			'U' => Operator::Uppercase,
			'~' => Operator::SwapCase,
			_ => return VimOutcome { handled: true, ..VimOutcome::default() },
		};
		self.apply_visual_op_enum(op, rope, ctx)
	}

	fn apply_visual_op_enum(&mut self, op: Operator, rope: &Rope, ctx: &VimContext) -> VimOutcome {
		let mode = self.mode;
		let count = self.count.take().unwrap_or(1);
		let reg = self.register.take();
		self.last_visual = Some(self.visual.line_bounds(rope));
		self.mode = VimMode::Normal;
		let ranges = operator_ranges(rope, mode, &self.visual);
		if mode == VimMode::VisualBlock {
			let res = operator::apply_block(
				rope,
				op,
				&ranges,
				reg,
				&mut self.registers,
				&ctx.indent_unit,
				&ctx.comments,
				None,
			);
			if res.next_mode == VimMode::Insert && self.replaying == 0 {
				self.dot_capture = Some(std::mem::take(&mut self.cmd_keys));
			} else if res.changes.is_some() {
				self.finalize_immediate_edit();
			} else {
				self.cmd_keys.clear();
			}
			self.emit_op_result(res)
		} else if let Some(range) = ranges.into_iter().next() {
			let kind = if mode == VimMode::VisualLine {
				MotionKind::Linewise
			} else {
				MotionKind::CharwiseExclusive
			};
			self.finish_operator_range(op, range, kind, reg, None, count, rope, ctx)
		} else {
			self.clear_pending();
			VimOutcome { handled: true, ..VimOutcome::default() }
		}
	}

	fn extend_visual(&mut self, m: MotionResult, rope: &Rope) -> VimOutcome {
		let from = self.visual.head;
		let is_vert = m.kind == MotionKind::Linewise && !m.jump;
		self.visual.move_head(rope, m.target, !is_vert);
		if !is_vert {
			self.goal_col = None;
		}
		let jump_from = if m.jump {
			self.marks.set_last_jump(from);
			Some(from)
		} else {
			None
		};
		VimOutcome {
			handled: true,
			sels: Some(build_selections(rope, self.mode, &self.visual)),
			jump_from,
			..VimOutcome::default()
		}
	}

	fn try_special_motion(
		&mut self,
		stroke: KeyStroke,
		rope: &Rope,
		cur: usize,
		ctx: &VimContext,
	) -> Option<MotionResult> {
		let count = self.count.unwrap_or(1);
		let res = match stroke.key {
			VimKey::Left => {
				self.goal_col = None;
				motion::move_left(rope, cur, count)
			},
			VimKey::Right => {
				self.goal_col = None;
				motion::move_right(rope, cur, count, self.pending_op.is_some())
			},
			VimKey::Up => {
				let (m, col) = motion::move_vertical(rope, cur, count, false, self.goal_col, true);
				self.goal_col = Some(col);
				m
			},
			VimKey::Down => {
				let (m, col) = motion::move_vertical(rope, cur, count, true, self.goal_col, true);
				self.goal_col = Some(col);
				m
			},
			VimKey::Home => {
				self.goal_col = None;
				motion::line_start_zero(rope, cur)
			},
			VimKey::End => {
				self.goal_col = None;
				motion::line_end(rope, cur, 1, self.pending_op.is_some())
			},
			VimKey::PageUp => {
				let lines = ctx.visible_lines.max(1) * count;
				let (m, col) = motion::move_vertical(rope, cur, lines, false, self.goal_col, true);
				self.goal_col = Some(col);
				MotionResult { jump: true, ..m }
			},
			VimKey::PageDown => {
				let lines = ctx.visible_lines.max(1) * count;
				let (m, col) = motion::move_vertical(rope, cur, lines, true, self.goal_col, true);
				self.goal_col = Some(col);
				MotionResult { jump: true, ..m }
			},
			_ => return None,
		};
		self.count = None;
		Some(res)
	}

	fn try_char_motion(
		&mut self,
		ch: char,
		rope: &Rope,
		cur: usize,
		ctx: &VimContext,
	) -> Option<MotionResult> {
		let for_change = self.pending_op.is_some_and(|p| p.op == Operator::Change);
		let raw_count = self.count;
		let count = self.peek_total_count();

		let m = match ch {
			'h' => {
				self.goal_col = None;
				motion::move_left(rope, cur, count)
			},
			'l' => {
				self.goal_col = None;
				motion::move_right(rope, cur, count, self.pending_op.is_some())
			},
			'j' => {
				let (m, col) = motion::move_vertical(rope, cur, count, true, self.goal_col, true);
				self.goal_col = Some(col);
				m
			},
			'k' => {
				let (m, col) = motion::move_vertical(rope, cur, count, false, self.goal_col, true);
				self.goal_col = Some(col);
				m
			},
			'0' => {
				self.goal_col = None;
				motion::line_start_zero(rope, cur)
			},
			'^' => {
				self.goal_col = None;
				let line = rope.byte_to_line(cur);
				MotionResult {
					target: first_non_blank(rope, line),
					kind:   MotionKind::CharwiseExclusive,
					jump:   false,
				}
			},
			'$' => {
				self.goal_col = Some(u32::MAX);
				motion::line_end(rope, cur, count, false)
			},
			'w' | 'W' => {
				self.goal_col = None;
				motion::word_forward(rope, cur, count, ch == 'W', for_change)
			},
			'b' | 'B' => {
				self.goal_col = None;
				motion::word_backward(rope, cur, count, ch == 'B')
			},
			'e' | 'E' => {
				self.goal_col = None;
				motion::word_end_forward(rope, cur, count, ch == 'E')
			},
			'G' => {
				self.goal_col = None;
				let target_line = raw_count.or_else(|| self.pending_op.and_then(|p| p.count));
				motion::goto_last_line(rope, target_line)
			},
			'{' => {
				self.goal_col = None;
				motion::paragraph(rope, cur, count, false)
			},
			'}' => {
				self.goal_col = None;
				motion::paragraph(rope, cur, count, true)
			},
			'%' => {
				self.goal_col = None;
				motion::matching_bracket(rope, cur)?
			},
			';' | ',' => {
				self.goal_col = None;
				let mut f = self.last_find?;
				if ch == ',' {
					f.forward = !f.forward;
				}
				motion::find_char(rope, cur, f, count)?
			},
			'H' | 'M' | 'L' => {
				self.goal_col = None;
				motion::viewport_line(rope, ctx.first_line, ctx.visible_lines, ch, count)
			},
			'n' | 'N' => {
				self.goal_col = None;
				if self.search.pattern.is_empty() {
					return None;
				}
				let dir = if ch == 'n' {
					self.search.dir
				} else {
					self.search.dir.flip()
				};
				self.search.highlight = true;
				let hit = motion::search_next(
					rope,
					cur,
					&self.search.pattern,
					dir,
					self.search.whole_word,
					count,
				)?;
				MotionResult {
					target: clamp_normal(rope, hit.start),
					kind:   MotionKind::CharwiseExclusive,
					jump:   true,
				}
			},
			_ => return None,
		};
		self.count = None;
		Some(m)
	}

	fn handle_ctrl_scroll(
		&mut self,
		c: char,
		count: usize,
		rope: &Rope,
		cur: usize,
		ctx: &VimContext,
	) -> VimOutcome {
		let vis = ctx.visible_lines.max(2);
		let half = (vis / 2).max(1);
		let (down, lines) = match c {
			'd' => (true, half * count),
			'u' => (false, half * count),
			'f' => (true, vis.saturating_sub(2).max(1) * count),
			'b' => (false, vis.saturating_sub(2).max(1) * count),
			_ => return VimOutcome { handled: true, ..VimOutcome::default() },
		};
		let (m, col) = motion::move_vertical(rope, cur, lines, down, self.goal_col, true);
		self.goal_col = Some(col);
		let delta = if down { lines as i32 } else { -(lines as i32) };
		if self.mode.is_visual() {
			let mut out = self.extend_visual(MotionResult { jump: true, ..m }, rope);
			out.scroll = Some(ScrollCmd::Lines(delta));
			out
		} else {
			self.marks.set_last_jump(cur);
			VimOutcome {
				handled: true,
				sels: Some(Selections::caret(m.target)),
				scroll: Some(ScrollCmd::Lines(delta)),
				jump_from: Some(cur),
				..VimOutcome::default()
			}
		}
	}

	fn finish_motion(
		&mut self,
		m: MotionResult,
		rope: &Rope,
		cur: usize,
		ctx: &VimContext,
	) -> VimOutcome {
		if let Some(pending) = self.pending_op.take() {
			let reg = self.register.take();
			self.mode = VimMode::Normal;
			let (range, kind) = motion_range(rope, cur, m);
			if pending.op == Operator::SurroundAdd {
				self.prefix = Some(PendingPrefix::SurroundChar {
					range: (range.start, range.end),
					kind,
					block: false,
				});
				return VimOutcome { handled: true, ..VimOutcome::default() };
			}
			return self.finish_operator_range(pending.op, range, kind, reg, None, 1, rope, ctx);
		}
		self.clear_pending();
		let jump_from = if m.jump {
			self.marks.set_last_jump(cur);
			Some(cur)
		} else {
			None
		};
		VimOutcome {
			handled: true,
			sels: Some(Selections::caret(clamp_normal(rope, m.target))),
			jump_from,
			..VimOutcome::default()
		}
	}

	#[allow(clippy::too_many_arguments, reason = "operator completion parameters")]
	fn finish_operator_range(
		&mut self,
		op: Operator,
		range: Range<usize>,
		kind: MotionKind,
		reg: Option<char>,
		surround_ch: Option<char>,
		repeat_indent: usize,
		rope: &Rope,
		ctx: &VimContext,
	) -> VimOutcome {
		let res = operator::apply_range(
			rope,
			op,
			range,
			kind,
			reg,
			&mut self.registers,
			&ctx.indent_unit,
			&ctx.eol,
			&ctx.comments,
			surround_ch,
			repeat_indent,
		);
		if res.next_mode == VimMode::Insert {
			if self.replaying == 0 {
				self.dot_capture = Some(std::mem::take(&mut self.cmd_keys));
			}
		} else if res.changes.is_some() {
			self.finalize_immediate_edit();
		} else {
			self.cmd_keys.clear();
		}
		self.emit_op_result(res)
	}

	fn emit_op_result(&mut self, res: operator::OpResult) -> VimOutcome {
		self.mode = res.next_mode;
		self.count = None;
		self.register = None;
		self.pending_op = None;
		self.goal_col = None;
		if let Some(msg) = res.message {
			self.message = Some((msg, false));
		}
		if let Some(cs) = &res.changes {
			self.on_changes(cs);
		}
		let needs_edit = res.changes.is_some();
		VimOutcome {
			handled: true,
			changes: res.changes,
			sels: Some(res.sels),
			clipboard: res.clipboard,
			needs_edit,
			..VimOutcome::default()
		}
	}

	fn begin_operator(&mut self, op: Operator) -> VimOutcome {
		let count = self.count.take();
		self.pending_op = Some(PendingOp { op, count });
		self.mode = VimMode::OperatorPending;
		VimOutcome { handled: true, ..VimOutcome::default() }
	}

	const fn is_doubled_operator(op: Operator, ch: char) -> bool {
		matches!(
			(op, ch),
			(Operator::Delete, 'd')
				| (Operator::Change | Operator::Comment, 'c')
				| (Operator::Yank, 'y')
				| (Operator::Indent, '>')
				| (Operator::Outdent, '<')
				| (Operator::SurroundAdd, 's')
				| (Operator::Lowercase, 'u')
				| (Operator::Uppercase, 'U')
				| (Operator::SwapCase, '~')
		)
	}

	fn enter_insert_at(&mut self, pos: usize, replace: bool) -> VimOutcome {
		self.count = None;
		self.register = None;
		self.pending_op = None;
		self.goal_col = None;
		self.mode = if replace {
			VimMode::Replace
		} else {
			VimMode::Insert
		};
		if self.replaying == 0 {
			self.dot_capture = Some(std::mem::take(&mut self.cmd_keys));
		}
		VimOutcome { handled: true, sels: Some(Selections::caret(pos)), ..VimOutcome::default() }
	}

	fn open_line(&mut self, rope: &Rope, cur: usize, above: bool, ctx: &VimContext) -> VimOutcome {
		let line = rope.byte_to_line(cur);
		let line_range = rope.line_range(line);
		let indent_end = first_non_blank(rope, line);
		let indent = if line_range.is_empty() {
			String::new()
		} else {
			rope.text(line_range.start..indent_end).into_owned()
		};
		let (insert_at, payload, caret) = if above {
			let at = line_range.start;
			let payload = format!("{indent}{}", ctx.eol);
			(at, payload, at + indent.len())
		} else {
			let at = line_range.end;
			let payload = format!("{}{indent}", ctx.eol);
			(at, payload, at + ctx.eol.len() + indent.len())
		};
		let changes = ChangeSet::insert(rope.len(), insert_at, payload);
		self.on_changes(&changes);
		self.count = None;
		self.register = None;
		self.goal_col = None;
		self.mode = VimMode::Insert;
		if self.replaying == 0 {
			self.dot_capture = Some(std::mem::take(&mut self.cmd_keys));
		}
		VimOutcome {
			handled: true,
			changes: Some(changes),
			sels: Some(Selections::caret(caret)),
			needs_edit: true,
			..VimOutcome::default()
		}
	}

	fn peek_total_count(&self) -> usize {
		let op_c = self.pending_op.and_then(|p| p.count).unwrap_or(1);
		let c = self.count.unwrap_or(1);
		op_c.saturating_mul(c).max(1)
	}

	fn take_total_count(&mut self) -> usize {
		let op_c = self.pending_op.and_then(|p| p.count).unwrap_or(1);
		let c = self.count.take().unwrap_or(1);
		if let Some(p) = &mut self.pending_op {
			p.count = None;
		}
		op_c.saturating_mul(c).max(1)
	}

	fn clear_pending(&mut self) {
		self.count = None;
		self.register = None;
		self.prefix = None;
		self.pending_op = None;
		self.cmd_keys.clear();
	}

	fn finalize_immediate_edit(&mut self) {
		if self.replaying == 0 && !self.cmd_keys.is_empty() {
			self.last_dot = Some(std::mem::take(&mut self.cmd_keys));
		} else {
			self.cmd_keys.clear();
		}
	}

	fn replay_dot(
		&mut self,
		override_count: Option<usize>,
		rope: &Rope,
		sels: &Selections,
		ctx: &VimContext,
	) -> VimOutcome {
		let Some(mut events) = self.last_dot.clone() else {
			return VimOutcome { handled: true, ..VimOutcome::default() };
		};
		if let Some(n) = override_count {
			// Replace any leading count digits in the recorded dot sequence with
			// `n`.
			let mut first_non_digit = 0;
			while let Some(RecordedEvent::Key(k)) = events.get(first_non_digit) {
				if matches!(k.plain_char(), Some('0'..='9')) {
					first_non_digit += 1;
				} else {
					break;
				}
			}
			let mut prefix: Vec<RecordedEvent> = n
				.to_string()
				.chars()
				.map(|c| RecordedEvent::Key(KeyStroke::char(c)))
				.collect();
			prefix.extend(events.drain(first_non_digit..));
			events = prefix;
		}
		self.replay_events(&events, 1, rope, sels, ctx)
	}

	fn replay_macro(
		&mut self,
		reg: char,
		count: usize,
		rope: &Rope,
		sels: &Selections,
		ctx: &VimContext,
	) -> VimOutcome {
		let Some(events) = self.macros.get(&reg).cloned() else {
			return VimOutcome { handled: true, ..VimOutcome::default() };
		};
		self.replay_events(&events, count, rope, sels, ctx)
	}

	/// Replays `events` `count` times against `rope` & `sels`, composing all
	/// edits into one `ChangeSet`.
	fn replay_events(
		&mut self,
		events: &[RecordedEvent],
		count: usize,
		rope: &Rope,
		sels: &Selections,
		ctx: &VimContext,
	) -> VimOutcome {
		if self.replaying >= MAX_MACRO_DEPTH || events.is_empty() {
			return VimOutcome { handled: true, ..VimOutcome::default() };
		}
		if self.replaying == 0 {
			self.replay_steps = 0;
		}
		self.replaying += 1;
		let mut work_rope = rope.clone();
		let mut work_sels = sels.clone();
		let mut composed = ChangeSet::new(rope.len());
		let mut last_scroll = None;
		let mut last_ex = None;

		'outer: for _ in 0..count.max(1) {
			for ev in events {
				if self.replay_steps >= MAX_MACRO_STEPS {
					// Cancel pending keys and leave Visual or Insert with the same
					// caret as an explicit Escape on the edited buffer.
					let cancel = self.handle_key(KeyStroke::esc(), &work_rope, &work_sels, ctx);
					if let Some(sels) = cancel.sels {
						work_sels = sels;
					}
					break 'outer;
				}
				self.replay_steps += 1;
				match ev {
					RecordedEvent::Key(stroke)
					| RecordedEvent::Put(stroke, _)
					| RecordedEvent::Replay(stroke) => {
						let out = self.handle_key(*stroke, &work_rope, &work_sels, ctx);
						if let Some(cs) = out.changes {
							work_rope.apply(&cs);
							composed = composed.compose(&cs);
						}
						if let Some(s) = out.sels {
							work_sels = s;
						}
						if out.clipboard.is_some() {
							self.replay_clipboard = out.clipboard;
						}
						if out.scroll.is_some() {
							last_scroll = out.scroll;
						}
						if out.ex.is_some() {
							last_ex = out.ex;
						}
					},
					RecordedEvent::InsertText(text) => {
						let cs = apply_replay_insert(
							&mut work_rope,
							&mut work_sels,
							text,
							self.mode == VimMode::Replace,
						);
						if !cs.is_empty() {
							self.on_changes(&cs);
							composed = composed.compose(&cs);
						}
					},
					RecordedEvent::InsertBackspace => {
						let cs = apply_replay_backspace(&mut work_rope, &mut work_sels);
						if !cs.is_empty() {
							self.on_changes(&cs);
							composed = composed.compose(&cs);
						}
					},
					RecordedEvent::InsertNewline => {
						let cs = apply_replay_insert(&mut work_rope, &mut work_sels, &ctx.eol, false);
						if !cs.is_empty() {
							self.on_changes(&cs);
							composed = composed.compose(&cs);
						}
					},
					RecordedEvent::InsertTab => {
						let cs =
							apply_replay_insert(&mut work_rope, &mut work_sels, &ctx.indent_unit, false);
						if !cs.is_empty() {
							self.on_changes(&cs);
							composed = composed.compose(&cs);
						}
					},
				}
			}
		}

		self.replaying -= 1;
		let has_changes = !composed.is_empty();
		VimOutcome {
			handled: true,
			changes: has_changes.then_some(composed),
			sels: Some(work_sels),
			scroll: last_scroll,
			ex: last_ex,
			clipboard: if self.replaying == 0 {
				self.replay_clipboard.take()
			} else {
				None
			},
			needs_edit: has_changes,
			..VimOutcome::default()
		}
	}
}

fn apply_replay_insert(
	rope: &mut Rope,
	sels: &mut Selections,
	text: &str,
	replace: bool,
) -> ChangeSet {
	let mut b = ChangeSet::builder(rope.len());
	let mut new_sels = Vec::with_capacity(sels.len());
	let mut delta: isize = 0;
	for sel in sels.iter() {
		let range = if replace && sel.is_empty() {
			let line_end = rope
				.line_range(rope.byte_to_line(sel.head.min(rope.len())))
				.end;
			let mut end = sel.head;
			for _ in text.chars() {
				if end >= line_end {
					break;
				}
				end = next_char_boundary(rope, end);
			}
			sel.head..end
		} else {
			sel.range()
		};
		let new_pos = (range.start as isize + delta) as usize + text.len();
		delta += text.len() as isize - (range.end - range.start) as isize;
		b.replace(range, text);
		new_sels.push(Selection::caret(new_pos));
	}
	let cs = b.finish();
	rope.apply(&cs);
	*sels = Selections::new(new_sels, sels.primary_index());
	cs
}

fn apply_replay_backspace(rope: &mut Rope, sels: &mut Selections) -> ChangeSet {
	let mut b = ChangeSet::builder(rope.len());
	let mut new_sels = Vec::with_capacity(sels.len());
	let mut delta: isize = 0;
	for sel in sels.iter() {
		let range = if !sel.is_empty() {
			sel.range()
		} else if sel.head > 0 {
			prev_char_boundary(rope, sel.head)..sel.head
		} else {
			0..0
		};
		let new_pos = (range.start as isize + delta) as usize;
		delta -= (range.end - range.start) as isize;
		if !range.is_empty() {
			b.delete(range);
		}
		new_sels.push(Selection::caret(new_pos));
	}
	let cs = b.finish();
	rope.apply(&cs);
	*sels = Selections::new(new_sels, sels.primary_index());
	cs
}
