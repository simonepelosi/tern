//! A review's comments on files and lines (`git::review`): the composer, and
//! what the comments' buttons and the comment key do.
//!
//! A comment is on the file itself, or lines of one side of its diff
//! ([`Lines`]): the picked lines, else the line its row's comment button
//! (`.kd-ca`, on hover) or the line cursor is on (C, the picked-lines bar's
//! Comment). The composer ([`composer`]) floats over the rows' foot in place
//! of the picked-lines bar while the rows of its lines show it (`.cm`); ⌘↩
//! (Ctrl+Enter) saves, Esc cancels, and Ask agent sends what it says as a
//! question about the lines instead ([`ask_about`]). Comments show under
//! their lines as rows of their own (`body`'s `Vis::Note` rows), each with
//! Ask agent, Edit and Delete.
//! They belong to what the review reads in the repository
//! ([`crate::reviews`]): every review of the same shows them, after
//! restarts too.

use std::path::Path;

use stencil_git::{model::Scope, repo::OpenMode};
use stencil_i18n::tr;
use stencil_kit::TextAreaHandle;
use stencil_ui::{Document, NodeId};

use super::{DiffSnippet, body, nodes, surface, surface_mut};
use crate::{
	reviews::{self, Comment, Lines, Notes},
	session::hosts::HostId,
	view::{
		Tern,
		comment::{Composer, ComposerAction, composer},
		file::send::{fence, shown},
		git::{self, fmt},
	},
};

/// The comment being written in a review, its composer mounted.
pub struct Draft {
	/// The file and side of the diff it is on.
	owner:   (String, Scope),
	/// Its lines.
	target:  Option<Lines>,
	/// The comment it rewrites (`None`: a new one).
	editing: Option<u64>,
	/// The live editor owns the unsubmitted text.
	area:    TextAreaHandle,
}

pub(super) fn install(doc: &mut Document, host: NodeId, id: u64) {
	doc.on_action::<ComposerAction>(host, move |doc, &act| {
		crate::view::defer(doc, move |app| match act {
			// Deleting is on the comment's own menu.
			ComposerAction::Cancel | ComposerAction::Delete => cancel(app, id),
			ComposerAction::Ask => ask(app, id),
			ComposerAction::Submit => submit(app, id),
		});
		true
	});
}

/// The file and side review `id`'s diff shows (none for a whole file or
/// history).
fn owner(app: &Tern, id: u64) -> Option<(String, Scope)> {
	super::open(app, id)
		.filter(|o| o.mode == OpenMode::Diff)
		.map(|o| (o.request.path.clone(), o.request.scope.clone()))
}

/// Review `id`'s repository's comments, once read.
fn notes(app: &Tern, id: u64) -> Option<&Notes> {
	let root = git::root(app, id)?;
	app.session.reviews.get(&root)
}

/// C, the picked-lines bar's Comment: writes a comment in review `id` on
/// the picked lines, else on the line cursor's line.
pub fn comment(app: &mut Tern, id: u64) {
	if let Some(target) = target(app, id) {
		open(app, id, Some(target), None);
	}
}

/// The lines [`comment`] writes on in block `id` (none in a file's history,
/// whose lines are another commit's).
pub fn target(app: &Tern, id: u64) -> Option<Lines> {
	owner(app, id)?;
	body::comment_target(app, id, None)
}

/// A line's comment button in review `id`, on visual row `idx` (`old`: a
/// split row's old half).
pub(super) fn on_row(app: &mut Tern, id: u64, idx: usize, old: bool) {
	if let Some(target) = body::comment_target(app, id, Some((idx, old))) {
		open(app, id, Some(target), None);
	}
}

/// The header's comment button also works for images and binary changes.
pub(super) fn file(app: &mut Tern, id: u64) {
	open(app, id, None, None);
}

fn current(app: &Tern, id: u64, comment: u64) -> Option<Comment> {
	let mut c = notes(app, id)?.comment(comment)?.clone();
	if let Some(lines) = &mut c.lines
		&& let Some(range) = surface(app, id)?.body.note_lines(comment)
	{
		(lines.start, lines.end) = range;
	}
	Some(c)
}

