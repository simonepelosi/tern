//! The composer a comment is written in, floating over the foot of what it is
//! on: a review's rows (`git::diff::comments`) or a rendered document
//! (`file::comments`). ⌘↩ (Ctrl+Enter) saves, Esc cancels.

use std::borrow::Cow;

use stencil_i18n::tr;
use stencil_kit::{SubmitPolicy, TextArea, TextAreaHandle};
use stencil_ui::{Document, Key, NodeId, Sheet, sheet, ui};
use tern_icons::Icon;

use super::keymap;

/// The composer's looks; its host's component takes it as a skin.
pub(super) const SHEET: Sheet = sheet!("../../styles/comment.css");

/// What a [`composer`] shows.
pub(super) struct Composer {
	/// What the comment is on, in words.
	pub title:   String,
	/// The file's name.
	pub file:    String,
	/// What the field starts with.
	pub text:    String,
	/// The saving button's label.
	pub submit:  Cow<'static, str>,
	/// Whether it can go to an agent as a question instead
	/// ([`ComposerAction::Ask`]).
	pub asks:    bool,
	/// Whether it rewrites a comment that can be deleted
	/// ([`ComposerAction::Delete`]).
	pub deletes: bool,
}

/// What a composer's buttons and keys emit from its host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ComposerAction {
	/// Close it unsaved.
	Cancel,
	/// Ask an agent what it says instead of saving it.
	Ask,
	/// Delete the comment it rewrites.
	Delete,
	/// Save it.
	Submit,
}

/// Shows `content` in the composer's slot `host` (`div.cmt`), or closes it;
/// the open one's field.
///
/// The same patch site owns the dialog on both entry and dismissal. Edits
/// stay in the textarea; moving the cursor doesn't reapply the initial text.
pub(super) fn composer(
	ui: &mut Document,
	host: NodeId,
	content: Option<Composer>,
) -> Option<TextAreaHandle> {
	let mut area_node = None;
	ui!(patch ui, host =>
		<div class="cmt">
			if let Some(Composer { title, file, text, submit, asks, deletes }) = content {
				<div class="cmt-box" role="dialog" aria-label={&title}
					on:keydown={|doc, ev| {
						let act = match ev.key {
							Some(Key::Escape) => ComposerAction::Cancel,
							Some(Key::Enter) if ev.mods.primary || ev.mods.secondary => ComposerAction::Submit,
							_ => return,
						};
						ev.prevent();
						ev.stop();
						doc.emit(ev.current, act);
					}}>
					<div class="cmt-h">
						<i:message/>
						<span class="cmt-t">{title}</span>
						<span class="cmt-f">{file}</span>
					</div>
					<div class="cmt-field">
						<TextArea ref={&mut area_node}
							props={TextArea::default()
								.value(text)
								.placeholder(if asks {
									tr!("git.diff_comments.leave_a_comment_or_ask_an")
								} else {
									tr!("files_carly.file_comments.leave_a_comment")
								})
								.label(tr!("git.diff_comments.comment"))
								.min_rows(3)
								.max_rows(12)
								.submit_policy(SubmitPolicy::PrimaryEnter)}/>
					</div>
					<div class="cmt-r">
						<span class="cmt-k">{tr!(
							"git.diff_comments.value_to_value2",
							value = keymap::chord_label("cmd+enter"),
							value2 = submit.to_lowercase()
						)}</span>
						<span class="grow"/>
						if deletes {
							<button class="btn sm quiet cmt-del" on:click={ComposerAction::Delete}>{tr!("files_carly.file_comments.delete")}</button>
						}
						<button class="btn sm quiet" on:click={ComposerAction::Cancel}>{tr!("git.diff_comments.cancel")}</button>
						if asks {
							<button class="btn sm quiet cmt-ask" title={tr!("git.diff_comments.send_the_lines_and_what_you")}
								on:click={ComposerAction::Ask}><i:sparkle/>{tr!("git.diff_comments.ask_agent")}</button>
						}
						<button class="btn sm accent cmt-save" on:click={ComposerAction::Submit}>{submit}</button>
					</div>
				</div>
			}
		</div>
	);
	Some(ui.component_state::<TextArea>(area_node?)?.area())
}
