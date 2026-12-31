//! The Changes page's sheets on the phone ([`crate::view::phone_sheet`]):
//!
//! - [`confirm`]: a destructive action named with its exact scope ("Discard 4
//!   lines in graph.rs?"), Cancel leading the header and the red action under
//!   the consequence (git-changes-10: discarded lines can't come back, so there
//!   is no Undo).
//! - [`file`]: a long press on a working-tree row: the file's change (its side,
//!   status and stats over its first hunk, read off the UI thread beside the
//!   open file and filled in by [`sync_peek`]; its path, as before, where a
//!   remote host's older Tern reads no previews) over every file action — stage
//!   or unstage, Discard…, Stash, Ignore, Ignore all .ext, File history, Edit,
//!   Copy path and Delete… (git-changes-03).
//! - [`ai_stage`]: describe what to stage, then Stage matching
//!   (git-changes-13); the outcome lands as the list's banner with Undo.

use std::{path::Path, rc::Rc, sync::Arc};

use stencil_git::{
	model::{Change, DiffDoc, DiffRequest, RowKind, Scope},
	ops::Op,
	repo::OpenMode,
	repos::Place,
};
use stencil_i18n::tr;
use stencil_ui::{EventKind, NodeId, Tag, ui};

use super::files::{ListKind, Sheet};
use crate::view::{
	Tern,
	git::{self, Origin, dialog, editor, fmt, menus},
	phone_sheet::{self, Dismiss, Row, Spec},
	touch::{self, Haptic},
};

/// The most diff lines the file sheet's preview shows of its first hunk.
const PEEK_LINES: usize = 8;

/// The open file sheet's preview: where its first hunk goes once
/// `root`'s [`stencil_git::repo::RepoSession::peek`] read it.
pub(super) struct PeekHost {
	/// The repository read in.
	root:  Place,
	/// `.kp-peek` card inside the sheet.
	card:  NodeId,
	/// `"Unstaged · modified"` header text.
	head:  String,
	/// Line counts `(added, removed)`.
	stat:  Option<(u32, u32)>,
	/// The hunk (or why there is none) is in.
	shown: bool,
}

/// Asks `title` (the exact scope) with `body` (the consequence) before
/// `run` does it; `action` labels the red button.
pub fn confirm(
	app: &mut Tern,
	title: &str,
	body: &str,
	action: &str,
	run: impl Fn(&mut Tern) + 'static,
) {
	let (body, action) = (body.to_owned(), action.to_owned());
	let run = Rc::new(run);
	phone_sheet::open(
		app,
		Spec::new(title)
			.skins(super::super::PHONE_SKINS)
			.confirm()
			.class("kp-confirm"),
		move |app, parts| {
			let ui = &mut app.ui;
			ui!(retain ui, parts.page => <p class="kp-confirm-s">{body}</p>);
			let group = phone_sheet::group(ui, parts.foot, &action);
			let run = Rc::clone(&run);
			Row::new(action)
				.icon(tern_icons::Icon::Trash)
				.destructive()
				.tall()
				.on_click(move |doc| {
					let run = Rc::clone(&run);
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						touch::haptic(app, Haptic::Warning);
						run(app);
						app.render();
					});
				})
				.mount(ui, group);
		},
	);
}

/// Asks before discarding the unstaged changes of `paths` in `origin`'s
/// repository.
pub fn discard_files(app: &mut Tern, origin: &Origin, paths: &[String]) {
	let title = if let [one] = paths {
		tr!("git.changes_sheets.discard_changes_to_one", one = one)
	} else {
		tr!("git.changes_sheets.discard_changes_to_count", count = paths.len())
	};
	let mut body = tr!("git.changes_sheets.discard_files_warning").into_owned();
	if dialog::discard_is_final(app, origin) {
		body.push(' ');
		body.push_str(&tr!("git.dialog.no_undo"));
	}
	let (o, paths) = (origin.clone(), paths.to_vec());
	confirm(app, &title, &body, &tr!("git.changes_sheets.discard"), move |app| {
		git::run(app, &o, Op::Discard(paths.clone()))
	});
}

