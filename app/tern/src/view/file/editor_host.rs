//! The file views' host policy and action dispatch (`EditorPolicy` /
//! `EditorAction` / `FileHandle` for file blocks).

use std::{cell::RefCell, ops::Range, path::PathBuf, rc::Rc, sync::Arc};

use stencil_editor::{
	EditorAction, EditorData, EditorPolicy, FileView, VideoFocus, VideoHandle, VideoView,
	markdown::{MarkdownEditor, is_image},
};

use super::*;
use crate::view::{keymap, keys};

/// Shared mutable slot for a block's open [`Document`], lent synchronously to
/// `FileHandle` and any child `CodeHandle` / `MarkdownHandle` it mounts.
#[derive(Default)]
pub(in crate::view) struct SharedEditorSource(pub(super) RefCell<Option<Rc<RefCell<Document>>>>);

impl EditorData for SharedEditorSource {
	fn with_doc(&self, f: &mut dyn FnMut(Option<&mut Document>)) -> bool {
		let Ok(slot) = self.0.try_borrow() else {
			return false;
		};
		let Some(doc) = slot.as_ref() else {
			f(None);
			return true;
		};
		let Ok(mut doc) = doc.try_borrow_mut() else {
			return false;
		};
		f(Some(&mut doc));
		true
	}
}

/// Synced base directory on a file view's root for [`EditorPolicy::link_path`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FileLinkBase(pub(super) Option<PathBuf>);

/// Whether a file view shows a file of this machine, whose files it can link
/// to; on its root for [`EditorPolicy::pick_image`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileHere(pub(super) bool);

/// Whether a file view shows a note on another host, which can link to no image
/// on this machine; on its root for [`EditorPolicy::take_files`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RemoteNote(pub(super) bool);

/// Temporarily holds a pasted image on the file view's root across
/// `handle_input(InputEvent::Paste)` so [`EditorPolicy::paste_image`] can claim
/// it synchronously and defer disk save + insertion.
pub(super) struct PendingPastedImage(pub(super) stencil_window::Image);

/// Attaches the code policy and both action dispatchers to this editor.
pub(super) fn wire(doc: &mut stencil_ui::Document, root: NodeId, id: u64) {
	super::code_host::wire(doc, root, id, 0);
	doc.on_action::<EditorAction>(root, move |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| {
			if file_handle(app, id) == Some(FileHandle::from_root(root)) {
				dispatch(app, id, action);
			}
		});
		true
	});
}

/// Returns the [`EditorPolicy`] provided at file block `id`'s view root.
pub(in crate::view) fn policy(app: &Tern, id: u64) -> EditorPolicy {
	let waker = waker(app);
	let mut policy = EditorPolicy {
		views_diagrams: true,
		opens_disassembler: true,
		adds_languages: cfg!(native),
		// A note is no file an agent could open.
		comments: app
			.session
			.pane(id)
			.and_then(Pane::file)
			.is_some_and(|b| !b.is_note()),
		save_keys: |doc, kind, mode| {
			if !can_save(kind, mode) {
				return Vec::new();
			}
			let save = keymap::Action::Run(crate::view::commands::Command::Save);
			keymap::current()
				.keys(&save)
				.find(|chords| {
					keys::binding_wins(doc, mode, chords, &save)
						&& !chords.iter().any(|key| {
							stencil_editor::data::reserves_key(kind, mode, &keys::binding_press(key))
						})
				})
				.map_or_default(keymap::caps)
		},
		location_keys: |doc, mode| {
			command_keys(doc, mode, crate::view::commands::Command::FocusAddress)
		},
		history_keys: |doc, mode, forward| {
			let command = if forward {
				crate::view::commands::Command::NavigateForward
			} else {
				crate::view::commands::Command::NavigateBack
			};
			command_keys(doc, mode, command)
		},
		markdown_chord: keys::markdown_chord,
		markdown_keys: |doc, chord| markdown_keys(doc, chord, false),
		waker: Some(Rc::new(move |_, _| waker.clone())),
		open_value_editor: Some(Rc::new(move |doc, _, value| {
			crate::view::defer(doc, move |app| {
				crate::view::draft::open_value(app, id, value);
			});
			true
		})),
		history: Some(Rc::new(move |doc, _, forward| {
			crate::view::defer(doc, move |app| {
				history(app, id, forward);
			});
			true
		})),
		video_focus: Some(VideoFocus {
			large:  false,
			toggle: Rc::new(move |doc, _| {
				crate::view::defer(doc, move |app| full_screen(app, id));
				true
			}),
		}),
		paste_image: Some(Rc::new(move |doc, root| {
			// The callback comes from the nested Markdown editor, while
			// the clipboard payload belongs to its enclosing file view.
			let owner = doc
				.inclusive_ancestors(root)
				.find(|&node| doc.state::<PendingPastedImage>(node).is_some());
			let Some(PendingPastedImage(image)) = owner.and_then(|n| doc.take_state(n)) else {
				return false;
			};
			crate::view::defer(doc, move |app| {
				paste_image_with(app, id, image);
			});
			true
		})),
		pick_image: Some(Rc::new(move |doc, root| {
			// Only a desktop's dialog names files to link to: a browser tab and
			// Android give their bytes, iOS copies that go again. A file on
			// another host links to what is there, by a path the user types.
			let here = doc.context::<FileHere>(root).is_some_and(|here| here.0);
			if !cfg!(desktop) || !here {
				return false;
			}
			crate::view::defer(doc, move |app| pick_images(app, id));
			true
		})),
		take_files: Some(Rc::new(|doc, root, files| {
			let remote_note = doc
				.context::<RemoteNote>(root)
				.is_some_and(|remote| remote.0);
			let refused = remote_note && files.iter().any(|path| is_image(path));
			if refused {
				images_refused(doc);
			}
			!refused
		})),
		link_path: Some(Rc::new(|doc, root, path| {
			let base = doc.context::<FileLinkBase>(root)?;
			let dir = base.0.as_deref()?;
			relative_link(dir, path)
		})),
		wiki_links: true,
		..EditorPolicy::default()
	};
	refresh_keys(app, &mut policy);
	policy
}

