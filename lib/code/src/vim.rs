//! Vim modal editing integration for [`CodeView`].
//!
//! Hooks [`stencil_vim::VimState`] into `CodeView`, intercepts key events
//! before default editing commands when Vim mode is enabled, drives a slim
//! floating bottom glass command bar (`:` / `/` / `?`) inside the view,
//! switches the caret shape per Vim mode (block / bar / underline), and
//! exposes live mode/pending/macro status in [`CodeView::facts`].

pub(crate) mod mapping;

use std::sync::Arc;

use stencil_kit::caret::CaretShape;
use stencil_textbuf::{EditKind, Transaction};
use stencil_ui::{Key, KeyPress, Keymap, NodeId, Tag, ui};
use stencil_vim::{
	CaretKind, CommentTokens, ExCommand, HostAction, KeyStroke, ScrollCmd, VimContext, VimKey,
	VimMode, VimMods, VimOption, VimState, VimStatus,
};

use crate::{
	CodeAction, CodePolicy, CodeView, Document, Vimrc, WrapMode, comments, eol_str, host,
	settings::LineNumberMode,
};

/// Floating bottom glass command bar (`:` / `/` / `?` and status messages).
struct VimBar {
	root:   NodeId,
	prompt: NodeId,
	text:   NodeId,
	msg:    NodeId,
}

/// Per-view Vim controller stored on [`CodeView`].
#[derive(Default)]
pub(crate) struct VimController {
	/// Whether Vim modal editing is active on this view.
	pub(crate) enabled: bool,
	/// Pure Vim state machine.
	pub(crate) state:   VimState,
	config:             Option<Arc<Vimrc>>,
	pending:            Option<mapping::Pending>,
	read_id:            u64,
	reading:            Option<Box<Reading>>,
	/// Slim bottom glass command bar, mounted lazily when Vim is enabled.
	bar:                Option<VimBar>,
}

impl CodeView {
	/// Enables or disables Vim modal editing on this view.
	pub fn set_vim_mode(&mut self, ui: &mut stencil_ui::Document, on: bool) {
		if self.vim.enabled == on {
			return;
		}
		self.vim.cancel_pending(ui, self.nodes.root);
		self.vim.enabled = on;
		self.vim.state.reset_to_normal();
		if on {
			self.ensure_vim_bar(ui);
		} else {
			self.vim.state.set_relative_numbers(false);
			if let Some(bar) = &self.vim.bar {
				ui.remove_class(bar.root, "on");
			}
		}
		self.sync_vim_chrome(ui);
	}

	/// Apply the host's parsed configuration without resetting the mode,
	/// registers or an in-flight mapping on unrelated preference changes.
	pub fn set_vimrc(&mut self, ui: &mut stencil_ui::Document, config: Option<Arc<Vimrc>>) {
		if self.vim.config == config {
			return;
		}
		self.vim.cancel_pending(ui, self.nodes.root);
		self
			.vim
			.state
			.set_clipboard(config.as_ref().is_some_and(|rc| rc.clipboard));
		self.vim.config = config;
	}

	/// Whether Vim modal editing is enabled.
	#[must_use]
	pub const fn vim_mode(&self) -> bool {
		self.vim.enabled
	}

	/// Current Vim status snapshot, or `None` when Vim mode is off.
	#[must_use]
	pub fn vim_status(&self) -> Option<VimStatus> {
		self.vim.enabled.then(|| self.vim.state.status())
	}

	/// Whether normal text insertion (`BeforeInput`) should flow to the buffer.
	///
	/// True when Vim mode is off, or when Vim is in `Insert` or `Replace` mode.
	#[must_use]
	pub const fn vim_allows_text_input(&self) -> bool {
		!self.vim.enabled || matches!(self.vim.state.mode(), VimMode::Insert | VimMode::Replace)
	}

	/// Effective caret shape: Vim mode overrides the host shape when active
	/// (block in Normal/Visual, bar in Insert, underline in
	/// Replace/OperatorPending).
	#[must_use]
	pub const fn effective_cursor_shape(&self) -> Option<CaretShape> {
		if self.vim.enabled {
			Some(match self.vim.state.caret_kind() {
				CaretKind::Block => CaretShape::Block,
				CaretKind::Bar => CaretShape::Bar,
				CaretKind::Underline => CaretShape::Underline,
			})
		} else {
			self.carets.cursor.shape
		}
	}