/// Asks before discarding the lines picked in git block `id`'s diff.
pub fn discard_rows(app: &mut Tern, id: u64) {
	let Some(open) = git::repo(app, id).and_then(|r| r.open.as_ref()) else {
		return;
	};
	let Some(doc) = open.doc.as_ref().map(Arc::downgrade) else {
		return;
	};
	let n = open.line_selection().len();
	if n == 0 {
		return;
	}
	let request = open.request.clone();
	let rows = open.rows.clone();
	let name = fmt::split_path(&request.path).1.to_owned();
	confirm(
		app,
		&tr!("git.changes_sheets.discard_count_in_name", count = n, name = &name),
		&tr!("git.changes_sheets.discard_lines_warning"),
		&tr!("git.changes_sheets.discard_count", count = n),
		move |app| {
			git::with_repo(app, id, |repo, notes| {
				// The confirmation is for these lines of this exact diff,
				// never a selection made while the sheet was open.
				if let Some(open) = &repo.open
					&& open.request == request
					&& open.rows == rows
					&& let (Some(current), Some(confirmed)) = (&open.doc, doc.upgrade())
					&& Arc::ptr_eq(current, &confirmed)
				{
					repo.apply_rows(stencil_git::repo::RowAction::Discard, notes);
				}
			});
		},
	);
}

/// The lowercase status shown in the peek header.
fn status(change: Change) -> std::borrow::Cow<'static, str> {
	match change {
		Change::Added => tr!("git.changes_sheets.added"),
		Change::Modified => tr!("git.changes_sheets.modified"),
		Change::Deleted => tr!("git.changes_sheets.deleted"),
		Change::Renamed => tr!("git.changes_sheets.renamed"),
		Change::Copied => tr!("git.changes_sheets.copied"),
		Change::TypeChanged => tr!("git.changes_sheets.typechange"),
		Change::Conflicted => tr!("git.changes_sheets.conflicted"),
		Change::Untracked => tr!("git.changes_sheets.untracked"),
	}
}

