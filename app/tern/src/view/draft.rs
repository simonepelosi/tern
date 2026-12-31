//! The draft editor: chat drafts and structured strings in Tern's file view.
//!
//! ⌃G ([`Command::EditDraft`]) in a pane whose program draws a composer it
//! lets Tern edit (omp's: `edit` events, [`tern_surface::View::draft`]),
//! or the composer's expand button ([`tern_surface::Output::EditDraft`]),
//! opens its draft as Markdown source in a [`FileView`] over the tab, where
//! and as a glimpse stands ([`super::glimpse::RECT`], `.tn-gl-scrim`, the
//! file block's chrome), the caret where the composer had it, in sight.
//! omp's own ⌃G (the draft in `$EDITOR` in the pty) never runs while it
//! can: the key is Tern's then, and the program's again without one.
//!
//! Drafts are not panes: nothing can keep them beside, in a tab or in
//! picture in picture. Esc, ⌃G again or a press outside sends a composer draft
//! back in one `edit` event (the whole draft, the caret where it was left here,
//! [`tern_surface::View::redraft`]) and give the composer's pane the
//! keys. Pasted text the program sends whole opens as that text, as omp's
//! own ⌃G hands it to `$EDITOR`; it goes back as text. Other attachments
//! stay the program's, a chip living on while its label (`📷 #1`) does:
//! here the labels are pills, a peek shows one under the pointer, the foot
//! holds a strip of the composer's chips, and pictures or files pasted or
//! dropped here are attached by the program ([`attach`]). Structured values
//! use the same plain-text file view and apply only the value on dismissal.
//! Discard closes either kind without applying the draft. A pasted text in a
//! sent message (a click on its label, [`tern_surface::Output::Pasted`])
//! opens here read-only ([`open_pasted`]).
//!
//! Its view is the [`BLOCK`] of the window's editor host
//! (`view/file/editor_host.rs`, `code_host.rs`).
//!
//! [`Command::EditDraft`]: super::commands::Command::EditDraft

use std::{borrow::Cow, cell::RefCell, rc::Rc};

use serde_json::{Value, json};
use stencil_code::{CodeAction, Document, FileMeta, Kind, MenuContext, Mode};
use stencil_editor::{
	ContextCommand, EditorAction, EditorPolicy, EditorSource, FileAction, FileHandle, FileView,
	Load, Position, Prefs, Status, context_command,
	data::outline::{OutlineView, ValueDraft, save_value},
};
use stencil_i18n::tr;
use stencil_kit::{AttachedPopover, Kbd, MenuItem, Popover, PopoverDismiss};
use stencil_textbuf::{Bias, Rope, Selection};
use stencil_ui::{
	Document as UiDocument, EventKind, InlineStyle, Key, NodeId,
	css::{Length, Property},
	ui,
};
use tern_icons::Icon;

pub use self::attach::paste;
use super::{Tern, file, glimpse, services::Capability};
use crate::settings::Settings;

mod attach;

const DRAFT: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/draft.css");

/// The name the draft editor's view gives the text (its grammar, its location).
const NAME: &str = "Draft";

/// The draft editor's view state.
#[derive(Default)]
pub struct DraftEditor {
	/// Its `.tn-gl-scrim`.
	scrim: NodeId,
	/// The draft being edited.
	open:  Option<Open>,
}

/// A draft being edited.
struct Open {
	/// The pane the draft originated from.
	pane:   u64,
	/// What it is, and where its text goes on dismissal.
	source: Source,
	/// Its `.tn-pane.tn-draft`.
	root:   NodeId,
	/// The editor.
	view:   FileHandle,
	/// The text being edited.
	doc:    Rc<RefCell<Document>>,
	/// Its light dismiss.
	layer:  Option<AttachedPopover>,
	/// A hidden owner has already requested dismissal after stage sync.
	hidden: bool,
	/// Its attachments.
	att:    attach::Attach,
}

impl Open {
	/// The composer the draft goes back to, when it is a composer's.
	const fn composer(&self) -> Option<&Composer> {
		match &self.source {
			Source::Composer(composer) => Some(composer),
			Source::Value | Source::Pasted(_) | Source::Recovered => None,
		}
	}
}

/// What the editor shows.
enum Source {
	/// A composer's draft, put back in the composer.
	Composer(Composer),
	/// A structured value of the pane's file view, saved into it.
	Value,
	/// A pasted text: read-only from a sent message (`None`), or editable for
	/// a composer chip (`Some`).
	Pasted(Option<PasteTarget>),
	/// Unsent input recovered locally; dismissal must never edit a program's
	/// composer.
	Recovered,
}

/// The composer node and its text and caret before editing.
struct Composer {
	node: String,
	was:  (String, usize),
}

/// Target composer chip for an edited pasted text.
struct PasteTarget {
	sf:   String,
	card: String,
	was:  String,
}

/// Listen once on the persistent scrim; each draft owns its own decode results.
pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.draft.scrim, &[Capability::Draft], attach::poll);
}