	/// Mounts the slim bottom glass command bar inside the view if not mounted
	/// yet.
	fn ensure_vim_bar(&mut self, ui: &mut stencil_ui::Document) {
		if self.vim.bar.is_some() {
			return;
		}
		let (mut prompt, mut text, mut msg) =
			(NodeId::default(), NodeId::default(), NodeId::default());
		let bar_root = ui.create(Tag::Div);
		ui.append(self.nodes.root, bar_root);
		ui!(patch ui, bar_root =>
			<div class="ed-vimbar" role="status" aria-live="polite">
				<span ref={&mut prompt} class="ed-vim-prompt"/>
				<span ref={&mut text} class="ed-vim-text"/>
				<span ref={&mut msg} class="ed-vim-msg"/>
			</div>
		);
		self.vim.bar = Some(VimBar { root: bar_root, prompt, text, msg });
	}

	/// The line-number mode the gutter shows: Vim's `relativenumber` overlays
	/// [`LineNumberMode::Hybrid`] while Vim mode is enabled, else the view's
	/// configured [`LineNumberMode`].
	pub(crate) const fn effective_line_numbers(&self) -> LineNumberMode {
		if self.vim.enabled && self.vim.state.relative_numbers() {
			LineNumberMode::Hybrid
		} else {
			self.text.line_numbers
		}
	}

	/// Syncs caret shape, overwrite mode, relative line numbers, and the command
	/// bar.
	pub(crate) fn sync_vim_chrome(&mut self, ui: &mut stencil_ui::Document) {
		let shape = self.effective_cursor_shape();
		let mode = self.effective_line_numbers();
		self.carets.overwrite = self.vim.enabled && self.vim.state.mode() == VimMode::Replace;
		{
			let mut frame = self.rows.frame.borrow_mut();
			let changed = frame.shape != shape || frame.line_numbers != mode;
			frame.shape = shape;
			frame.line_numbers = mode;
			if changed {
				ui.mark_paint(self.nodes.text);
			}
		}
		if self.vim.enabled {
			self.ensure_vim_bar(ui);
			if let Some(bar) = &self.vim.bar {
				let status = self.vim.state.status();
				if let Some((prompt, input)) = status.cmdline {
					ui.add_class(bar.root, "on");
					ui.remove_class(bar.root, "err");
					ui.set_text(bar.prompt, &prompt.prefix().to_string());
					ui.set_text(bar.text, &input);
					ui.set_text(bar.msg, "");
				} else if let Some(msg) = status.message {
					ui.add_class(bar.root, "on");
					ui.toggle_class(bar.root, "err", status.is_error);
					ui.set_text(bar.prompt, "");
					ui.set_text(bar.text, "");
					ui.set_text(bar.msg, &msg);
				} else if let Some(rec) = status.recording {
					ui.add_class(bar.root, "on");
					ui.remove_class(bar.root, "err");
					ui.set_text(bar.prompt, "");
					ui.set_text(bar.text, "");
					ui.set_text(bar.msg, &format!("recording @{rec}"));
				} else {
					ui.remove_class(bar.root, "on");
					ui.remove_class(bar.root, "err");
					ui.set_text(bar.prompt, "");
					ui.set_text(bar.text, "");
					ui.set_text(bar.msg, "");
				}
			}
		}
		let now = ui.now;
		ui.wake_at(now);
	}

	/// Builds a [`VimContext`] snapshot from the view and document.
	pub(crate) fn vim_context(&self, doc: &Document, clipboard: Option<String>) -> VimContext {
		let grammar = doc.meta.grammar();
		let (line_cmt, block_cmt) = comments(&grammar);
		let comments = CommentTokens {
			line:  line_cmt.map(str::to_owned),
			block: block_cmt.map(|(a, b)| (a.to_owned(), b.to_owned())),
		};
		let row_h = self.row_h().max(1.0);
		let visible_lines = (f64::from(self.text.size[1]) / row_h).floor().max(1.0) as usize;
		VimContext {
			indent_unit: crate::document::indent_unit(doc.meta.indent).to_owned(),
			eol: eol_str(doc.meta.stored.newline).to_owned(),
			comments,
			first_line: self.scroll.anchor.line,
			visible_lines,
			clipboard,
		}
	}