/// A working-tree file's sheet (a long press on its row of `kind` in
/// `sheet`).
pub fn file(app: &mut Tern, sheet: Sheet, kind: &ListKind, path: &str) {
	let Some(origin) = sheet.origin(app) else {
		return;
	};
	let staged = *kind == ListKind::Staged;
	let (change, stat, old_path) = sheet
		.repo(app)
		.and_then(|r| r.snap.working.files.iter().find(|f| f.path == path))
		.map_or((None, None, None), |w| {
			let (change, stat) = if staged {
				(w.staged, w.staged_stat)
			} else {
				(w.unstaged, w.unstaged_stat)
			};
			let old = w
				.old_path
				.clone()
				.filter(|_| matches!(change, Some(Change::Renamed | Change::Copied)));
			(change, stat, old)
		});
	let Some(scope) = kind.scope() else {
		return;
	};
	let request =
		DiffRequest { path: path.to_owned(), old_path, scope, whitespace: Default::default() };
	let can_edit = editor::can_edit(app, &origin, path);
	let (dir, name) = fmt::split_path(path);
	let sub = if dir.is_empty() {
		String::from("./")
	} else {
		dir.to_owned()
	};
	let (name, path) = (name.to_owned(), path.to_owned());
	let root = origin.root.clone();
	let spec = Spec::new(name.clone())
		.skins(super::super::PHONE_SKINS)
		.sub(sub)
		.large_only()
		.on_close(move |app: &mut Tern| {
			app.git.changes.peek = None;
			app.session.repos.with(&root, |repo, _| repo.close_peek());
		});
	phone_sheet::open(app, spec, move |app, parts| {
		let ui = &mut app.ui;
		let side = if staged {
			tr!("git.changes_sheets.staged")
		} else {
			tr!("git.changes_sheets.unstaged")
		};
		let what = change.map_or_else(|| tr!("git.changes_sheets.changed"), status);
		let head = format!("{side} · {what}");
		let card = ui.create(Tag::Div);
		ui.append(parts.page, card);
		patch_peek(ui, card, &head, stat, None);
		// Read once a sheet open before has closed (and dropped its preview).
		app.session
			.repos
			.with(&origin.root, |repo, _| repo.peek_file(request));
		let root = origin.root.clone();
		app.git.changes.peek = Some(PeekHost { root, card, head, stat, shown: false });
		sync_peek(app);
		let ui = &mut app.ui;
		let group = phone_sheet::group(ui, parts.page, &tr!("git.changes_sheets.file"));
		let run = |op: Op| {
			let o = origin.clone();
			move |doc: &mut stencil_ui::Document| {
				let (o, op) = (o.clone(), op.clone());
				crate::view::defer(doc, move |app| {
					phone_sheet::close(app);
					touch::haptic(app, Haptic::Light);
					git::run(app, &o, op);
					app.render();
				});
			}
		};
		if staged {
			Row::new(tr!("git.changes_sheets.unstage"))
				.icon(tern_icons::Icon::Minus)
				.on_click(run(Op::Unstage(vec![path.clone()])))
				.mount(ui, group);
		} else {
			let label = if change == Some(Change::Conflicted) {
				tr!("git.changes_sheets.mark_resolved")
			} else {
				tr!("git.changes_sheets.stage")
			};
			Row::new(label)
				.icon(tern_icons::Icon::Plus)
				.on_click(run(Op::Stage(vec![path.clone()])))
				.mount(ui, group);
		}
		Row::new(tr!("git.changes_sheets.stash"))
			.icon(tern_icons::Icon::Stash)
			.on_click(run(Op::StashFile(path.clone())))
			.mount(ui, group);
		let group = phone_sheet::group(ui, parts.page, &tr!("git.changes_sheets.more"));
		// Ignoring the file itself only takes while it is untracked.
		if change == Some(Change::Untracked) {
			Row::new(tr!("git.changes_sheets.ignore"))
				.icon(tern_icons::Icon::Eye)
				.on_click(run(Op::Ignore(path.clone())))
				.mount(ui, group);
		}
		if let Some(ext) = Path::new(&path).extension().and_then(|e| e.to_str()) {
			Row::new(tr!("git.changes_sheets.ignore_all_ext_files", ext = ext))
				.icon(tern_icons::Icon::Eye)
				.on_click(run(Op::Ignore(format!("*.{ext}"))))
				.mount(ui, group);
		}
		let (o, p) = (origin.clone(), path.clone());
		Row::new(tr!("git.changes_sheets.history"))
			.icon(tern_icons::Icon::History)
			.on_click(move |doc| {
				let (o, p) = (o.clone(), p.clone());
				crate::view::defer(doc, move |app| {
					phone_sheet::close(app);
					let request = DiffRequest {
						path:       p,
						old_path:   None,
						scope:      Scope::Unstaged,
						whitespace: Default::default(),
					};
					app.session
						.repos
						.with(&o.root, |repo, _| repo.open_file(request, OpenMode::History));
					app.render();
				});
			})
			.mount(ui, group);
		if can_edit {
			let (o, p) = (origin.clone(), path.clone());
			Row::new(tr!("git.changes_sheets.edit"))
				.icon(tern_icons::Icon::Pen)
				.on_click(move |doc| {
					let (o, p) = (o.clone(), p.clone());
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						editor::start(app, &o, &p);
					});
				})
				.mount(ui, group);
		}
		let abs = stencil_files::proto::join(&origin.root.root, path.as_bytes())
			.display()
			.to_string();
		Row::new(tr!("git.changes_sheets.copy_path"))
			.icon(tern_icons::Icon::Copy)
			.on_click(move |doc| {
				let abs = abs.clone();
				crate::view::defer(doc, move |app| {
					phone_sheet::close(app);
					menus::copy(app, &abs);
				});
			})
			.mount(ui, group);
		if !staged {
			let group = phone_sheet::group(ui, parts.page, &tr!("git.changes_sheets.delete"));
			let (o, p) = (origin.clone(), path.clone());
			Row::new(tr!("git.changes_sheets.discard_changes"))
				.icon(tern_icons::Icon::Revert)
				.destructive()
				.on_click(move |doc| {
					let (o, p) = (o.clone(), p.clone());
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						discard_files(app, &o, std::slice::from_ref(&p));
					});
				})
				.mount(ui, group);
			let (o, p, n) = (origin.clone(), path.clone(), name.clone());
			Row::new(tr!("git.changes_sheets.delete_ellipsis"))
				.icon(tern_icons::Icon::Trash)
				.destructive()
				.on_click(move |doc| {
					let (o, p, n) = (o.clone(), p.clone(), n.clone());
					crate::view::defer(doc, move |app| {
						phone_sheet::close(app);
						confirm(
							app,
							&tr!("git.changes_sheets.delete_n", n = &n),
							&tr!("git.changes_sheets.the_file_is_removed_from_disk"),
							&tr!("git.changes_sheets.delete"),
							move |app| git::run(app, &o, Op::DeleteFile(p.clone())),
						);
					});
				})
				.mount(ui, group);
		}
	});
}