/// Mounts the scrim into the stage.
pub fn mount(app: &mut Tern) {
	let stage = app.stage.root();
	let ui = &mut app.ui;
	app.draft.scrim = ui!(retain ui, stage => <div class="tn-gl-scrim" aria-hidden="true"/>);
}

/// Whether the draft editor is open.
pub const fn is_open(app: &Tern) -> bool {
	app.draft.open.is_some()
}

/// The mode of the draft editor holding keyboard focus; `None` when it is
/// closed or the keys are elsewhere.
pub fn focused(app: &Tern) -> Option<Mode> {
	let open = app.draft.open.as_ref()?;
	let view = open.view.view(&app.ui)?;
	view.contains_focus(&app.ui).then(|| view.mode())
}

/// Whether ⌃G is the draft editor's: it is open, or the focused grid's
/// composer holds a draft to open.
pub fn applies(app: &Tern) -> bool {
	draft_open(app) || super::composer::focused_grid(app).is_some_and(|id| has_draft(app, id))
}

/// Whether [`toggle`] does anything (the palette offers it): the editor is
/// open, or the focused pane's composer holds a draft.
pub fn available(app: &Tern) -> bool {
	draft_open(app) || app.session.focus_id().is_some_and(|id| has_draft(app, id))
}

fn draft_open(app: &Tern) -> bool {
	app.draft
		.open
		.as_ref()
		.is_some_and(|o| matches!(o.source, Source::Composer(_) | Source::Recovered))
}

/// The editor of a structured value or a pasted text has focus, rather than
/// the pane behind it: Save and Close close it.
pub fn value_focused(app: &Tern) -> bool {
	app.draft.open.as_ref().is_some_and(|o| {
		o.composer().is_none()
			&& o
				.view
				.view(&app.ui)
				.is_some_and(|v| v.contains_focus(&app.ui))
	})
}

/// Runs code chord `chord` on the open draft editor (routing find chords to
/// rendered Markdown first when applicable).
pub fn run_code_chord(app: &mut Tern, chord: stencil_code::keys::Chord) {
	let Some(handle) = app.draft.open.as_ref().map(|o| o.view) else {
		return;
	};
	if let Some(md) = handle.view(&app.ui).and_then(FileView::markdown)
		&& stencil_editor::markdown::find_chord(&mut app.ui, md.root(), chord)
	{
		return;
	}
	if let Some(code) = handle.view(&app.ui).and_then(FileView::code) {
		stencil_code::run_chord(&mut app.ui, code, chord);
	}
}

/// ⌃G: puts an open draft back in its composer, else opens the focused
/// pane's.
pub fn toggle(app: &mut Tern) {
	if draft_open(app) {
		close(app);
	} else if let Some(id) = app.session.focus_id() {
		open(app, id);
	}
}

/// Whether pane `pane` holds a draft to edit, without copying it: an unsent
/// one recovered here ([`crate::session::Pane::unsent`]) or its composer's
/// [`draft`].
fn has_draft(app: &Tern, pane: u64) -> bool {
	let Some(p) = app.session.pane(pane) else {
		return false;
	};
	p.unsent.is_some()
		|| p
			.term
			.as_ref()
			.and_then(|term| app.stage.surfaces(pane)?.editing(term))
			.is_some_and(|view| view.has_draft(&app.ui))
}

/// Pane `pane`'s composer draft, when its live or hibernated surface has one to
/// edit.
fn draft(app: &Tern, pane: u64) -> Option<tern_surface::Draft> {
	let term = app.session.pane(pane)?.term.as_ref()?;
	let surface = term.screen().surfaces().active_inline()?;
	app.stage
		.surfaces(pane)?
		.active_inline(term)?
		.draft(&app.ui, surface)
}

/// Opens pane `pane`'s composer draft in the editor; false when it has
/// none or the editor is open already.
pub fn open(app: &mut Tern, pane: u64) -> bool {
	if is_open(app) {
		return false;
	}
	if let Some(owner) = app.session.pane_mut(pane)
		&& let Some(text) = owner.unsent.as_mut()
	{
		// Keep the pane marked as holding unsent work while the editor owns it.
		let text = std::mem::take(text);
		owner.show_unsent = false;
		open_local(app, pane, &text, Source::Recovered);
		return true;
	}
	let Some(draft) = draft(app, pane) else {
		return false;
	};
	super::menus::close(app);
	let program = app
		.session
		.pane(pane)
		.map_or_default(crate::session::Pane::label);
	let waker = file::editor_host::waker(app);
	let name = tr!("stage.draft.draft");
	let label = tr!("stage.draft.draft_program", name = &name, program = program.as_str());
	let (root, body, strip) = mount_card(app, &name, &program, label.into(), Header::Composer);
	let mut att = attach::Attach::new(strip, draft.attachments);
	let unfold = att.unfold(&draft.text);
	let mut text = draft.text;
	unfold.apply_to_string(&mut text);
	let caret = unfold.map(draft.cursor, Bias::Before);
	let size = text.len() as u64;
	let meta = FileMeta::new(
		format!("{NAME}.md"),
		Kind::Markdown,
		size,
		stencil_textbuf::encoding::Meta::default(),
		false,
	);
	let doc = Rc::new(RefCell::new(Document::new(Rope::from(text.as_str()), meta, &waker)));
	let view = mount_file(app, body, &doc, String::from(NAME), caret, Mode::Source);
	present(app, Open {
		pane,
		source: Source::Composer(Composer { node: draft.node, was: (text, caret) }),
		root,
		view,
		doc,
		layer: None,
		hidden: false,
		att,
	});
	true
}