/// Edit, on comment `comment`'s header in review `id`.
pub(super) fn edit(app: &mut Tern, id: u64, comment: u64) {
	if let Some(c) = current(app, id, comment) {
		open(app, id, c.lines, Some((comment, c.text)));
	}
}

/// Delete, on comment `comment`'s header in review `id` (a composer
/// editing it closes).
pub(super) fn delete(app: &mut Tern, id: u64, comment: u64) {
	let Some(root) = git::root(app, id) else {
		return;
	};
	if !app.session.reviews.change(&root, |n| n.remove(comment)) {
		return;
	}
	let editing = surface(app, id)
		.and_then(|d| d.draft.as_ref())
		.is_some_and(|d| d.editing == Some(comment));
	if editing {
		close(app, id);
		super::focus(app, id);
	}
	app.render();
}

/// The lines of review `id`'s comment being written.
pub(super) fn draft_lines(app: &Tern, id: u64) -> Option<(reviews::Side, u32, u32)> {
	let lines = surface(app, id)?.draft.as_ref()?.target.as_ref()?;
	Some((lines.side, lines.start, lines.end))
}

/// Whether a comment is being written in block `id`.
pub(super) fn drafting(app: &Tern, id: u64) -> bool {
	surface(app, id).is_some_and(|d| d.draft.is_some())
}

/// Closes block `id`'s composer once its file no longer shows.
pub(super) fn sync(app: &mut Tern, id: u64) {
	let owner = owner(app, id);
	let gone = surface(app, id)
		.and_then(|d| d.draft.as_ref())
		.is_some_and(|d| Some(&d.owner) != owner.as_ref());
	if gone {
		close(app, id);
	}
}

/// Opens review `id`'s composer on `target`, rewriting `editing` (its id
/// and text) when given; it takes the keys.
fn open(app: &mut Tern, id: u64, target: Option<Lines>, editing: Option<(u64, String)>) {
	close(app, id);
	let (Some(owner), Some(n)) = (owner(app, id), nodes(app, id)) else {
		return;
	};
	let lines = target.as_ref().map_or_else(
		|| tr!("git.diff_sheets.whole_file").into_owned(),
		|l| Lines::lines_label(l.start, l.end),
	);
	let (title, action) = match editing {
		Some(_) => (
			tr!("git.diff_comments.edit_comment_lines", lines = &lines),
			tr!("git.diff_comments.save"),
		),
		None => {
			(tr!("git.diff_comments.comment_lines", lines = &lines), tr!("git.diff_comments.comment"))
		},
	};
	let file = fmt::split_path(&owner.0).1.to_owned();
	let (editing, text) = editing.map_or((None, String::new()), |(c, text)| (Some(c), text));
	let host = super::child(&app.ui, n.root, "cmt");
	let content = Composer { title, file, text, submit: action, asks: true, deletes: false };
	let area = composer(&mut app.ui, host, Some(content)).expect("open comment composer");
	if let Some(diff) = surface_mut(app, id) {
		diff.draft = Some(Draft { owner, target, editing, area });
	}
	area.focus(&mut app.ui);
	app.render();
}

/// Saves review `id`'s comment being written (an empty one stays open).
fn submit(app: &mut Tern, id: u64) {
	let Some(d) = surface(app, id).and_then(|d| d.draft.as_ref()) else {
		return;
	};
	let value = d.area.value(&app.ui);
	let text = value.trim();
	if text.is_empty() {
		return;
	}
	let (path, target, editing) = (d.owner.0.clone(), d.target.clone(), d.editing);
	let Some(root) = git::root(app, id) else {
		return;
	};
	let source = git::review::notes_source(app, id);
	let at = fmt::now();
	let picked = editing.is_none() && target.is_some();
	app.session.reviews.change(&root, |n| {
		if let Some(comment) = editing {
			n.edit(comment, text, at)
		} else {
			let text = text.to_owned();
			n.add(Comment { id: 0, source, path, lines: target, text, at });
			true
		}
	});
	// The picked lines are commented on.
	if picked {
		git::with_repo(app, id, |repo, _| repo.clear_rows());
	}
	close(app, id);
	super::focus(app, id);
	app.render();
}