/// Fills the open file sheet's preview with its first hunk once the read
/// [`file`] started lands (or names why there is none).
pub(in crate::view::git) fn sync_peek(app: &mut Tern) {
	let Some(p) = &app.git.changes.peek else {
		return;
	};
	if !app.ui.contains(p.card) {
		app.git.changes.peek = None;
		return;
	}
	if p.shown {
		return;
	}
	let (card, head, stat) = (p.card, p.head.clone(), p.stat);
	let Some(peek) = app.session.repos.get(&p.root).and_then(|r| r.peek.as_ref()) else {
		return;
	};
	let Some(shown) = peek_shown(peek) else {
		return;
	};
	patch_peek(&mut app.ui, card, &head, stat, Some(shown));
	if let Some(p) = &mut app.git.changes.peek {
		p.shown = true;
	}
}

/// Patches the file sheet's `.kp-peek` `card` with its kind header, stats
/// and preview state (`None` while the hunk is still being read).
fn patch_peek(
	doc: &mut stencil_ui::Document,
	card: NodeId,
	head: &str,
	stat: Option<(u32, u32)>,
	shown: Option<Shown>,
) {
	ui!(patch doc, card =>
		<div class="kp-peek">
		<div class="kp-peek-k">
			<span>{head}</span>
			if let Some((a, d)) = stat {
				<span class="kp-peek-st"><span class="a">{format!("+{a}")}</span><span class="d">{format!("−{d}")}</span></span>
			}
		</div>
		match shown {
			None => {
				<div class="kp-peek-h">
					<span class="kp-peek-m">{tr!("git.changes_sheets.reading_the_change")}</span>
				</div>
			},
			Some(Shown::Summary(path)) => {
				<span class="kp-peek-p">{path}</span>
			},
			Some(Shown::Why(why)) => {
				<div class="kp-peek-h">
					<span class="kp-peek-m">{why}</span>
				</div>
			},
			Some(Shown::Hunk(lines)) => {
				<div class="kp-peek-h">
					for (i, (tone, sign, text)) in lines.into_iter().enumerate(), key = i {
						<div class="kp-pl" class:add={tone == "add"} class:del={tone == "del"}
							class:hd={tone == "hd"} class:more={tone == "more"}>
							<span class="sg">{sign}</span>
							<span class="tx">{text}</span>
						</div>
					}
				</div>
			},
		}
		</div>
	);
}