/// Opens a structured value in the same file view as the Ctrl+G editor.
pub fn open_value(app: &mut Tern, pane: u64, draft: ValueDraft) -> bool {
	if is_open(app) {
		return false;
	}
	super::menus::close(app);
	let ValueDraft { title, path, text, stored, caret, read_only } = draft;
	let file = app
		.session
		.pane(pane)
		.map_or_default(crate::session::Pane::label);
	let header = if read_only.is_some() {
		Header::ReadOnly
	} else {
		Header::Value
	};
	let mut meta = FileMeta::new("", Kind::Code, text.len() as u64, stored, false);
	meta.read_only = read_only;
	let waker = file::editor_host::waker(app);
	let doc = Rc::new(RefCell::new(Document::new(text, meta, &waker)));
	let (root, body, strip) = mount_card(app, &title, &file, title.clone(), header);
	let view = mount_file(app, body, &doc, path, caret, Mode::Text);
	let att = attach::Attach::new(strip, Vec::new());
	present(app, Open {
		pane,
		source: Source::Value,
		root,
		view,
		doc,
		layer: None,
		hidden: false,
		att,
	});
	true
}

/// Shows `text` as Markdown source in the draft editor.
///
/// Read-only from a sent message (`card: None`), or editable for a composer
/// chip (`card: Some((sf, card_id))`). Returns `false` when the editor is
/// open already.
pub fn open_pasted(app: &mut Tern, pane: u64, text: &str, card: Option<(String, String)>) -> bool {
	if is_open(app) {
		return false;
	}
	let target = card.map(|(sf, card)| PasteTarget { sf, card, was: text.to_owned() });
	open_local(app, pane, text, Source::Pasted(target));
	true
}

/// A detached document: its contents are never handed to a terminal.
/// `source` is [`Source::Pasted`] or [`Source::Recovered`].
fn open_local(app: &mut Tern, pane: u64, text: &str, source: Source) {
	super::menus::close(app);
	let program = app
		.session
		.pane(pane)
		.map_or_default(crate::session::Pane::label);
	let (name, header) = match &source {
		Source::Recovered => {
			let lost = app.session.pane(pane).is_some_and(|p| p.unsent_lost);
			(tr!("stage.draft.unsent"), Header::Recovered { lost })
		},
		Source::Pasted(Some(_)) => (tr!("stage.draft.pasted_text"), Header::Composer),
		_ => (tr!("stage.draft.pasted_text"), Header::ReadOnly),
	};
	let label = tr!("stage.draft.draft_program", name = &name, program = program.as_str());
	let (root, body, strip) = mount_card(app, &name, &program, label.into(), header);
	let mut meta = FileMeta::new(
		format!("{NAME}.md"),
		Kind::Markdown,
		text.len() as u64,
		stencil_textbuf::encoding::Meta::default(),
		false,
	);
	if matches!(source, Source::Pasted(None)) {
		meta.read_only = Some(tr!("stage.draft.already_sent").into_owned());
	}
	let waker = file::editor_host::waker(app);
	let doc = Rc::new(RefCell::new(Document::new(Rope::from(text), meta, &waker)));
	let view = mount_file(app, body, &doc, name.into_owned(), 0, Mode::Source);
	let att = attach::Attach::new(strip, Vec::new());
	present(app, Open { pane, source, root, view, doc, layer: None, hidden: false, att });
}

/// Header controls reflect where editing results go.
enum Header {
	Composer,
	/// With the host of its chat lost, or because the chat did not reopen.
	Recovered {
		lost: bool,
	},
	Value,
	ReadOnly,
}