/// The first shortcut that runs `command` in a file view showing `mode`,
/// spelled for a tooltip; empty when unbound or taken there.
fn command_keys(doc: &UiDocument, mode: Mode, command: crate::view::commands::Command) -> String {
	let action = keymap::Action::Run(command);
	keymap::current()
		.keys(&action)
		.find(|chords| keys::binding_wins(doc, mode, chords, &action))
		.map_or_default(|chords| keymap::label(&keymap::caps(chords)))
}

/// Resolve the data views' shortcuts in their row context, not the
/// previously focused pane.
pub(in crate::view) fn refresh_keys(app: &Tern, policy: &mut EditorPolicy) {
	policy.mode_keys = mode_keys();
	policy.data_keys =
		stencil_editor::data::KeyClaims::resolve(|mode, press| keys::data_keeps(app, mode, press));
}

/// A block menu opens in the editor whose key context dispatch will use.
pub(in crate::view) fn markdown_keys(
	doc: &UiDocument,
	chord: stencil_editor::markdown::keys::Chord,
	draft: bool,
) -> String {
	let action = keymap::Action::Markdown(chord);
	keymap::current()
		.keys(&action)
		.find(|binding| {
			(!draft || matches!(*binding, [key] if key.tapped().is_none()))
				&& keys::binding_wins(doc, Mode::Rendered, binding, &action)
		})
		.map_or_default(|binding| keymap::label(&keymap::caps(binding)))
}

/// Opens file block `id`'s video large in the lightbox, going on from where
/// it is and pausing it here (the player's full-screen button and `f`).
fn full_screen(app: &mut Tern, id: u64) {
	let Some(root) = file_handle(app, id)
		.and_then(|f| f.view(&app.ui))
		.and_then(FileView::video_root)
	else {
		return;
	};
	let video = VideoHandle::from_root(root);
	let Some(from) = video.get(&app.ui).and_then(VideoView::handoff) else {
		return;
	};
	let name = if id == crate::view::quicklook::BLOCK {
		crate::view::quicklook::file(app).map(|f| f.name().to_owned())
	} else {
		app.session
			.pane(id)
			.and_then(Pane::file)
			.map(|b| b.file.name().to_owned())
	};
	video.with(&mut app.ui, |_, v| v.pause());
	crate::view::lightbox::open_video(app, from, name.unwrap_or_default(), video);
}

/// Dispatches one [`EditorAction`] emitted from file block `id`'s view.
pub(in crate::view) fn dispatch(app: &mut Tern, id: u64, action: EditorAction) {
	match action {
		EditorAction::Save(req) => save(app, id, req),
		EditorAction::Mode(m) => mode(app, id, m),
		EditorAction::File(what) => self::action(app, id, what),
		EditorAction::Edited(tx) => super::code_host::edited(app, id, &tx),
		EditorAction::SelectionChanged => super::code_host::selection_changed(app, id),
		EditorAction::SelectionSynced => super::code_host::selection_synced(app, id),
		EditorAction::Open { target, mods } => super::code_host::open(app, id, &target, mods),
		EditorAction::OpenWiki { target, beside } => super::wiki::open(app, id, &target, beside),
		EditorAction::WikiNotes => super::wiki::notes(app, id),
		EditorAction::Comment => super::comments::write(app, id),
		EditorAction::OpenComment(comment) => super::comments::edit(app, id, comment),
		EditorAction::Menu { x, y, at } => menu(app, id, x, y, &at),
		EditorAction::Feel(f) => super::code_host::feel(app, f),
		EditorAction::Undoable(what) => super::code_host::undoable(app, id, 0, what),
		EditorAction::CopyText(text) => super::actions::copy_text(app, &text),
		EditorAction::CopyImage(data) => copy_image(app, id, data),
		EditorAction::Asset(path) => asset(app, id, &path),
		EditorAction::ViewDiagram(source) => view_diagram(app, id, &source),
		EditorAction::AddLanguage => add_language(app, id),
		EditorAction::Record(record) => self::record(app, id, record),
		EditorAction::Crumb { at, node } => crumb(app, id, at, node),
		EditorAction::Activate => activate(app, id),
		EditorAction::FocusLeft => focus_left(app, id),
		EditorAction::RequestPaste => request_paste(app, id),
		EditorAction::OpenAttachment { name, bytes } => open_attachment(app, id, &name, bytes),
		EditorAction::RunScript { script, command, cwd } => {
			run_script(app, id, &script, &command, &cwd)
		},
		EditorAction::RunCommand { command, cwd } => run_command(app, id, &command, &cwd),
		EditorAction::OpenBeside { path, key } => open_beside(app, id, &path, &key),
		EditorAction::OpenUrl(url) => open_url(app, &url),
		EditorAction::CheckPath(rel) => check_path(app, id, &rel),
		EditorAction::ActionTags(repo) => action_tags(app, id, &repo),
		EditorAction::GitOp(op) => git_op(app, id, op),
	}
}