	/// Applies a Vim viewport scroll directive (`zz`, `zt`, `zb`, `⌃D`, `⌃U`,
	/// `⌃F`, `⌃B`).
	pub(crate) fn apply_vim_scroll(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		cmd: ScrollCmd,
	) {
		let head = self.sels.primary().head;
		let (_, row, _) = self.text.map.point(&doc.text, head);
		let h = self.row_h();
		let view_h = f64::from(self.text.size[1]);
		let target = match cmd {
			ScrollCmd::Center => (row as f64 + 0.5).mul_add(h, -view_h * 0.5),
			ScrollCmd::Top => (row as f64) * h,
			ScrollCmd::Bottom => ((row + 1) as f64).mul_add(h, -view_h),
			ScrollCmd::Lines(delta) => f64::from(delta).mul_add(h, self.offset()),
		};
		self.clear_wheel();
		self.set_offset(target);
		self.layout(ui, doc);
	}
}

/// Converts a `stencil-ui` [`KeyPress`] into a [`KeyStroke`] for `stencil-vim`.
///
/// Returns `None` for host-level Command/Super chords so app shortcuts (`⌘S`,
/// `⌘P`, `⌘C`, `⌘V`, `⌘W`, ...) pass straight through to the host.
#[must_use]
pub const fn key_press_to_vim(press: &KeyPress) -> Option<KeyStroke> {
	// Ignore Command on Apple and Super/Win on PC.
	let (ctrl, super_held) = match Keymap::HOST {
		Keymap::Apple => (press.mods.secondary, press.mods.primary),
		Keymap::Pc => (press.mods.primary, press.mods.secondary),
	};
	if super_held {
		return None;
	}
	let mods = VimMods { ctrl, alt: press.mods.alt, shift: press.mods.shift };
	let key = match press.key {
		// Window key events fold ASCII letters for shortcut matching. Vim
		// distinguishes e.g. `i` from `I`; punctuation is already shifted.
		Key::Char(c) if mods.shift => VimKey::Char(c.to_ascii_uppercase()),
		Key::Char(c) => VimKey::Char(c),
		Key::Space => VimKey::Char(' '),
		Key::Enter => VimKey::Enter,
		Key::Escape => VimKey::Escape,
		Key::Backspace => VimKey::Backspace,
		Key::Delete => VimKey::Delete,
		Key::Tab => {
			if press.mods.shift {
				VimKey::BackTab
			} else {
				VimKey::Tab
			}
		},
		Key::Left => VimKey::Left,
		Key::Right => VimKey::Right,
		Key::Up => VimKey::Up,
		Key::Down => VimKey::Down,
		Key::Home => VimKey::Home,
		Key::End => VimKey::End,
		Key::PageUp => VimKey::PageUp,
		Key::PageDown => VimKey::PageDown,
		Key::F(_) | Key::Other(_) => return None,
	};
	Some(KeyStroke { key, mods })
}

/// Whether the code view at `root` is in a Vim mode that has no command for
/// `press` and would only keep it from the text ([`VimState::swallows`]), so
/// the app may run its own ([`CodePolicy::keeps`]).
#[must_use]
pub fn swallows(ui: &stencil_ui::Document, root: NodeId, press: &KeyPress) -> bool {
	key_press_to_vim(press).is_some_and(|stroke| {
		ui.state::<host::CodeNode>(root).is_some_and(|node| {
			let vim = &node.view.vim;
			vim.enabled && vim.state.swallows(stroke) && !vim.maps(stroke)
		})
	})
}