fn mount_card(
	app: &mut Tern,
	title: &str,
	detail: &str,
	label: Cow<'static, str>,
	header: Header,
) -> (NodeId, NodeId, NodeId) {
	let composer = matches!(header, Header::Composer | Header::Recovered { .. });
	let recovered = match header {
		Header::Recovered { lost: true } => Some(tr!("stage.draft.unsent_lost_hint")),
		Header::Recovered { lost: false } => Some(tr!("stage.draft.unsent_hint")),
		_ => None,
	};
	let editable = !matches!(header, Header::ReadOnly);
	let stage = app.stage.root();
	let ui = &mut app.ui;
	let icon = if composer { Icon::Markdown } else { Icon::File };
	let mut body = NodeId::default();
	let mut strip = NodeId::default();
	let root = ui!(retain ui, stage =>
		<section class="tn-pane file glimpse headed on tn-float-card tn-draft" class:tn-value={!composer} role="dialog"
			aria-label={label}>
			<header class="tn-head" on:pointerdown={|_, ev| ev.stop()}>
				<span class="tn-glyph" aria-hidden="true"><i:{icon}/></span>
				<span class="tn-title">{title}</span>
				<span class="tn-cwd">{detail}</span>
				<span class="tn-sp"/>
				if editable {
					<button class="btn sm quiet tn-draft-discard" type="button"
						on:click={|doc, _| super::defer(doc, |app| {
							if shut(app, Exit::Discard) { app.render(); }
						})}>{tr!("stage.annotate.discard")}</button>
				}
			</header>
			<div ref={&mut body} class="tn-body"/>
			<footer class="tn-gl-foot tn-draft-foot">
				<div ref={&mut strip} class="tn-draft-strip" role="list" aria-label={tr!("stage.draft.attachments")}/>
				if let Some(hint) = recovered {
					<span class="tn-draft-hint">{hint}</span>
				} else {
					<span class="tn-draft-hint">{tr!("stage.draft.click_outside_or_press")}<Kbd key="esc"/>{tr!("stage.draft.to_put_it_back_in_the_composer")}</span>
				}
			</footer>
			<div class="tn-draft-edge" aria-hidden="true"/>
		</section>
	);
	ui.attach_component_sheets(root, "tn-draft", &[
		super::stage::STAGE,
		super::place::PLACE,
		glimpse::GLIMPSE,
		DRAFT,
	]);
	if matches!(header, Header::Value) {
		ui.on_capture_event(root, EventKind::KeyDown, |doc, ev| {
			if ev.key == Some(Key::Enter) && (ev.mods.primary || ev.mods.secondary) {
				ev.prevent();
				ev.stop();
				super::defer(doc, |app| {
					close(app);
				});
			}
		});
	}
	let crate::layout::Rect { x, y, w, h } = glimpse::RECT;
	ui.set_style(
		root,
		InlineStyle::new()
			.with(Property::Left, Length::Percent(x * 100.0))
			.with(Property::Top, Length::Percent(y * 100.0))
			.with(Property::Width, Length::Percent(w * 100.0))
			.with(Property::Height, Length::Percent(h * 100.0)),
	);
	(root, body, strip)
}

fn mount_file(
	app: &mut Tern,
	body: NodeId,
	doc: &Rc<RefCell<Document>>,
	path: String,
	caret: usize,
	mode: Mode,
) -> FileHandle {
	let waker = file::editor_host::waker(app);
	let mode_keys = file::editor_host::mode_keys();
	let (kind, size, read_only) = {
		let doc = doc.borrow();
		(doc.meta.kind, doc.meta.size, doc.meta.read_only.clone())
	};
	let prefs = prefs(&app.session.settings, &app.files, kind);
	let y = app.ui.rect(app.stage.root()).raw().h * glimpse::RECT.h / 3.0;
	let ui = &mut app.ui;
	let source: EditorSource = Rc::clone(doc) as EditorSource;
	let handle = FileHandle::mount(ui, body, kind, mode, false, source);
	let root = handle.root();
	ui.provide(root, EditorPolicy {
		mode_keys,
		waker: Some(Rc::new(move |_, _| waker.clone())),
		markdown_chord: super::keys::markdown_chord,
		// A draft only receives Markdown chords through keydown. Modifier
		// taps dispatch to a file pane, not the overlay.
		markdown_keys: |doc, chord| file::editor_host::markdown_keys(doc, chord, true),
		..EditorPolicy::default()
	});
	ui.provide(root, super::keys::code_policy());
	ui.on_action::<EditorAction>(root, move |doc, action| {
		let action = action.clone();
		super::defer(doc, move |app| {
			if app.draft.open.as_ref().is_some_and(|o| o.view == handle) {
				dispatch_editor(app, action);
			}
		});
		true
	});
	ui.on_action::<CodeAction>(root, move |doc, action| {
		let action = action.clone();
		super::defer(doc, move |app| {
			if app.draft.open.as_ref().is_some_and(|o| o.view == handle) {
				dispatch_code(app, action);
			}
		});
		true
	});
	let status = Status {
		path,
		note: true,
		load: Load::Ready,
		size: Some(size),
		read_only,
		..Status::default()
	};
	let doc_ref = doc.borrow();
	let at = Position { selection: Selection::caret(caret), top: caret, y };
	handle.with_view(ui, |ui, view| {
		view.status(ui, &status, ui.now);
		view.set_prefs(ui, Some(&doc_ref), prefs);
		view.restore(ui, Some(&doc_ref), at);
		view.focus(ui);
	});
	handle
}