/// Opens the Custom Syntax Highlighting guide in the browser.
pub(in crate::view) fn add_language(app: &mut Tern, _id: u64) {
	app.system
		.open_url(crate::view::commands::SYNTAXES_GUIDE_URL);
}

/// Saves file block `id` (or asks for a path on Save As).
pub(in crate::view) fn save(app: &mut Tern, id: u64, req: SaveRequest) {
	let Some(block) = app.session.pane(id).and_then(Pane::file) else {
		return;
	};
	let Some(doc) = app.files.doc_of_block(id).map(|d| d.id) else {
		return;
	};
	if req.ask
		|| req.as_path.is_none()
			&& app
				.files
				.doc_mut(doc)
				.is_some_and(|d| d.new_file && d.file.path.is_empty())
	{
		if crate::session::hosts::on_this_machine(block.file.host) {
			let dialog = SaveDialog {
				title:       Some(
					stencil_i18n::tr!("files_carly.file_editor_host.save_as").into_owned(),
				),
				message:     None,
				button:      Some(stencil_i18n::tr!("files_carly.file_editor_host.save").into_owned()),
				directory:   Some(if block.is_note() {
					crate::session::home_dir()
				} else {
					block.file.dir()
				}),
				name:        Some(if block.is_note() {
					note_file_name(block.name())
				} else {
					block.file.name().to_owned()
				}),
				filters:     Vec::new(),
				show_hidden: false,
			};
			app.files.asking.push(id);
			app.system
				.save_dialog_then(dialog, move |app: &mut Tern, result| {
					answer(app, Ask::SaveAs(id), &result);
				});
		} else if let Some(handle) = file_handle(app, id) {
			// No native dialog browses another host: the location
			// field takes the new path.
			handle.with_view(&mut app.ui, |ui, view| view.focus_location(ui));
		}
		return;
	}
	let now = app.ui.now;
	let over = app.files.doc_mut(doc).and_then(|d| {
		d.saving = Some(now);
		d.savers.push_back(None);
		d.save_failed = None;
		if d.file.is_note() {
			match &req.as_path {
				Some(to) => d.save_as_sent(to.clone()),
				// The user saves the note instead of trying that one again.
				None if !d.save_as.pending() => d.save_as = SaveAs::Idle,
				None => {},
			}
		}
		d.over.take()
	});
	app.files.client.save(doc, req.as_path, over);
}

/// Switches file block `id` to `mode` (or opens its table on desktop/phone).
pub(in crate::view) fn mode(app: &mut Tern, id: u64, mode: Mode) {
	if mode == Mode::Table {
		if crate::view::phone::on(app)
			&& !app
				.session
				.pane(id)
				.and_then(Pane::file)
				.is_some_and(|b| stencil_db::format::JSONL.names(&b.file.path))
		{
			record::table_mode(app, id);
		} else {
			show_table(app, id);
		}
		return;
	}
	if mode == Mode::Rendered && opening::toggles_page(app, id) {
		opening::show_page(app, id);
		return;
	}
	bind::choose_mode(app, id, false);
	app.session.set_file_mode(id, mode);
	app.render();
}

/// The outline and forms edit the text in place, so Save applies there too.
pub(in crate::view) const fn can_save(kind: Kind, mode: Mode) -> bool {
	mode.is_text()
		|| (kind.is_text()
			&& matches!(mode, Mode::Outline | Mode::Form | Mode::Packages | Mode::Rules))
}

/// Mode toggle shortcut shown in tooltips.
pub(in crate::view) fn mode_keys() -> String {
	crate::view::keymap::shown_label(&crate::view::keymap::Action::Run(
		crate::view::commands::Command::ToggleSource,
	))
}

/// Runs file action `what` on file block `id`.
pub(in crate::view) fn action(app: &mut Tern, id: u64, what: FileAction) {
	super::actions::action(app, id, what);
}

/// Returns the window's background worker waker for file views.
pub(in crate::view) fn waker(app: &Tern) -> stencil_thread::Wake {
	app.service_wake(Capability::Files)
}