/// What the file sheet's preview shows.
#[derive(Debug, PartialEq, Eq)]
enum Shown {
	/// The first hunk's lines ([`first_hunk`]).
	Hunk(Vec<(&'static str, &'static str, String)>),
	/// Why there is no text to show (a binary, a failed read).
	Why(String),
	/// The engine reads no previews (a remote host's older Tern): the
	/// change's path, as before previews, with no error.
	Summary(String),
}

/// What `peek` shows once it settled (`None` while it is read).
fn peek_shown(peek: &stencil_git::repo::Peek) -> Option<Shown> {
	if peek.unsupported {
		return Some(Shown::Summary(peek.request.path.clone()));
	}
	Some(match (&peek.doc, &peek.error) {
		(Some(doc), _) => first_hunk(doc).map_or_else(Shown::Why, Shown::Hunk),
		(None, Some(error)) => Shown::Why(error.clone()),
		(None, None) => return None,
	})
}

/// The lines of `doc`'s first hunk as the preview shows them (a tone class
/// or "", a sign and the text): its `@@` header, then up to [`PEEK_LINES`]
/// lines and a count of the rest; `Err` says why there is no text to show.
fn first_hunk(doc: &DiffDoc) -> Result<Vec<(&'static str, &'static str, String)>, String> {
	if doc.binary || doc.assets.is_some() {
		return Err(tr!("git.changes_sheets.no_text_preview_for_this_file").into_owned());
	}
	let Some(hunk) = doc.hunks.first() else {
		return Err(tr!("git.changes_sheets.no_line_changes").into_owned());
	};
	let end = doc.hunks.get(1).map_or(doc.rows.len(), |h| h.row);
	let mut body = Vec::new();
	for row in doc.rows.get(hunk.row + 1..end).unwrap_or_default() {
		let text = |line: &Option<stencil_git::model::Line>| {
			line.as_ref().map_or_else(String::new, |l| l.text.clone())
		};
		match row.kind {
			RowKind::Context => body.push(("", " ", text(&row.new))),
			RowKind::Changed => {
				body.push(("del", "−", text(&row.old)));
				body.push(("add", "+", text(&row.new)));
			},
			RowKind::Added => body.push(("add", "+", text(&row.new))),
			RowKind::Deleted => body.push(("del", "−", text(&row.old))),
			RowKind::Hunk => {},
		}
	}
	let rest = body.len().saturating_sub(PEEK_LINES);
	body.truncate(PEEK_LINES);
	let mut lines = Vec::with_capacity(body.len() + 2);
	lines.push(("hd", "", hunk.header.clone()));
	lines.extend(body);
	if rest > 0 {
		lines.push((
			"more",
			"",
			tr!("git.changes_sheets.count_plural_one_more_line_other", count = rest),
		));
	}
	Ok(lines)
}

/// Stage with AI: describe what to stage, then Stage matching; nothing is
/// committed.
pub fn ai_stage(app: &mut Tern, sheet: Sheet) {
	let Some(root) = sheet.root(app) else {
		return;
	};
	let n = sheet
		.repo(app)
		.map_or_default(|r| r.snap.working.unstaged().count());
	let spec = Spec::new(tr!("git.changes_sheets.stage_with_ai"))
		.skins(super::super::PHONE_SKINS)
		.sub(tr!("git.changes_sheets.count_plural_one_unstaged_file_other", count = n))
		.dismiss(Dismiss::Cancel)
		.large_only()
		.class("kp-ai");
	phone_sheet::open(app, spec, move |app, parts| {
		let ui = &mut app.ui;
		let mut field = NodeId::default();
		ui!(retain ui, parts.page =>
			<div class="kp-ai-f">
				<textarea ref={&mut field} class="kp-ai-in" rows="3"
					placeholder={tr!("git.changes_sheets.describe_what_to_stage_the_readme")}
					aria-label={tr!("git.changes_sheets.what_to_stage")} spellcheck="true"/>
				<p class="kp-ai-s">{tr!("git.changes_sheets.each_hunk_and_new_file_is")}</p>
			</div>
		);
		let go = move |doc: &mut stencil_ui::Document| {
			let text = doc.input_value(field).trim().to_owned();
			if text.is_empty() {
				return;
			}
			let root = root.clone();
			crate::view::defer(doc, move |app| {
				phone_sheet::close(app);
				app.session.repos.ai_stage(&root, &text);
				app.render();
			});
		};
		phone_sheet::primary(ui, parts.foot, &tr!("git.changes_sheets.stage_matching"), go.clone());
		ui.on(field, EventKind::KeyDown, move |doc, ev| {
			if ev.key == Some(stencil_ui::Key::Enter) && !ev.mods.shift {
				ev.prevent();
				go(doc);
			}
		});
		ui.focus(field);
	});
}