fn dispatch_editor(app: &mut Tern, action: EditorAction) {
	match action {
		EditorAction::Save(_) => {
			close(app);
		},
		EditorAction::Mode(m) => mode(app, m),
		EditorAction::File(what) => self::action(app, what),
		EditorAction::Edited(_) => edited(app),
		EditorAction::SelectionChanged | EditorAction::SelectionSynced => facts(app),
		EditorAction::Menu { x, y, at } => menu(app, x, y, &at),
		EditorAction::Feel(f) => file::code_host::feel(app, f),
		EditorAction::Open { target, mods } => {
			if let Some(pane) = owner(app) {
				file::code_host::open(app, pane, &target, mods);
			}
		},
		EditorAction::CopyText(text) => {
			app.ui.copy(text.clone());
			stencil_kit::toast(&mut app.ui, &tr!("files_carly.file_actions.copied"), &text);
		},
		EditorAction::CopyImage(data) => file::editor_host::copy_image(app, 0, data),
		_ => {},
	}
}

fn dispatch_code(app: &mut Tern, action: CodeAction) {
	match action {
		CodeAction::VimEx(stencil_vim::ExCommand::Write { path: None }) => {
			// Like EditorAction::Save, apply the draft to its owner, not a file.
			close(app);
		},
		CodeAction::Edited(_) => edited(app),
		CodeAction::FontSize(px) => file::code_host::set_font_size(app, 0, px),
		CodeAction::ToggleWrap => self::action(app, FileAction::ToggleWrap),
		CodeAction::AtomHover(hover) => attach::atom_hover(app, hover),
		CodeAction::Open { target, mods } => {
			if let Some(pane) = owner(app) {
				file::code_host::open(app, pane, &target, mods);
			}
		},
		CodeAction::Menu { x, y, at } => menu(app, x, y, &at),
		CodeAction::SelectionChanged | CodeAction::SelectionSynced => facts(app),
		CodeAction::Feel(f) => file::code_host::feel(app, f),
		_ => {},
	}
}

fn present(app: &mut Tern, mut open: Open) {
	let root = open.root;
	let composer = open.composer().is_some();
	open.layer = Some(dismissible(&mut app.ui, root));
	app.ui.add_class(app.draft.scrim, "on");
	app.draft.open = Some(open);
	if composer {
		attach::start(app, root);
	}
	facts(app);
	app.render();
}

fn dismissible(ui: &mut UiDocument, root: NodeId) -> AttachedPopover {
	Popover::new()
		.layer(
			stencil_ui::top_layer::LayerTier::StageOverlay,
			stencil_ui::top_layer::InputTrap::OverStage,
		)
		.dismiss(PopoverDismiss::Light { invoker: None })
		.attach_with(ui, root, move |doc| {
			super::defer(doc, move |app| {
				if app.draft.open.as_ref().is_some_and(|o| o.root == root) {
					close(app);
				}
			});
		})
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Exit {
	Apply,
	Discard,
}

/// Applies or discards the draft, then removes its overlay. A rejected
/// source edit stays open, including after an outside press.
fn shut(app: &mut Tern, exit: Exit) -> bool {
	let Some(mut open) = app.draft.open.take() else {
		return false;
	};
	if let Some(layer) = open.layer.take() {
		layer.close(&mut app.ui);
	}
	if exit == Exit::Apply
		&& matches!(open.source, Source::Value)
		&& !open.doc.borrow().read_only()
		&& let Some(file_root) = app
			.stage
			.registered::<FileHandle>(open.pane)
			.map(|h| h.root())
		&& let Err(error) = {
			let doc = open.doc.borrow();
			save_value(&mut app.ui, file_root, &doc.text)
		} {
		// Light dismiss takes its registration before calling back.
		open.layer = Some(dismissible(&mut app.ui, open.root));
		open.view.with_view(&mut app.ui, |ui, v| v.focus(ui));
		app.draft.open = Some(open);
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Error,
			&tr!("files_carly.file_editor_host.save"),
			&error,
		);
		return false;
	}
	let unfolded = !open.att.expanded.is_empty();
	attach::close(&mut app.ui, &mut open.att);
	let Open { pane, source, root, view, doc, .. } = open;
	let value = matches!(source, Source::Value);
	let (composer, paste) = match source {
		Source::Recovered => {
			if let Some(owner) = app.session.pane_mut(pane) {
				let newer = owner.unsent.take().filter(|text| !text.is_empty());
				if exit == Exit::Apply && !doc.borrow().text.is_empty() {
					owner.keep_unsent(doc.borrow().text.to_string());
				}
				if let Some(text) = newer {
					owner.keep_unsent(text);
				}
				owner.refresh_unsent_in_text();
				// It shows again once the text it is seen in is gone.
				owner.show_unsent |= owner.unsent.is_some() && owner.unsent_in_text();
			}
			(None, None)
		},
		Source::Composer(composer) if exit == Exit::Apply => {
			let doc = doc.borrow();
			let text = doc.text.to_string();
			let caret = view
				.with_view(&mut app.ui, |ui, v| v.position(ui, &doc))
				.flatten()
				.map_or(text.len(), |p| p.selection.head);
			(Some((composer, text, caret)), None)
		},
		Source::Pasted(Some(target)) if exit == Exit::Apply => {
			let text = doc.borrow().text.to_string();
			(None, (text != target.was).then_some((target, text)))
		},
		_ => (None, None),
	};
	view.with_view(&mut app.ui, |ui, v| v.reset(ui));
	if app.ui.contains(root) {
		app.ui.remove(root);
	}
	let scrim = app.draft.scrim;
	app.ui.remove_class(scrim, "on");
	if value {
		let focused = app.session.focus_id() == Some(pane);
		let Tern { ui, stage, .. } = app;
		if let Some(handle) = stage.registered::<FileHandle>(pane).copied() {
			handle.with_view(ui, |ui, view| {
				if let Some(data) = view.data() {
					data.with(ui, |ui, d| d.with_outline(ui, |ui, o| o.dismiss_expanded(ui)));
				}
				if focused {
					view.focus(ui);
				}
			});
		}
		return true;
	}
	if let Some((composer, text, caret)) = composer
		&& (text.as_str() != composer.was.0.as_str() || (!unfolded && caret != composer.was.1))
	{
		let Tern { ui, session, stage, .. } = app;
		let told = session
			.pane_mut(pane)
			.and_then(|p| p.term.as_mut())
			.zip(stage.surfaces_only_mut(pane))
			.is_some_and(|(term, views)| views.redraft(ui, term, &composer.node, &text, 0, caret));
		if told {
			super::composer::keep_draft(app, pane, app.session.settings.hibernate.wake_on_type);
		} else {
			tracing::debug!(pane, "draft editor closed: its composer is gone");
		}
	}
	if let Some((target, text)) = paste {
		if let Some((term, views)) = app
			.session
			.pane_mut(pane)
			.and_then(|p| p.term.as_mut())
			.zip(app.stage.surfaces_only_mut(pane))
		{
			views.send_event(
				term,
				serde_json::json!({
					"ev": "change",
					"sf": target.sf,
					"id": target.card,
					"value": text,
				}),
			);
		} else {
			tracing::debug!(pane, "paste editor closed: its composer is gone");
		}
	}
	if app.session.focus_id() == Some(pane) {
		if let Some(handle) = app.stage.grid_handle(pane) {
			handle.focus(&mut app.ui);
		}
		super::composer::publish(app);
	}
	true
}