/// Resolves and fetches asset `path` for file block `id`.
pub(in crate::view) fn asset(app: &mut Tern, id: u64, path: &str) {
	// A web image downloads, whichever host the file is on.
	if web::is_web(path) {
		web::start(app, id, path);
		return;
	}
	// A `data:` URI carries its bytes.
	if stencil_encoding::data_url::strip_scheme(path).is_some() {
		let bytes = stencil_encoding::data_url::DataUrl::parse_with_legacy_base64(path)
			.ok_or_else(|| String::from("a data: URI without a payload"))
			.and_then(|data| data.decode().map_err(|error| error.to_string()))
			.map(|bytes| Arc::from(bytes.as_ref()));
		answer_asset(app, id, path, bytes);
		return;
	}
	let quick;
	let base = if id == crate::view::quicklook::BLOCK {
		quick = crate::view::quicklook::file(app);
		quick.as_ref()
	} else {
		app.session.pane(id).and_then(Pane::file).map(|b| &b.file)
	};
	let Some(base) = base else { return };
	let file = FileRef { host: base.host, path: asset_path(base, path) };
	fetch_asset(app, id, &file, path);
}

/// Opens mermaid diagram `source` in the lightbox.
pub(in crate::view) fn view_diagram(app: &mut Tern, _id: u64, source: &str) {
	crate::view::lightbox::open_diagram(app, source);
}

/// Saves pasted `image` beside file block `id` and inserts its Markdown image
/// link; a note's image goes to its hub first ([`save_with_note`]).
pub(super) fn paste_image_with(app: &mut Tern, id: u64, image: stencil_window::Image) -> bool {
	#[cfg(native)]
	{
		if let Some(note) = shown_note(app, id) {
			save_with_note(app, id, note, image);
			return true;
		}
		let Some(name) = save_pasted(app, id, &image) else {
			stencil_kit::toast(
				&mut app.ui,
				&stencil_i18n::tr!("files_carly.file_editor_host.the_pasted_image_can_t_be_saved_here"),
				"",
			);
			return false;
		};
		insert_image(app, id, &name);
		true
	}
	#[cfg(wasm)]
	{
		let _ = (app, id, image);
		false
	}
}

/// Inserts an image linking to `name` over the selection of file block `id`'s
/// Markdown view; whether it went in.
#[cfg(native)]
fn insert_image(app: &mut Tern, id: u64, name: &str) -> bool {
	insert_with(app, id, |ui, md, doc| md.insert_image(ui, doc, name))
}

/// Where an image pasted now into file block `id`'s Markdown view goes, and
/// the text selected there. `None` without such a view.
#[cfg(native)]
pub(super) fn paste_place(app: &mut Tern, id: u64) -> Option<(Spot, String)> {
	with_markdown(app, id, |ui, md, doc| {
		let range = md.paste_range(ui, doc);
		let over = doc.text.text(range.clone()).into_owned();
		(doc.hold(range), over)
	})
}

/// Inserts an image linking to `name` over bytes `at` of the text of file
/// block `id`'s Markdown view, leaving the caret where the user took it since
/// the paste. Whether it went in.
pub(super) fn insert_note_image(app: &mut Tern, id: u64, name: &str, at: Range<usize>) -> bool {
	insert_with(app, id, |ui, md, doc| md.insert_image_at(ui, doc, name, at))
}

/// Says a note on another host can link to no image on this machine.
fn images_refused(doc: &mut UiDocument) {
	stencil_kit::toast_level(
		doc,
		stencil_kit::ToastLevel::Error,
		&stencil_i18n::tr!("files_carly.file_editor_host.images_here_can_t_show_in_a_note_there"),
		"",
	);
}

/// Asks which images on this machine to link in file block `id`
/// ([`link_picked`]).
fn pick_images(app: &mut Tern, id: u64) {
	let Some(doc) = app.files.doc_of_block(id).map(|d| d.id) else {
		return;
	};
	app.system.open_dialog_then(
		crate::view::canvas::image_dialog(),
		move |app: &mut Tern, result| {
			if let DialogResult::Open { files, .. } = result
				&& !files.is_empty()
			{
				link_picked(app, id, doc, &files);
			}
		},
	);
}

/// Links the picked `files` at the caret of file block `id`,
/// if it still shows document `doc` rendered. Else an error message says they
/// did not go in, unless the block closed: then there is nowhere to miss them.
fn link_picked(app: &mut Tern, id: u64, doc: u64, files: &[PathBuf]) {
	if app.session.pane(id).is_none() {
		return;
	}
	let shown = app.files.doc_of_block(id).is_some_and(|d| d.id == doc) && rendered(app, id);
	let linked =
		shown && insert_with(app, id, |ui, md, doc| md.insert_files_at_caret(ui, doc, files));
	if !linked {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Error,
			&stencil_i18n::tr!("stage.lightbox.image_failed"),
			"",
		);
	}
}

/// Runs `f` on file block `id`'s Markdown view and document; `None` without
/// them.
fn with_markdown<R>(
	app: &mut Tern,
	id: u64,
	f: impl FnOnce(&mut UiDocument, &mut MarkdownEditor, &mut Document) -> R,
) -> Option<R> {
	file_handle(app, id)?
		.with(&mut app.ui, |ui, view, doc| {
			let doc = doc?;
			let md = view.markdown()?;
			md.with_view(ui, |ui, md| f(ui, md, doc))
		})
		.flatten()
}

