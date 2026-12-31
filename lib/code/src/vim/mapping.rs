//! Non-recursive mappings. Buffer only possible prefixes; release an unmatched
//! key through the editor's ordinary typing path, then reconsider the suffix in
//! the resulting mode. For example, with `jk` mapped, `jjk` types one `j`.

use smallvec::SmallVec;
use stencil_ui::{BeforeInput, Document, EditCommand, NodeId, TimerId};
use stencil_vim::{KeyStroke, VimKey, VimMode, vimrc::Resolution};

use super::{VimController, dispatch};
use crate::{host::CodeNode, input};

const TIMEOUT_MS: f64 = 1_000.0;

type Keys = SmallVec<[KeyStroke; 4]>;

pub(super) struct Pending {
	keys:  Keys,
	timer: TimerId,
}

impl VimController {
	pub(super) fn maps(&self, stroke: KeyStroke) -> bool {
		self.pending.is_some()
			|| self.config.as_ref().is_some_and(|rc| {
				self.state.can_map(stroke)
					&& !matches!(rc.resolve(self.state.mode(), &[stroke]), Resolution::None)
			})
	}

	pub(super) fn cancel_pending(&mut self, ui: &mut Document, root: NodeId) {
		self.cancel_read();
		if let Some(pending) = self.pending.take() {
			ui.cancel_timer_for(root, pending.timer);
		}
	}
}

/// A click, focus change, paste or host command ends the sequence. Deliver
/// buffered typing before the caret moves, but never run a command on blur.
pub(crate) fn interrupt(ui: &mut Document, root: NodeId) {
	let Some(node) = ui.state_mut::<CodeNode>(root) else {
		return;
	};
	node.view.vim.cancel_read();
	let Some(pending) = node.view.vim.pending.take() else {
		return;
	};
	let typing = node.view.vim_allows_text_input();
	ui.cancel_timer_for(root, pending.timer);
	if typing {
		for key in pending.keys {
			insert(ui, root, key);
		}
	}
}

/// `None` means the timeout elapsed. An ambiguous binding wins then, or
/// when the next key rules out every longer binding.
pub(super) fn feed(
	ui: &mut Document,
	root: NodeId,
	stroke: Option<KeyStroke>,
	copied: &mut Option<String>,
) -> bool {
	let Some(node) = ui.state_mut::<CodeNode>(root) else {
		return false;
	};
	let vim = &mut node.view.vim;
	let Some(config) = vim.config.clone() else {
		return false;
	};
	let mut keys = if let Some(pending) = vim.pending.take() {
		if stroke.is_some() {
			ui.cancel_timer_for(root, pending.timer);
		}
		pending.keys
	} else {
		Keys::new()
	};
	if let Some(key) = stroke {
		keys.push(key);
	}
	let mut handled = true;
	let mut rest = &keys[..];
	'sequence: while let Some(&key) = rest.first() {
		let Some(node) = ui.state_mut::<CodeNode>(root) else {
			break;
		};
		// A shorter match may have started a put. The unmatched suffix is
		// physical input, not part of that mapping's output.
		node.view.vim.cancel_read();
		let state = &node.view.vim.state;
		let mut matched = None;
		if state.can_map(key) {
			for n in (1..=rest.len()).rev() {
				match config.resolve(state.mode(), &rest[..n]) {
					Resolution::Prefix | Resolution::Ambiguous(_)
						if n == rest.len() && stroke.is_some() =>
					{
						let timer = ui.after_for(root, TIMEOUT_MS, move |ui| {
							let mut copied = None;
							feed(ui, root, None, &mut copied);
							if let Some(text) = copied {
								ui.copy(text);
							}
						});
						if let Some(node) = ui.state_mut::<CodeNode>(root) {
							node.view.vim.pending = Some(Pending { keys: Keys::from_slice(rest), timer });
						}
						break 'sequence;
					},
					Resolution::Exact(rhs) | Resolution::Ambiguous(rhs) => {
						matched = Some((n, rhs));
						break;
					},
					Resolution::Prefix | Resolution::None => {},
				}
			}
		}
		if let Some((n, rhs)) = matched {
			output(ui, root, rhs, copied);
			rest = &rest[n..];
		} else {
			let consumed = dispatch(ui, root, key, copied, false);
			if rest.len() == 1 && stroke.is_some() {
				// The platform can still handle the current event normally.
				handled = consumed;
			} else if !consumed {
				insert(ui, root, key);
			}
			rest = &rest[1..];
		}
	}
	handled
}

/// Play a mapping's right-hand side, or resume it after a clipboard read.
pub(super) fn output(
	ui: &mut Document,
	root: NodeId,
	keys: &[KeyStroke],
	copied: &mut Option<String>,
) {
	for &key in keys {
		if !dispatch(ui, root, key, copied, true) {
			insert(ui, root, key);
		}
	}
}

/// Synthetic keys have no platform text event. Use the same edit commands
/// as physical typing, never send a shortcut back through the host.
fn insert(ui: &mut Document, root: NodeId, key: KeyStroke) {
	if !ui
		.state::<CodeNode>(root)
		.is_some_and(|node| matches!(node.view.vim.state.mode(), VimMode::Insert | VimMode::Replace))
	{
		return;
	}
	let extend = key.mods.shift;
	let cmd = match key.key {
		VimKey::Char(c) if key.plain_char().is_some() => {
			input::apply_input(ui, root, BeforeInput::Insert(c.to_string()));
			return;
		},
		VimKey::Enter => EditCommand::InsertNewline,
		VimKey::Tab => EditCommand::InsertTab,
		VimKey::BackTab => {
			input::run_chord(ui, root, crate::keys::Chord::Indent(true));
			return;
		},
		VimKey::Backspace => EditCommand::DeleteBackward,
		VimKey::Delete => EditCommand::DeleteForward,
		VimKey::Left => EditCommand::MoveLeft { extend },
		VimKey::Right => EditCommand::MoveRight { extend },
		VimKey::Up => EditCommand::MoveUp { extend },
		VimKey::Down => EditCommand::MoveDown { extend },
		VimKey::Home => EditCommand::MoveLineStart { extend },
		VimKey::End => EditCommand::MoveLineEnd { extend },
		VimKey::PageUp => EditCommand::PageUp { extend },
		VimKey::PageDown => EditCommand::PageDown { extend },
		VimKey::Char(_) | VimKey::Escape => return,
	};
	input::command(ui, root, cmd);
}