/// Handles a `KeyDown` event through Vim when Vim mode is enabled on the code
/// view.
///
/// Returns `true` if Vim consumed the key event (preventing default
/// chords/typing).
pub(crate) fn handle_keydown(
	ui: &mut stencil_ui::Document,
	root: NodeId,
	press: &KeyPress,
) -> bool {
	let Some(node) = ui.state_mut::<host::CodeNode>(root) else {
		return false;
	};
	if !node.view.vim.enabled {
		return false;
	}
	let Some(stroke) = key_press_to_vim(press) else {
		// Shift goes down on its own before the key it changes, which may be
		// the next one of a mapping.
		if !matches!(press.key, Key::Other(code) if code.is_modifier()) {
			mapping::interrupt(ui, root);
		}
		return false;
	};
	// A new physical key supersedes a put that hasn't landed. In particular,
	// Insert must get its ordinary platform text events without waiting.
	node.view.vim.cancel_read();
	let mut copied = None;
	let handled = if node.view.vim.maps(stroke) {
		mapping::feed(ui, root, Some(stroke), &mut copied)
	} else {
		dispatch(ui, root, stroke, &mut copied, false)
	};
	if let Some(text) = copied {
		ui.copy(text);
	}
	handled
}

/// Identifies one asynchronous Vim clipboard read, even if a later put in
/// the same view supersedes it before the host answers.
#[derive(Clone, Copy, Debug)]
pub struct ClipboardRead {
	/// The code view that owns the request.
	pub root: NodeId,
	id:       u64,
}

/// Only the remainder of the same non-recursive mapping waits for the put.
struct Reading {
	put:    KeyStroke,
	mapped: bool,
	next:   Vec<KeyStroke>,
}

impl VimController {
	fn cancel_read(&mut self) {
		if self.reading.take().is_some() && self.state.mode() == VimMode::Normal {
			// Don't let a count, register or `@` prefix bind to the next key.
			// Visual mode still owns its selection until e.g. Escape.
			self.state.reset_to_normal();
		}
	}
}

/// Complete a [`CodePolicy::clipboard_text`] request. A cancelled read
/// cannot consume the reply slot of a newer put.
pub fn clipboard_ready(
	ui: &mut stencil_ui::Document,
	request: ClipboardRead,
	text: Option<String>,
) {
	let root = request.root;
	let focused = ui.focused() == Some(root) && ui.window_focused();
	let Some(node) = ui.state_mut::<host::CodeNode>(root) else {
		return;
	};
	let vim = &mut node.view.vim;
	if request.id != vim.read_id {
		return;
	}
	// Blur notifications can still be queued when the host answers.
	if !focused {
		vim.cancel_read();
		return;
	}
	let Some(read) = vim.reading.take() else {
		return;
	};
	let mut copied = None;
	apply_stroke(ui, root, read.put, &mut copied, read.mapped, text);
	mapping::output(ui, root, &read.next, &mut copied);
	if let Some(text) = copied {
		ui.copy(text);
	}
}

/// Dispatch one unmapped stroke. Within a mapping, a put must see the most
/// recent yank even before the window has drained the clipboard request.
fn dispatch(
	ui: &mut stencil_ui::Document,
	root: NodeId,
	stroke: KeyStroke,
	copied: &mut Option<String>,
	mapped: bool,
) -> bool {
	let Some(node) = ui.state_mut::<host::CodeNode>(root) else {
		return false;
	};
	let vim = &mut node.view.vim;
	if mapped && let Some(read) = &mut vim.reading {
		read.next.push(stroke);
		return true;
	}
	let needs_text = vim.state.needs_clipboard(stroke);
	if needs_text
		&& copied.is_none()
		&& let Some(request) = ui
			.context::<CodePolicy>(root)
			.and_then(|p| p.clipboard_text.clone())
	{
		let vim = &mut ui.state_mut::<host::CodeNode>(root).unwrap().view.vim;
		vim.read_id += 1;
		vim.reading = Some(Box::new(Reading { put: stroke, mapped, next: Vec::new() }));
		let read = ClipboardRead { root, id: vim.read_id };
		request(ui, read);
		return true;
	}
	let text = if needs_text { copied.clone() } else { None };
	apply_stroke(ui, root, stroke, copied, mapped, text)
}