/// Runs `insert` on file block `id`'s Markdown view and forwards the changes
/// it made; whether it made any.
fn insert_with(
	app: &mut Tern,
	id: u64,
	insert: impl FnOnce(&mut UiDocument, &mut MarkdownEditor, &mut Document) -> Vec<Transaction>,
) -> bool {
	let txs = with_markdown(app, id, insert).unwrap_or_default();
	for tx in &txs {
		super::code_host::edited(app, id, tx);
	}
	if !txs.is_empty() {
		super::code_host::selection_synced(app, id);
	}
	!txs.is_empty()
}

/// Opens the phone record sheet for row `record` of file block `id`.
pub(in crate::view) fn record(app: &mut Tern, id: u64, record: usize) {
	record::open(app, id, record);
}

/// Opens the breadcrumb menu for `at` / `crumb` on file block `id`.
pub(in crate::view) fn crumb(app: &mut Tern, id: u64, at: Crumb, crumb: NodeId) {
	crate::view::crumbs::open(app, id, at, crumb);
}

/// Steps backward or forward through file block `id`'s shown file history.
pub(in crate::view) fn history(app: &mut Tern, id: u64, forward: bool) -> bool {
	let from = super::nav::spot_of(app, id, None);
	let went = app.session.file_history(id, forward);
	if went {
		// The keys go on from the file the button shows.
		if let Some(block) = app.session.pane(id).and_then(Pane::file) {
			app.files.jumps.seek(from, forward, &block.file);
		}
		app.render();
	}
	went
}

/// Auto-save on focus change: focus went somewhere outside block `id`.
pub(in crate::view) fn focus_left(app: &mut Tern, id: u64) {
	phone::keyboard_moved(app);
	if app.session.settings.files.auto_save != AutoSave::OnFocusChange
		|| file_handle(app, id)
			.and_then(|h| h.view(&app.ui))
			.is_some_and(|v| v.contains_focus(&app.ui))
	{
		return;
	}
	if let Some(doc) = app.files.doc_of_block(id).map(|d| d.id) {
		auto_save(app, doc);
	}
}

/// Updates phone keyboard state after file block `id` activates.
pub(in crate::view) fn activate(app: &mut Tern, _id: u64) {
	phone::keyboard_moved(app);
}

/// Copies `data` onto the system clipboard.
pub(in crate::view) fn copy_image(app: &mut Tern, _id: u64, data: stencil_window::ClipboardData) {
	app.system.set_clipboard(data);
}

fn run_script(app: &mut Tern, id: u64, script: &str, command: &str, cwd: &Path) {
	super::data::run_script(app, id, script, command, cwd);
}

fn run_command(app: &mut Tern, id: u64, command: &str, cwd: &Path) {
	super::data::run_command(app, id, command, cwd);
}

fn open_beside(app: &mut Tern, id: u64, path: &Path, key: &[String]) {
	super::data::open_beside(app, id, path, key);
}

fn check_path(app: &mut Tern, id: u64, rel: &str) {
	super::gitfiles::check_path(app, id, rel);
}

fn action_tags(app: &mut Tern, id: u64, repo: &str) {
	super::gitfiles::action_tags(app, id, repo);
}

fn git_op(app: &mut Tern, id: u64, op: stencil_editor::GitOp) {
	super::gitfiles::git_op(app, id, op);
}

fn open_url(app: &mut Tern, url: &str) {
	let focus = app.session.focus_id().unwrap_or_default();
	if !crate::view::github::route(app, focus, url) {
		app.system.open_url(url.to_owned());
	}
}

fn request_paste(app: &mut Tern, _id: u64) {
	// The window reads the clipboard and pastes into the focused view.
	app.input.paste = Some(crate::view::Paste::Text);
}