/// Applies the draft and dismisses its editor; a rejected edit stays open.
pub fn close(app: &mut Tern) -> bool {
	if !shut(app, Exit::Apply) {
		return false;
	}
	app.render();
	true
}

/// Closes the editor once its pane left the stage (gone, or its tab
/// hidden); at the end of `stage::sync`, before the grid takes focus.
pub fn sync(app: &mut Tern) {
	let Some(open) = app.draft.open.as_mut() else {
		if let Some(owner) = app.session.focused().filter(|p| p.unsent_due()) {
			let pane = owner.id;
			super::defer(&mut app.ui, move |app| {
				if app
					.session
					.focused()
					.is_some_and(|p| p.id == pane && p.unsent_due())
				{
					self::open(app, pane);
				}
			});
		}
		return;
	};
	let pane = open.pane;
	let composer = open.composer().is_some();
	let value = matches!(open.source, Source::Value);
	let shown = app
		.stage
		.pane_root(pane)
		.is_some_and(|root| !app.ui.has_class(root, "off"));
	let active_value = || {
		app.stage
			.registered::<FileHandle>(pane)
			.and_then(|h| h.view(&app.ui))
			.and_then(FileView::data)
			.and_then(|d| d.view(&app.ui))
			.and_then(|d| d.outline(&app.ui))
			.is_some_and(OutlineView::has_expanded)
	};
	if value && !active_value() {
		shut(app, Exit::Discard);
	} else if shown {
		open.hidden = false;
		let doc = open.doc.borrow();
		let prefs = prefs(&app.session.settings, &app.files, doc.meta.kind);
		open
			.view
			.with_view(&mut app.ui, |ui, v| v.set_prefs(ui, Some(&doc), prefs));
		drop(doc);
		if composer {
			attach::sync(app);
		}
	} else if !value {
		// A draft goes back to its composer; a pasted text just closes.
		shut(app, Exit::Apply);
	} else if !open.hidden {
		open.hidden = true;
		let root = open.root;
		// Applying a source edit can render; let this stage sync finish first.
		app.ui.after_for(root, 0.0, move |doc| {
			super::defer(doc, move |app| {
				if app
					.draft
					.open
					.as_ref()
					.is_some_and(|o| o.root == root && o.hidden)
				{
					close(app);
				}
			});
		});
	}
}

/// Advances the editor's view (caret blink, highlighting, background
/// work); whether it needs frames.
pub fn tick(app: &mut Tern, window: bool) -> bool {
	let Some(view) = app.draft.open.as_ref().map(|o| o.view) else {
		return false;
	};
	let now = app.ui.now;
	view.tick(&mut app.ui, now, window)
}

/// Fits the editor's view to the frame's layout ([`FileView::fit`]).
pub fn fit(app: &mut Tern) {
	let Tern { ui, draft, .. } = app;
	if let Some(open) = draft.open.as_ref() {
		let doc = open.doc.borrow();
		open.view.with_view(ui, |ui, v| v.fit(ui, Some(&doc)));
	}
}