fn apply_stroke(
	ui: &mut stencil_ui::Document,
	root: NodeId,
	stroke: KeyStroke,
	copied: &mut Option<String>,
	mapped: bool,
	clipboard: Option<String>,
) -> bool {
	enum Post {
		None,
		Moved,
		Edited(Transaction),
		Refused,
		Undo(usize),
		Redo(usize),
		JumpBack,
		JumpForward,
	}

	let mut ex_cmd: Option<ExCommand> = None;
	let mut jump_from: Option<usize> = None;
	let mut post = Post::None;
	let mut handled = false;

	host::lend(ui, root, |ui, view, doc| {
		if !view.vim.enabled {
			return;
		}
		// While in Insert/Replace mode, let non-cancel keys flow to BeforeInput,
		// recording special keys (Enter, Backspace, Tab) for dot-repeat & macros.
		if matches!(view.vim.state.mode(), VimMode::Insert | VimMode::Replace) && !stroke.is_cancel()
		{
			if matches!(stroke.key, VimKey::Backspace | VimKey::Enter | VimKey::Tab) {
				view.vim.state.record_insert_special(stroke.key);
			}
			return;
		}

		view.catch_up(doc);
		let ctx = view.vim_context(doc, clipboard);
		let before_sels = view.sels.clone();
		let out = view
			.vim
			.state
			.handle_key(stroke, &doc.text, &before_sels, &ctx);
		handled = out.handled;
		if !handled {
			return;
		}

		let refused = out.needs_edit && doc.read_only();
		if !refused && out.clipboard.is_some() {
			*copied = out.clipboard;
		}
		jump_from = out.jump_from;

		if refused {
			post = Post::Refused;
		} else if let Some(changes) = out.changes {
			let after = out.sels.unwrap_or_else(|| before_sels.mapped(&changes));
			let tx = Transaction {
				changes,
				before: before_sels,
				after,
				kind: EditKind::Other,
				at_ms: ui.now,
			};
			view.apply(ui, doc, &tx);
			post = Post::Edited(tx);
		} else if let Some(sels) = out.sels {
			view.set_selections(ui, doc, sels);
			post = Post::Moved;
		}

		if let Some(scroll) = out.scroll {
			view.apply_vim_scroll(ui, doc, scroll);
		}

		if let Some(ex) = out.ex {
			match ex {
				ExCommand::SetOption(VimOption::Wrap(on)) => {
					view.set_wrap(
						ui,
						doc,
						if on {
							WrapMode::Whitespace
						} else {
							WrapMode::Never
						},
					);
				},
				ExCommand::SetOption(VimOption::Number(on)) => {
					view.set_line_numbers(ui, on);
				},
				ExCommand::SetOption(VimOption::RelativeNumber(_)) => {},
				ExCommand::NoHlSearch => {
					ui.mark_paint(view.nodes.text);
				},
				other => {
					ex_cmd = Some(other);
				},
			}
		}

		if let Some(act) = out.action {
			post = match act {
				HostAction::Undo(n) => Post::Undo(n),
				HostAction::Redo(n) => Post::Redo(n),
				HostAction::JumpBack => Post::JumpBack,
				HostAction::JumpForward => Post::JumpForward,
			};
		}

		view.sync_vim_chrome(ui);
	});

	if !handled {
		return false;
	}

	if let Some(from) = jump_from {
		ui.emit(root, CodeAction::JumpRecord(from));
	}
	match post {
		Post::None | Post::Moved => {
			// Mode badge, pending keys, or selection may have changed.
			ui.emit(root, CodeAction::SelectionChanged);
		},
		Post::Edited(tx) => {
			ui.emit(root, CodeAction::Edited(tx));
			ui.emit(root, CodeAction::SelectionSynced);
		},
		Post::Refused => {
			ui.emit(root, CodeAction::Refused);
		},
		Post::Undo(n) => {
			for _ in 0..n {
				crate::input::run_chord(ui, root, crate::keys::Chord::Undo);
			}
		},
		Post::Redo(n) => {
			for _ in 0..n {
				crate::input::run_chord(ui, root, crate::keys::Chord::Redo);
			}
		},
		Post::JumpBack => {
			if let Some(jump_nav) = ui
				.context::<CodePolicy>(root)
				.and_then(|p| p.jump_nav.clone())
			{
				jump_nav(ui, root, false);
			}
		},
		Post::JumpForward => {
			if let Some(jump_nav) = ui
				.context::<CodePolicy>(root)
				.and_then(|p| p.jump_nav.clone())
			{
				jump_nav(ui, root, true);
			}
		},
	}
	if let Some(cmd) = ex_cmd
		&& (!mapped || matches!(cmd, ExCommand::Write { path: None }))
	{
		ui.emit(root, CodeAction::VimEx(cmd));
	}
	true
}