fn open_attachment(app: &mut Tern, id: u64, name: &str, bytes: Arc<[u8]>) {
	#[cfg(native)]
	{
		let safe_name = Path::new(name)
			.file_name()
			.and_then(|n| n.to_str())
			.filter(|n| !n.is_empty() && *n != "." && *n != "..")
			.unwrap_or("attachment");
		match LocalCopy::write(id, std::ffi::OsStr::new(safe_name), &bytes) {
			Ok(copy) => {
				let path = copy.path().to_path_buf();
				let resolved = paths::resolve(app, &FileRef::local(path.clone()));
				let page_url = paths::page_url(&FileRef::local(resolved.clone()));
				let from_archive = app
					.session
					.pane(id)
					.and_then(Pane::file)
					.is_some_and(|file| file.mode == Mode::Archive);
				let tabs = app.session.tabs.len();
				let opened =
					open_from(app, Open::new(FileRef::local(path), Where::Tab), plugins::Origin::Link);
				app.files.attachments.push(AttachmentCopy {
					copy,
					resolved,
					page_url,
					pane: opened.block(),
				});
				if from_archive
					&& app.session.tabs.len() > tabs
					&& let Some(at) = opened.block().and_then(|block| app.session.tab_of(block))
				{
					app.session.tabs[at].return_focus = Some(id);
				}
			},
			Err(error) => {
				tracing::warn!(id, name, %error, "cannot write document attachment");
			},
		}
	}
	#[cfg(wasm)]
	{
		let _ = (app, id, name, bytes);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::settings::{Binding, Settings};

	fn window(dir: &Path, settings: Settings) -> Tern {
		let mut app = Tern::new(crate::session::Session::new(settings, dir.to_path_buf(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		keys::apply(&mut app);
		app
	}

	#[cfg(native)]
	#[test]
	fn closing_an_archive_entry_returns_to_its_opener_only_when_active() {
		use crate::view::guard::{Closing, Target, close};

		let dir = tempfile::tempdir().unwrap();
		let mut app = window(dir.path(), Settings::default());
		let archive = super::super::open(
			&mut app,
			Open::new(FileRef::local(dir.path().join("review.zip")), Where::Tab),
		)
		.unwrap();
		let archive_tab = app.session.tab().unwrap().id;
		app.session.new_tab();
		let neighbor = app.session.focus_id().unwrap();
		app.session.focus(archive);
		let open_entry = |app: &mut Tern| {
			open_attachment(app, archive, "entry.txt", Arc::from(&b"entry contents"[..]));
			let pane = app.session.focus_id().unwrap();
			let tab = app.session.tab().unwrap().id;
			assert_ne!(tab, archive_tab);
			assert_eq!(app.session.pane(pane).unwrap().file().unwrap().file.name(), "entry.txt");
			tab
		};

		open_entry(&mut app);
		let entry = app.session.focus_id().unwrap();
		let entry_path = app
			.files
			.attachments
			.last()
			.unwrap()
			.copy
			.path()
			.to_path_buf();
		assert!(entry_path.exists(), "extracted archive entry exists on disk");
		// Closing an unrelated file pane must NOT unlink an open archive entry.
		let other = super::super::open(
			&mut app,
			Open::new(FileRef::local(dir.path().join("other.txt")), Where::Tab),
		)
		.unwrap();
		app.render();
		assert_eq!(close(&mut app, Target::Pane(other)), Closing::Closed);
		app.render();
		assert!(entry_path.exists(), "open archive entry survives an unrelated close");

		app.session.focus(entry);
		assert_eq!(close(&mut app, Target::Pane(entry)), Closing::Closed);
		app.render();
		assert!(!entry_path.exists(), "archive entry is unlinked once its consumer closes");

		// Specialized viewer replacement (e.g. a notebook replacing the file
		// block, leaving no File `Doc`) keeps the extracted copy alive across
		// unrelated closes and unlinks it once the specialized pane closes.
		app.session.focus(archive);
		open_attachment(
			&mut app,
			archive,
			"analysis.ipynb",
			Arc::from(&br#"{"cells":[],"metadata":{},"nbformat":4,"nbformat_minor":5}"#[..]),
		);
		let nb_pane = app.session.focus_id().unwrap();
		let nb_path = app
			.files
			.attachments
			.last()
			.unwrap()
			.copy
			.path()
			.to_path_buf();
		app.session.bind_file_body(
			nb_pane,
			crate::session::Body::Notebook(Box::new(crate::session::notebook::NotebookBlock::new(
				nb_path.clone(),
			))),
		);
		app.render();
		assert!(nb_path.exists(), "specialized notebook attachment survives doc removal");
		let unrelated = super::super::open(
			&mut app,
			Open::new(FileRef::local(dir.path().join("unrelated.txt")), Where::Tab),
		)
		.unwrap();
		app.render();
		assert_eq!(close(&mut app, Target::Pane(unrelated)), Closing::Closed);
		app.render();
		assert!(nb_path.exists(), "specialized notebook attachment survives unrelated close");
		app.session.focus(nb_pane);
		assert_eq!(close(&mut app, Target::Pane(nb_pane)), Closing::Closed);
		app.render();
		assert!(!nb_path.exists(), "specialized notebook attachment unlinked when pane closes");
		assert_eq!(app.session.focus_id(), Some(archive));

		let tab = open_entry(&mut app);
		app.session.focus(neighbor);
		assert_eq!(close(&mut app, Target::Tab(tab)), Closing::Closed);
		assert_eq!(app.session.focus_id(), Some(neighbor));

		app.session.focus(archive);
		let tab = open_entry(&mut app);
		assert_eq!(close(&mut app, Target::Tab(archive_tab)), Closing::Closed);
		assert_eq!(app.session.tab().unwrap().id, tab);
		assert_eq!(close(&mut app, Target::Tab(tab)), Closing::Closed);
		assert_eq!(app.session.focus_id(), Some(neighbor));
	}

	#[test]
	fn markdown_block_hints_use_the_first_binding_that_wins_in_the_file() {
		use stencil_editor::markdown::keys::Chord;

		let settings = Settings {
			keybinds: [
				("f6".into(), Binding::Many(vec!["palette".into(), "markdown.move_block_up".into()])),
				("f7".into(), Binding::One("markdown.move_block_up".into())),
				("alt+down".into(), Binding::One("unbind".into())),
				("f8".into(), Binding::Many(vec!["palette".into(), "markdown.move_block_down".into()])),
			]
			.into(),
			..Settings::default()
		};
		let dir = tempfile::tempdir().unwrap();
		let mut app = window(dir.path(), settings);
		keys::publish(&mut app);
		let policy = policy(&app, 0);
		// A secondary click opens the menu before focus leaves the other pane.
		assert_eq!((policy.markdown_keys)(&app.ui, Chord::MoveBlock(false)), "F7");
		let id = app.session.new_note().unwrap();
		app.session.set_file_mode(id, Mode::Rendered);
		app.render();
		let handle = file_handle(&app, id).unwrap();
		let meta = FileMeta::new("note.md", Kind::Markdown, 4, Default::default(), false);
		let data = Document::new(Rope::from("a\n\nb"), meta, &stencil_thread::Wake::Noop);
		handle.with_view(&mut app.ui, |ui, view| {
			view.show(ui, Some(&data));
			view.focus(ui);
		});
		keys::publish(&mut app);
		let policy = app.ui.context::<EditorPolicy>(handle.root()).unwrap();
		assert_eq!((policy.markdown_keys)(&app.ui, Chord::MoveBlock(false)), "F7");
		assert!((policy.markdown_keys)(&app.ui, Chord::MoveBlock(true)).is_empty());
	}

	#[test]
	fn recreate_skips_a_manifest_forms_own_shortcut_but_not_in_source() {
		let settings = Settings {
			swap_ctrl_cmd: true,
			keybinds: [
				("ctrl+n".into(), Binding::One("save".into())),
				("ctrl+s".into(), Binding::One("unbind".into())),
				("f7".into(), Binding::Many(vec!["palette".into(), "save".into()])),
				("f8".into(), Binding::One("save".into())),
			]
			.into(),
			..Settings::default()
		};
		let dir = tempfile::tempdir().unwrap();
		let mut app = window(dir.path(), settings);
		let save = policy(&app, 0).save_keys;
		assert_eq!(save(&app.ui, Kind::Manifest, Mode::Form), ["F8"]);
		assert_eq!(save(&app.ui, Kind::Manifest, Mode::Source).last().unwrap(), "N");
		app.session.settings.keybinds.remove("f8");
		keys::apply(&mut app);
		assert!(save(&app.ui, Kind::Manifest, Mode::Form).is_empty());
	}

	#[test]
	fn save_hints_follow_rebinds_and_mode_changes_without_another_status_update() {
		let settings = Settings {
			swap_ctrl_cmd: true,
			keybinds: [
				("ctrl+s".into(), Binding::One("unbind".into())),
				("f8".into(), Binding::Many(vec!["inspect_page".into(), "save".into()])),
			]
			.into(),
			..Settings::default()
		};
		let dir = tempfile::tempdir().unwrap();
		let mut app = window(dir.path(), settings);
		let parent = app.ui.body();
		let policy = policy(&app, 0);
		app.ui.provide(parent, policy);
		let handle = FileHandle::mount(
			&mut app.ui,
			parent,
			Kind::Markdown,
			Mode::Source,
			false,
			Rc::new(RefCell::new(None::<Document>)),
		);
		let titles = |ui: &UiDocument| {
			[".ed-dirty", ".ed-chips .ed-chip:not(.lock)"].map(|selector| {
				let node = ui.query_all_in(handle.root(), selector).unwrap()[0];
				ui.attr(node, "title").unwrap().text().unwrap().into_owned()
			})
		};
		let mut status = Status { dirty: true, new_file: true, ..Status::default() };
		handle.with_view(&mut app.ui, |ui, view| view.status(ui, &status, ui.now));
		let bare = titles(&app.ui).map(|title| title.strip_suffix("  F8").unwrap().to_owned());
		app.session.settings.keybinds.remove("f8");
		keys::apply(&mut app);
		handle.with_view(&mut app.ui, |ui, view| view.refresh_keys(ui));
		assert_eq!(titles(&app.ui), bare);
		app.session
			.settings
			.keybinds
			.insert("f9".into(), Binding::One("save".into()));
		keys::apply(&mut app);
		handle.with_view(&mut app.ui, |ui, view| view.refresh_keys(ui));
		assert_eq!(titles(&app.ui), bare.each_ref().map(|title| format!("{title}  F9")));
		handle.with_view(&mut app.ui, |ui, view| view.set_kind(ui, Kind::Markdown, Mode::Hex));
		assert_eq!(titles(&app.ui), bare);
		handle.with_view(&mut app.ui, |ui, view| {
			view.set_kind(ui, Kind::Markdown, Mode::Source);
			status.read_only = Some("locked".into());
			view.status(ui, &status, ui.now);
		});
		assert_eq!(titles(&app.ui), bare);
	}

	#[test]
	fn history_buttons_name_the_keys_that_go_back_and_forward() {
		let settings = Settings {
			keybinds: [
				("ctrl+minus".into(), Binding::One("unbind".into())),
				("alt+left".into(), Binding::One("unbind".into())),
				("ctrl+shift+minus".into(), Binding::One("unbind".into())),
				("alt+right".into(), Binding::One("unbind".into())),
				("f6".into(), Binding::Many(vec!["palette".into(), "navigate_back".into()])),
				("f7".into(), Binding::One("navigate_back".into())),
				("f8".into(), Binding::One("navigate_forward".into())),
			]
			.into(),
			..Settings::default()
		};
		let dir = tempfile::tempdir().unwrap();
		let mut app = window(dir.path(), settings);
		let parent = app.ui.body();
		let policy = policy(&app, 0);
		app.ui.provide(parent, policy);
		let handle = FileHandle::mount(
			&mut app.ui,
			parent,
			Kind::Code,
			Mode::Text,
			false,
			Rc::new(RefCell::new(None::<Document>)),
		);
		let titles = |ui: &UiDocument| {
			let buttons = ui.query_all_in(handle.root(), ".ed-nav").unwrap();
			[buttons[0], buttons[1]]
				.map(|node| ui.attr(node, "title").unwrap().text().unwrap().into_owned())
		};
		handle.with_view(&mut app.ui, |ui, view| view.status(ui, &Status::default(), ui.now));
		let [back, forward] = titles(&app.ui);
		let back = back.strip_suffix("  F7").unwrap().to_owned();
		assert!(forward.ends_with("  F8"), "{forward}");
		app.session.settings.keybinds.remove("f7");
		keys::apply(&mut app);
		handle.with_view(&mut app.ui, |ui, view| view.refresh_keys(ui));
		assert_eq!(titles(&app.ui), [back, forward], "unbound: the name alone");
	}

	#[test]
	fn rule_fix_shows_the_viewers_shortcut_only_when_the_host_leaves_it_free() {
		let dir = tempfile::tempdir().unwrap();
		let mut app = window(dir.path(), Settings { swap_ctrl_cmd: true, ..Settings::default() });
		let mut policy = policy(&app, 0);
		let parent = app.ui.body();
		app.ui.provide(parent, policy.clone());
		let meta = FileMeta::new(".gitignore", Kind::Rules, 7, Default::default(), false);
		let data = Document::new(Rope::from("*.log \n"), meta, &stencil_thread::Wake::Noop);
		let handle = FileHandle::mount(
			&mut app.ui,
			parent,
			Kind::Rules,
			Mode::Rules,
			false,
			Rc::new(RefCell::new(data)),
		);
		handle.with(&mut app.ui, |ui, view, doc| {
			view.status(
				ui,
				&Status { path: ".gitignore".into(), load: Load::Ready, ..Status::default() },
				ui.now,
			);
			view.show(ui, doc.as_deref());
		});
		let keys = stencil_kit::primary_chord(".");
		for (binding, visible) in [("palette", false), ("edit.copy", true), ("unbind", true)] {
			app.session
				.settings
				.keybinds
				.insert("ctrl+.".into(), Binding::One(binding.into()));
			keys::apply(&mut app);
			refresh_keys(&app, &mut policy);
			app.ui.provide(handle.root(), policy.clone());
			handle.with_view(&mut app.ui, |ui, view| view.refresh_keys(ui));
			let fix = app
				.ui
				.query_all_in(handle.root(), ".ed-dr-row [data-act=fix]")
				.unwrap()[0];
			let text = app.ui.text_content(fix);
			assert!(!text.is_empty());
			assert_eq!(text.contains(&keys), visible, "{binding}");
		}
	}

	#[test]
	fn outline_legend_accounts_for_the_host_before_focus_and_after_rebinding() {
		let settings = Settings {
			swap_ctrl_cmd: true,
			keybinds: [("ctrl+shift+c".into(), Binding::One("palette".into()))].into(),
			..Settings::default()
		};
		let dir = tempfile::tempdir().unwrap();
		let mut app = window(dir.path(), settings);
		let mut policy = policy(&app, 0);
		let parent = app.ui.body();
		app.ui.provide(parent, policy.clone());
		let meta = FileMeta::new("data.json", Kind::Data, 2, Default::default(), false);
		let data = Document::new(Rope::from("{}"), meta, &stencil_thread::Wake::Noop);
		let handle = FileHandle::mount(
			&mut app.ui,
			parent,
			Kind::Data,
			Mode::Outline,
			false,
			Rc::new(RefCell::new(data)),
		);
		handle.with(&mut app.ui, |ui, view, doc| {
			view.status(
				ui,
				&Status { path: "data.json".into(), load: Load::Ready, ..Status::default() },
				ui.now,
			);
			view.show(ui, doc.as_deref());
		});
		let copy_path = stencil_kit::named_chord(&["shift", "cmd", "c"]);
		assert!(!app.ui.text_content(handle.root()).contains(&copy_path));
		for (binding, visible) in [
			("unbind", true),
			("edit.copy", false),
			("editor.select_line", true),
			("inspect_page", true),
			("save", false),
			("palette", false),
		] {
			app.session
				.settings
				.keybinds
				.insert("ctrl+shift+c".into(), Binding::One(binding.into()));
			keys::apply(&mut app);
			refresh_keys(&app, &mut policy);
			app.ui.provide(handle.root(), policy.clone());
			handle.with_view(&mut app.ui, |ui, view| view.refresh_keys(ui));
			assert_eq!(app.ui.text_content(handle.root()).contains(&copy_path), visible, "{binding}");
		}
	}
}