/// The pane the draft came from (links in it open from there).
pub fn owner(app: &Tern) -> Option<u64> {
	app.draft.open.as_ref().map(|o| o.pane)
}

/// The editor's text settings, choosing wrap for its contents' kind.
fn prefs(settings: &Settings, files: &file::Files, kind: Kind) -> Prefs {
	Prefs {
		wrap: if kind == Kind::Markdown {
			settings.files.wrap_prose
		} else {
			settings.files.wrap_code
		},
		..file::editor_prefs(settings, files)
	}
}

/// The draft's text changed: the toolbar's facts and the attachments'
/// strip follow it, a peek goes.
pub fn edited(app: &mut Tern) {
	facts(app);
	if app
		.draft
		.open
		.as_ref()
		.is_some_and(|o| o.composer().is_some())
	{
		attach::edited(app);
	}
}

/// The toolbar's facts (line and column) follow the caret and the text.
pub fn facts(app: &mut Tern) {
	let Tern { ui, draft, .. } = app;
	if let Some(open) = draft.open.as_ref() {
		open.view.with_view(ui, |ui, v| {
			let facts = v.summary(ui);
			v.set_facts(ui, &facts);
		});
	}
}

/// Opens the file editor's line/column location field.
pub fn focus_goto(app: &mut Tern) {
	if let Some(open) = app.draft.open.as_ref() {
		open.view.with_view(&mut app.ui, |ui, v| v.focus_goto(ui));
	}
}

/// Moves the caret to `line`, `col` (a `:line` link in the draft).
pub fn goto(app: &mut Tern, line: stencil_code::LineRange, col: Option<u32>) {
	let Tern { ui, draft, .. } = app;
	if let Some(open) = draft.open.as_ref() {
		let doc = open.doc.borrow();
		open.view.with_view(ui, |ui, v| v.goto(ui, &doc, line, col));
	}
}

/// The view's mode control (Source or Rendered).
pub fn mode(app: &mut Tern, mode: Mode) {
	let Tern { ui, draft, .. } = app;
	let Some(open) = draft.open.as_ref() else {
		return;
	};
	if open.doc.borrow().meta.kind != Kind::Markdown && mode != Mode::Text {
		return;
	}
	let doc = open.doc.borrow();
	open.view.with_view(ui, |ui, v| {
		v.set_mode(ui, Some(&doc), mode);
		v.focus(ui);
	});
	drop(doc);
	facts(app);
	app.render();
}

/// A toolbar or menu action: wrap and the modes apply; a draft has no file
/// for the rest.
pub fn action(app: &mut Tern, what: FileAction) {
	match what {
		FileAction::Close => {
			close(app);
		},
		FileAction::Save => {
			close(app);
		},
		FileAction::Show(m) => mode(app, m),
		FileAction::ToggleWrap => {
			let Some(kind) = app.draft.open.as_ref().map(|o| o.doc.borrow().meta.kind) else {
				return;
			};
			let files = &mut app.session.settings.files;
			let wrap = if kind == Kind::Markdown {
				&mut files.wrap_prose
			} else {
				&mut files.wrap_code
			};
			*wrap = !*wrap;
			app.session.save_settings();
			app.render();
		},
		_ => {},
	}
}

/// The editor's menus at viewport (`x`, `y`): the text's edit actions, or
/// the `⋯` menu's modes and wrap.
pub fn menu(app: &mut Tern, x: f32, y: f32, at: &MenuContext) {
	use super::commands::Command;
	let Some(open) = app.draft.open.as_ref() else {
		return;
	};
	let view_root = open.view.root();
	let edit = |label: &str, icon: Icon, keys: &str, what: ContextCommand| {
		MenuItem::new(label)
			.lead(icon)
			.sub(super::menus::spelled(keys))
			.on_click(move |doc| {
				super::defer(doc, move |app| {
					context_command(&mut app.ui, view_root, what);
					app.render();
				});
			})
	};
	let (items, invoker) = match at {
		MenuContext::Text { selection, read_only, .. } => {
			let mut items = Vec::new();
			if *selection {
				if !*read_only {
					items.push(edit(
						&tr!("stage.draft.cut"),
						Icon::Scissors,
						"cmd+x",
						ContextCommand::Cut,
					));
				}
				items.push(edit(
					&tr!("stage.draft.copy"),
					Command::Copy.icon(),
					"cmd+c",
					ContextCommand::Copy,
				));
			}
			if !*read_only {
				items.push(edit(
					&tr!("stage.draft.paste"),
					Command::Paste.icon(),
					"cmd+v",
					ContextCommand::Paste,
				));
			}
			items.push(edit(
				&tr!("stage.draft.select_all"),
				Icon::Selection,
				"cmd+a",
				ContextCommand::SelectAll,
			));
			if *selection {
				items.push(MenuItem::separator());
				items.push(edit(
					&tr!("stage.draft.use_selection_for_find"),
					Icon::Search,
					"cmd+e",
					ContextCommand::FindSelection,
				));
			}
			(items, None)
		},
		MenuContext::More { invoker } => {
			let file = &app.session.settings.files;
			let mut items = Vec::new();
			let wraps = if open.doc.borrow().meta.kind == Kind::Markdown {
				let current = open.view.view(&app.ui).map_or(Mode::Source, FileView::mode);
				let show = |label: &str, m: Mode| {
					MenuItem::new(label)
						.radio(current == m)
						.on_click(move |doc| super::defer(doc, move |app| mode(app, m)))
				};
				items.extend([
					show(&tr!("stage.draft.source"), Mode::Source),
					show(&tr!("stage.draft.rendered"), Mode::Rendered),
					MenuItem::separator(),
				]);
				file.wrap_prose
			} else {
				file.wrap_code
			};
			items.push(
				MenuItem::new(tr!("stage.draft.wrap_lines"))
					.checked(wraps)
					.on_click(|doc| super::defer(doc, |app| action(app, FileAction::ToggleWrap))),
			);
			(items, *invoker)
		},
		_ => return,
	};
	match invoker {
		Some(invoker) => {
			super::menus::toggle_at(app, invoker, x, y, items);
		},
		None => {
			super::menus::open_at(app, x, y, items);
		},
	}
}