/// Ask agent, in review `id`'s composer: sends what it says (nothing
/// without text) as a question about its lines ([`ask_about`]) instead of
/// saving it.
fn ask(app: &mut Tern, id: u64) {
	let Some(d) = surface(app, id).and_then(|d| d.draft.as_ref()) else {
		return;
	};
	let question = d.area.value(&app.ui);
	if question.trim().is_empty() {
		return;
	}
	let (target, picked) = (d.target.clone(), d.editing.is_none() && d.target.is_some());
	close(app, id);
	if picked {
		git::with_repo(app, id, |repo, _| repo.clear_rows());
	}
	ask_about(app, id, target, &question);
}

/// Ask agent, on comment `comment`'s header in review `id`: what it says,
/// as a question about its lines ([`ask_about`]).
pub(super) fn ask_comment(app: &mut Tern, id: u64, comment: u64) {
	if let Some(c) = current(app, id, comment) {
		ask_about(app, id, c.lines, &c.text);
	}
}

/// Sends `question` about `target`'s lines of review `id`'s open file to
/// an agent in its repository (`git::review::ask_agent`), with the hunks
/// holding the lines ([`super::hunk_snippet`]).
fn ask_about(app: &mut Tern, id: u64, target: Option<Lines>, question: &str) {
	let (Some(open), Some(root)) = (super::open(app, id), git::root(app, id)) else {
		return;
	};
	let file = stencil_files::proto::join(&root.root, open.request.path.as_bytes());
	let snippet = target
		.as_ref()
		.and_then(|l| super::hunk_snippet(app, id, l.side, l.start, l.end));
	let (question, host) = (question.trim().to_owned(), root.host);
	git::review::ask_agent(app, id, move |cwd| {
		question_prompt(&question, target.as_ref(), &file, snippet.as_ref(), host, cwd)
	});
}

/// The prompt asking an agent working in `cwd` on `host` (the repository's)
/// `question` about `target`'s lines of `file`: the question, then the
/// lines, and the hunks holding them as a patch ([`DiffSnippet::prompt`]),
/// else the last line's text.
fn question_prompt(
	question: &str,
	target: Option<&Lines>,
	file: &Path,
	snippet: Option<&DiffSnippet>,
	host: HostId,
	cwd: &Path,
) -> String {
	let Some(target) = target else {
		return format!(
			"{question}\n\nAbout the whole file: {}\n",
			shown(file, host, host, cwd).display()
		);
	};
	let side = match target.side {
		reviews::Side::Old => "old",
		reviews::Side::New => "new",
	};
	let lines = if target.start == target.end {
		tr!("git.diff_comments.side_line_value", side = side, value = target.end)
	} else {
		tr!(
			"git.diff_comments.side_lines_value_value3",
			side = side,
			value = target.start,
			value3 = target.end
		)
	};
	if let Some(snippet) = snippet {
		format!("{question}\n\nAbout {lines} of this change:\n{}", snippet.prompt(host, cwd))
	} else {
		let path = shown(file, host, host, cwd);
		let fence = fence(&target.quote);
		format!(
			"{question}\n\nAbout {} ({lines}):\n{fence}\n{}\n{fence}\n",
			path.display(),
			target.quote
		)
	}
}

/// Closes review `id`'s composer unsaved, the keys back on the rows.
fn cancel(app: &mut Tern, id: u64) {
	close(app, id);
	super::focus(app, id);
	app.render();
}

/// Unmounts block `id`'s composer.
fn close(app: &mut Tern, id: u64) {
	if let Some(diff) = surface_mut(app, id)
		&& diff.draft.take().is_some()
	{
		let root = diff.n.root;
		let host = super::child(&app.ui, root, "cmt");
		let _ = composer(&mut app.ui, host, None);
	}
}