#[cfg(test)]
mod tests {
	use stencil_git::model::{DiffRow, Hunk, Line};

	use super::*;

	/// A line numbered `no` saying `text`.
	fn line(no: u32, text: &str) -> Line {
		Line { no, text: text.to_owned(), mark: None, marks: Vec::new(), raw: None }
	}

	/// A diff of `rows` whose hunks start at `starts`.
	fn doc(rows: Vec<DiffRow>, starts: &[usize]) -> DiffDoc {
		let hunks = starts
			.iter()
			.map(|&row| Hunk {
				row,
				header: format!("@@ row {row} @@"),
				old_start: 1,
				old_lines: 1,
				new_start: 1,
				new_lines: 1,
			})
			.collect();
		DiffDoc {
			request: DiffRequest {
				path:       String::from("a.rs"),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			old_label: String::new(),
			new_label: String::new(),
			rows,
			hunks,
			binary: false,
			adds: 0,
			dels: 0,
			patchable: true,
			assets: None,
			mode_change: None,
			submodule: None,
		}
	}

	#[test]
	fn the_peek_shows_the_first_hunk_capped_with_the_rest_counted() {
		let row = |kind, old, new| DiffRow { kind, old, new };
		let mut rows = vec![
			row(RowKind::Hunk, None, None),
			row(RowKind::Context, Some(line(1, "a")), Some(line(1, "a"))),
			row(RowKind::Changed, Some(line(2, "b")), Some(line(2, "B"))),
			row(RowKind::Deleted, Some(line(3, "c")), None),
		];
		rows.extend((0..7).map(|i| row(RowKind::Added, None, Some(line(4 + i, "new")))));
		rows.push(row(RowKind::Hunk, None, None));
		rows.push(row(RowKind::Added, None, Some(line(40, "second hunk"))));
		let lines = first_hunk(&doc(rows, &[0, 11])).expect("lines");
		let shown: Vec<(&str, &str, &str)> =
			lines.iter().map(|(t, s, x)| (*t, *s, x.as_str())).collect();
		assert_eq!(&shown[..5], [
			("hd", "", "@@ row 0 @@"),
			("", " ", "a"),
			("del", "−", "b"),
			("add", "+", "B"),
			("del", "−", "c"),
		]);
		assert_eq!(shown.len(), 1 + PEEK_LINES + 1);
		assert_eq!(shown.last(), Some(&("more", "", "3 more lines in this hunk")));
		assert!(first_hunk(&doc(Vec::new(), &[])).is_err());
	}

	#[test]
	fn an_engine_without_previews_shows_the_summary_and_only_failures_say_why() {
		let mut peek = stencil_git::repo::Peek {
			request:     doc(Vec::new(), &[]).request,
			doc:         None,
			error:       None,
			unsupported: false,
		};
		assert_eq!(peek_shown(&peek), None, "still reading");
		peek.unsupported = true;
		assert_eq!(peek_shown(&peek), Some(Shown::Summary(String::from("a.rs"))));
		peek.unsupported = false;
		peek.error = Some(String::from("bad object"));
		assert_eq!(peek_shown(&peek), Some(Shown::Why(String::from("bad object"))));
	}
}