/// What the control protocol's `state` says of it: the pane, the text, the
/// caret (bytes) and the attachments ([`attach::state`]).
pub fn state(app: &mut Tern) -> Value {
	let Tern { ui, draft, .. } = app;
	let Some(open) = draft.open.as_ref() else {
		return Value::Null;
	};
	let doc = open.doc.borrow();
	let caret = open
		.view
		.with_view(ui, |ui, v| v.position(ui, &doc))
		.flatten()
		.map(|p| p.selection.head);
	let text = doc.text.to_string();
	drop(doc);
	let view = open.view.view(ui);
	json!({
		"pane": open.pane,
		"node": open.composer().map(|c| &c.node),
		"text": text,
		"caret": caret,
		"mode": view.map_or("", |v| v.mode().name()),
		"focused": view.is_some_and(|v| v.contains_focus(ui)),
		"attachments": attach::state(&open.att, &text),
	})
}

#[cfg(test)]
mod tests {
	use stencil_ui::{InputEvent, Key, KeyPress, Modifiers};

	use super::*;
	use crate::view::keys;

	fn rendered_draft(dir: &tempfile::TempDir, settings: Settings, text: &str) -> Tern {
		let mut app =
			Tern::new(crate::session::Session::new(settings, dir.path().to_path_buf(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		keys::apply(&mut app);
		app.render();
		let id = app.session.focus_id().unwrap();
		open_local(&mut app, id, text, Source::Recovered);
		mode(&mut app, Mode::Rendered);
		app
	}

	#[test]
	fn reading_markdown_files_does_not_lock_a_rendered_draft() {
		let dir = tempfile::tempdir().unwrap();
		let mut settings = Settings::default();
		settings.files.markdown_editing = false;
		let mut app = rendered_draft(&dir, settings, "draft");
		app.ui.handle_input(InputEvent::Text("New ".into()));
		assert_eq!(state(&mut app)["text"].as_str().unwrap().trim_end(), "New draft");
	}

	#[test]
	fn markdown_hints_skip_shadowed_bindings_and_modifier_taps_in_drafts() {
		use stencil_editor::markdown::keys::Chord;

		use crate::settings::Binding;

		let dir = tempfile::tempdir().unwrap();
		let settings = Settings {
			keybinds: [
				("ctrl".into(), Binding::One("markdown.move_block_up".into())),
				("f6".into(), Binding::Many(vec!["palette".into(), "markdown.move_block_up".into()])),
				(
					"f7".into(),
					Binding::Many(vec!["editor.select_line".into(), "markdown.move_block_up".into()]),
				),
			]
			.into(),
			..Settings::default()
		};
		let mut app = rendered_draft(&dir, settings, "First\n\nSecond");
		keys::publish(&mut app);
		let root = app.draft.open.as_ref().unwrap().view.root();
		let policy = app.ui.context::<EditorPolicy>(root).unwrap();
		assert_eq!((policy.markdown_keys)(&app.ui, Chord::MoveBlock(false)), "F7");
	}

	/// ⌃G in a shell (no composer, no draft) stays the program's: the
	/// window neither keeps it nor opens anything.
	#[test]
	fn ctrl_g_reaches_a_program_without_a_draft() {
		let dir = tempfile::tempdir().expect("tmp");
		let settings =
			crate::settings::Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let session = crate::session::Session::new(settings, dir.path().to_path_buf(), true);
		let mut app = Tern::new(session);
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		app.ui.update(1000.0);
		let id = app.session.focus_id().expect("a pane");
		let input = app.stage.grid(&app.ui, id).expect("its grid").input();
		app.ui.focus(input);
		let ctrl = Modifiers { secondary: true, ..Modifiers::default() };
		let press = KeyPress::new(Key::Char('g'), ctrl);
		assert!(!applies(&app), "no draft to edit");
		assert!(!crate::view::keys::kept(&app, &press), "the program gets ⌃G");
		toggle(&mut app);
		assert!(!is_open(&app));
	}
}
