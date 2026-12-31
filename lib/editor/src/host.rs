//! The app side of a file view: [`FileHandle`], [`EditorSource`],
//! [`EditorPolicy`], and [`EditorAction`].
//!
//! Ownership follows `stencil-kit`'s `Grid` and `stencil-code`'s `CodeHandle`:
//! the app owns the file's text [`Document`] (lent mutably through
//! [`EditorSource`] / [`EditorData`]), while the mounted view ([`FileView`])
//! lives on its root node inside `stencil_ui::Document`. Synchronous host
//! decisions (opening value editors, lightbox preview, history, Markdown
//! chords, image paste/pick, link resolution) are supplied through
//! [`EditorPolicy`] (`Document::provide`), and requests/notifications leave the
//! view as typed [`EditorAction`]s via `Document::emit`.

use std::{
	cell::RefCell,
	fmt,
	path::{Path, PathBuf},
	rc::Rc,
	sync::Arc,
};

use stencil_code::{CodeData, CodeHandle, Document, Feel, MenuContext, Mode, OpenTarget, Undoable};
use stencil_i18n::tr;
use stencil_icons::AnyIcon;
use stencil_kit::popup::{
	MenuClose, MenuItemSpec, MenuRow, MenuSpec, PopupAction, PopupHandle, PopupPlace, close_menu,
	open_menu,
};
use stencil_textbuf::{ChangeSet, EditKind, Selections, Transaction};
use stencil_thread::Wake;
use stencil_ui::{
	ClipboardData, KeyPress, Modifiers, NodeId,
	placement::Side,
	top_layer::{Anchor, AnchorPlacement, InputTrap, LayerTier},
};

use crate::{FileView, hex::HexHandle, pdf::PdfHandle};

/// The document a file view edits and displays (if any — binary/media views
/// have `None`), lent for the duration of one call by [`EditorSource`].
pub trait EditorData {
	/// Lends the document mutably (or `None` when none is loaded/applicable) to
	/// `f` and returns `true`; `false` when the source is already borrowed or
	/// disconnected.
	fn with_doc(&self, f: &mut dyn FnMut(Option<&mut Document>)) -> bool;
}

impl EditorData for RefCell<Option<Document>> {
	fn with_doc(&self, f: &mut dyn FnMut(Option<&mut Document>)) -> bool {
		let Ok(mut doc) = self.try_borrow_mut() else {
			return false;
		};
		f(doc.as_mut());
		true
	}
}

impl EditorData for RefCell<Document> {
	fn with_doc(&self, f: &mut dyn FnMut(Option<&mut Document>)) -> bool {
		let Ok(mut doc) = self.try_borrow_mut() else {
			return false;
		};
		f(Some(&mut doc));
		true
	}
}

/// A file view's document source ([`EditorData`]).
pub type EditorSource = Rc<dyn EditorData>;

/// Bridges an [`EditorSource`] into `stencil-code`'s [`CodeData`].
pub(crate) struct CodeSourceAdapter(pub EditorSource);

impl CodeData for CodeSourceAdapter {
	fn with_doc(&self, f: &mut dyn FnMut(&mut Document)) -> bool {
		self.0.with_doc(&mut |doc| {
			if let Some(doc) = doc {
				f(doc);
			}
		})
	}
}

/// A mounted file view: the `Copy` handle apps use to reach its state and
/// document. Every call does nothing (or answers `None`) once the root is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileHandle {
	pub(crate) root: NodeId,
}

impl FileHandle {
	/// Mounts a new [`FileView`] under `parent` backed by `source`.
	pub fn mount(
		doc: &mut stencil_ui::Document,
		parent: NodeId,
		kind: stencil_code::Kind,
		mode: Mode,
		rendered: bool,
		source: EditorSource,
	) -> Self {
		FileView::mount(doc, parent, kind, mode, rendered, source)
	}

	/// Wraps an already-mounted root node as a [`FileHandle`].
	#[must_use]
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// The `.ed` file view root node: where [`EditorAction`]s emit and where an
	/// [`EditorPolicy`] provided ([`stencil_ui::Document::provide`]) applies.
	#[must_use]
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// Replaces the document source this file view reads and edits.
	pub fn set_source(self, doc: &mut stencil_ui::Document, source: EditorSource) {
		let Some(view) = doc.state_mut::<FileView>(self.root) else {
			return;
		};
		let code = view.code().map(|h| (h, Rc::clone(&source)));
		let markdown = view.markdown().map(|h| (h, Rc::clone(&source)));
		view.source = source;
		if let Some((code, source)) = code {
			code.set_source(doc, Rc::new(CodeSourceAdapter(source)));
		}
		if let Some((markdown, source)) = markdown {
			markdown.set_source(doc, source);
		}
	}

	/// The view, when mounted and not lent out.
	#[must_use]
	pub fn view(self, doc: &stencil_ui::Document) -> Option<&FileView> {
		doc.state::<FileView>(self.root)
	}

	/// Calls `f` with the UI document and file view without borrowing
	/// [`EditorSource`]. Returns `None` when unmounted or lent out.
	pub fn with_view<R>(
		self,
		doc: &mut stencil_ui::Document,
		f: impl FnOnce(&mut stencil_ui::Document, &mut FileView) -> R,
	) -> Option<R> {
		with_state(doc, self.root, f)
	}

	/// Calls `f` with the UI document, the file view, and its text document (if
	/// loaded). Returns `None` when the view is gone or its source is already
	/// borrowed.
	pub fn with<R>(
		self,
		doc: &mut stencil_ui::Document,
		f: impl FnOnce(&mut stencil_ui::Document, &mut FileView, Option<&mut Document>) -> R,
	) -> Option<R> {
		self.with_view(doc, |ui, view| {
			let source = Rc::clone(&view.source);
			let mut f = Some(f);
			let mut out = None;
			source.with_doc(&mut |data| {
				if let Some(f) = f.take() {
					out = Some(f(ui, view, data));
				}
			});
			out
		})?
	}

	/// [`FileHandle::with`] over `data`, lent directly when the caller already
	/// holds it exclusively. Returns `None` when the view is gone.
	pub fn with_data<R>(
		self,
		doc: &mut stencil_ui::Document,
		data: Option<&mut Document>,
		f: impl FnOnce(&mut stencil_ui::Document, &mut FileView, Option<&mut Document>) -> R,
	) -> Option<R> {
		self.with_view(doc, |ui, view| f(ui, view, data))
	}

	/// Advances one frame of the view's tick; see [`FileView::tick`].
	pub fn tick(self, doc: &mut stencil_ui::Document, now: f64, window: bool) -> bool {
		self
			.with(doc, |ui, view, data| view.tick_with(ui, data, now, window))
			.unwrap_or(false)
	}
}

/// Synchronous host policy and hooks provided at a file view's root (or an
/// ancestor) via [`stencil_ui::Document::provide`].
#[derive(Clone)]
pub struct EditorPolicy {
	/// Whether the host shows mermaid diagrams large
	/// (`EditorAction::ViewDiagram`).
	pub views_diagrams:     bool,
	/// Whether executable metadata cards show "Open in Disassembler".
	pub opens_disassembler: bool,
	/// Whether Markdown code block language menus end with "Add a language…".
	pub adds_languages:     bool,
	/// Whether the host takes comments on rendered documents
	/// ([`EditorAction::Comment`]): a PDF's toolbar and rendered Markdown's
	/// selection bar have Comment, and a box can be drawn on a PDF.
	pub comments:           bool,
	/// Mode toggle shortcut shown in tooltips and the outline legend.
	pub mode_keys:          String,
	/// Save keycaps for file status and Recreate, empty when unbound or
	/// unavailable.
	pub save_keys:
		fn(&stencil_ui::Document, stencil_code::Kind, Mode) -> Vec<std::borrow::Cow<'static, str>>,
	/// Shortcut of the file's location field, empty when unbound or taken in
	/// the mode.
	pub location_keys:      fn(&stencil_ui::Document, Mode) -> String,
	/// Shortcut of Back (`false`) or Forward (`true`) through shown files,
	/// empty when unbound or taken in the mode.
	pub history_keys:       fn(&stencil_ui::Document, Mode, bool) -> String,
	/// Host shortcut claims for the data views, even before focus enters them.
	pub data_keys:          crate::data::KeyClaims,
	/// Window waker handed to background decode/parse workers.
	pub waker:              Option<Rc<dyn Fn(&stencil_ui::Document, NodeId) -> Wake>>,
	/// Opens a scratch editor for a structured string from an outline view.
	pub open_value_editor: Option<
		Rc<dyn Fn(&mut stencil_ui::Document, NodeId, crate::data::outline::ValueDraft) -> bool>,
	>,
	/// Opens an inline image view's picture large (lightbox); `false` toggles
	/// fit ↔ 100% in place.
	pub view_image:         Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId) -> bool>>,
	/// The host's larger view for videos; `None` hides the player's
	/// full-screen button (read when the player mounts).
	pub video_focus:        Option<VideoFocus>,
	/// Goes back (`forward == false`) or forward through shown files.
	pub history:            Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId, bool) -> bool>>,
	/// The rendered Markdown chord `press` presses (defaults to
	/// [`crate::markdown::keys::chord`]).
	pub markdown_chord:
		fn(&stencil_ui::Document, NodeId, &KeyPress) -> Option<crate::markdown::keys::Chord>,
	/// Shortcut shown for a rendered Markdown chord, empty when unbound.
	pub markdown_keys:      fn(&stencil_ui::Document, crate::markdown::keys::Chord) -> String,
	/// Pastes a clipboard image into rendered Markdown (`false` when none).
	pub paste_image:        Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId) -> bool>>,
	/// Offers a file picker for images in rendered Markdown, answered with
	/// [`insert_files_at_caret`](crate::markdown::MarkdownEditor::insert_files_at_caret)
	/// (`false` when there is none: an image whose path the user types goes in).
	pub pick_image:         Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId) -> bool>>,
	/// Whether dropped files may be linked in rendered Markdown, asked before
	/// anything goes in. A host that answers `false` says why itself: nothing of
	/// the drop goes in. It runs while the view is lent out. `None` takes all.
	pub take_files: Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId, &[PathBuf]) -> bool>>,
	/// Resolves a dropped file `path` into the path the document links to, not
	/// escaped.
	pub link_path: Option<Rc<dyn Fn(&stencil_ui::Document, NodeId, &Path) -> Option<String>>>,
	/// Whether `[[` in rendered Markdown lists notes to link: the host
	/// answers [`EditorAction::WikiNotes`] and opens
	/// [`EditorAction::OpenWiki`].
	pub wiki_links:         bool,
	/// Optional host override for opening popup menus (`open_popup` falls back
	/// to `stencil_kit::popup::open_menu` when `None`).
	pub popup:
		Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId, PopupPlace, &MenuSpec) -> PopupHandle>>,
}

fn default_markdown_chord(
	_doc: &stencil_ui::Document,
	_root: NodeId,
	press: &KeyPress,
) -> Option<crate::markdown::keys::Chord> {
	crate::markdown::keys::chord(press)
}

static DEFAULT_MODE_KEYS: std::sync::LazyLock<String> =
	std::sync::LazyLock::new(|| stencil_kit::primary_chord("E"));

pub(crate) fn policy_mode_keys(doc: &stencil_ui::Document, node: NodeId) -> &str {
	doc.context::<EditorPolicy>(node)
		.map_or_else(|| DEFAULT_MODE_KEYS.as_str(), |p| p.mode_keys.as_str())
}

pub(crate) fn default_save_keys(
	_: &stencil_ui::Document,
	_: stencil_code::Kind,
	_: Mode,
) -> Vec<std::borrow::Cow<'static, str>> {
	vec![stencil_kit::keycap("cmd").into(), "S".into()]
}

pub(crate) fn default_location_keys(_: &stencil_ui::Document, _: Mode) -> String {
	stencil_kit::primary_chord("L")
}

/// No keys: without a host, Back and Forward go nowhere.
pub(crate) const fn default_history_keys(_: &stencil_ui::Document, _: Mode, _: bool) -> String {
	String::new()
}

/// The shortcut to show for rendered Markdown `chord` at `node`.
pub(crate) fn policy_markdown_keys(
	doc: &stencil_ui::Document,
	node: NodeId,
	chord: crate::markdown::keys::Chord,
) -> String {
	let keys = doc
		.context::<EditorPolicy>(node)
		.map(|p| p.markdown_keys)
		.unwrap_or(default_markdown_keys);
	keys(doc, chord)
}

pub(crate) fn default_markdown_keys(
	_: &stencil_ui::Document,
	chord: crate::markdown::keys::Chord,
) -> String {
	chord
		.keys()
		.first()
		.map_or_default(|keys| stencil_kit::named_chord(&keys.split('+').collect::<Vec<_>>()))
}

impl Default for EditorPolicy {
	fn default() -> Self {
		Self {
			views_diagrams:     false,
			opens_disassembler: false,
			adds_languages:     false,
			comments:           false,
			mode_keys:          DEFAULT_MODE_KEYS.clone(),
			save_keys:          default_save_keys,
			location_keys:      default_location_keys,
			history_keys:       default_history_keys,
			data_keys:          crate::data::KeyClaims::default(),
			waker:              None,
			open_value_editor:  None,
			view_image:         None,
			video_focus:        None,
			history:            None,
			markdown_chord:     default_markdown_chord,
			markdown_keys:      default_markdown_keys,
			paste_image:        None,
			pick_image:         None,
			take_files:         None,
			link_path:          None,
			wiki_links:         false,
			popup:              None,
		}
	}
}

fn opt_rc_eq<T: ?Sized>(a: &Option<Rc<T>>, b: &Option<Rc<T>>) -> bool {
	match (a, b) {
		(Some(a), Some(b)) => Rc::ptr_eq(a, b),
		(None, None) => true,
		_ => false,
	}
}

impl PartialEq for EditorPolicy {
	fn eq(&self, other: &Self) -> bool {
		self.views_diagrams == other.views_diagrams
			&& self.opens_disassembler == other.opens_disassembler
			&& self.adds_languages == other.adds_languages
			&& self.comments == other.comments
			&& self.mode_keys == other.mode_keys
			&& std::ptr::fn_addr_eq(self.save_keys, other.save_keys)
			&& std::ptr::fn_addr_eq(self.location_keys, other.location_keys)
			&& std::ptr::fn_addr_eq(self.history_keys, other.history_keys)
			&& self.data_keys == other.data_keys
			&& opt_rc_eq(&self.waker, &other.waker)
			&& opt_rc_eq(&self.open_value_editor, &other.open_value_editor)
			&& opt_rc_eq(&self.view_image, &other.view_image)
			&& match (&self.video_focus, &other.video_focus) {
				(Some(a), Some(b)) => a.large == b.large && Rc::ptr_eq(&a.toggle, &b.toggle),
				(a, b) => a.is_none() && b.is_none(),
			}
			&& opt_rc_eq(&self.history, &other.history)
			&& std::ptr::fn_addr_eq(self.markdown_chord, other.markdown_chord)
			&& std::ptr::fn_addr_eq(self.markdown_keys, other.markdown_keys)
			&& opt_rc_eq(&self.paste_image, &other.paste_image)
			&& opt_rc_eq(&self.pick_image, &other.pick_image)
			&& opt_rc_eq(&self.take_files, &other.take_files)
			&& opt_rc_eq(&self.link_path, &other.link_path)
			&& self.wiki_links == other.wiki_links
			&& opt_rc_eq(&self.popup, &other.popup)
	}
}

impl fmt::Debug for EditorPolicy {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("EditorPolicy")
			.field("views_diagrams", &self.views_diagrams)
			.field("opens_disassembler", &self.opens_disassembler)
			.field("adds_languages", &self.adds_languages)
			.field("comments", &self.comments)
			.field("mode_keys", &self.mode_keys)
			.field("data_keys", &self.data_keys)
			.field("waker", &self.waker.is_some())
			.field("open_value_editor", &self.open_value_editor.is_some())
			.field("view_image", &self.view_image.is_some())
			.field("video_focus", &self.video_focus.as_ref().map(|f| f.large))
			.field("history", &self.history.is_some())
			.field("paste_image", &self.paste_image.is_some())
			.field("pick_image", &self.pick_image.is_some())
			.field("take_files", &self.take_files.is_some())
			.field("link_path", &self.link_path.is_some())
			.field("wiki_links", &self.wiki_links)
			.field("popup", &self.popup.is_some())
			.finish_non_exhaustive()
	}
}

/// A host's larger view for an inline video (Tern's lightbox), behind the
/// video player's full-screen button and `f` ([`EditorPolicy::video_focus`]).
#[derive(Clone)]
pub struct VideoFocus {
	/// Whether the player is that larger view: its button goes back.
	pub large:  bool,
	/// Shows the player at the node large (or, from the larger view, back in
	/// place); whether it did.
	pub toggle: Rc<dyn Fn(&mut stencil_ui::Document, NodeId) -> bool>,
}

/// Returns the [`Wake`] from [`EditorPolicy`] at `node`, or `Wake::default()`.
pub(crate) fn policy_waker(doc: &stencil_ui::Document, node: NodeId) -> Wake {
	doc.context::<EditorPolicy>(node)
		.and_then(|p| p.waker.as_ref().map(|f| f(doc, node)))
		.unwrap_or_default()
}

/// Temporarily takes `S` off `root`, passes `(doc, &mut state)` to `f`, and
/// puts `state` back on `root` (as long as `root` is still attached).
pub(crate) fn with_state<S: 'static, R>(
	doc: &mut stencil_ui::Document,
	root: NodeId,
	f: impl FnOnce(&mut stencil_ui::Document, &mut S) -> R,
) -> Option<R> {
	let mut state = doc.take_state::<S>(root)?;
	let out = f(doc, &mut state);
	if doc.contains(root) {
		doc.set_state(root, state);
	}
	Some(out)
}

/// One row of a view's in-document popup menu ([`open_popup`]).
#[derive(Clone)]
pub(crate) enum PopupItem {
	/// A clickable row.
	Row {
		label:    String,
		detail:   Option<String>,
		keys:     Option<String>,
		icon:     Option<AnyIcon>,
		checked:  Option<bool>,
		radio:    bool,
		disabled: bool,
		danger:   bool,
		on_click: Rc<dyn Fn(&mut stencil_ui::Document)>,
	},
	/// A submenu of rows.
	Submenu { label: String, disabled: bool, items: Vec<Self> },
	/// A separator line.
	Separator,
}

#[derive(Clone, Copy)]
struct ActivePopup {
	handle:  PopupHandle,
	invoker: Option<NodeId>,
}

fn build_popup_items(
	doc: &mut stencil_ui::Document,
	home: NodeId,
	items: Vec<PopupItem>,
	actions: &mut Vec<Rc<dyn Fn(&mut stencil_ui::Document)>>,
) -> Vec<MenuItemSpec> {
	items
		.into_iter()
		.map(|item| match item {
			PopupItem::Row {
				label,
				detail,
				keys,
				icon,
				checked,
				radio,
				disabled,
				danger,
				on_click,
			} => {
				let key = actions.len().to_string();
				actions.push(on_click);
				let lead = icon.map(|ic| {
					let holder = doc.create(stencil_ui::Tag::Span);
					doc.append(home, holder);
					stencil_kit::decorative_icon(doc, ic, holder);
					holder
				});
				MenuItemSpec::Row(MenuRow {
					key,
					label,
					detail,
					keys,
					disabled,
					danger,
					checked,
					radio,
					lead,
					..Default::default()
				})
			},
			PopupItem::Submenu { label, disabled, items } => {
				let key = actions.len().to_string();
				actions.push(Rc::new(|_| {}));
				let sub_items = build_popup_items(doc, home, items, actions);
				MenuItemSpec::Submenu {
					row:   MenuRow { key, label, disabled, ..Default::default() },
					items: sub_items,
				}
			},
			PopupItem::Separator => MenuItemSpec::Separator,
		})
		.collect()
}

/// Opens (or toggles closed when clicking the same `invoker`) a Document-native
/// popup menu anchored at viewport `(x, y)` under `owner`.
pub(crate) fn open_popup(
	doc: &mut stencil_ui::Document,
	owner: NodeId,
	x: f32,
	y: f32,
	invoker: Option<NodeId>,
	items: Vec<PopupItem>,
) -> Option<PopupHandle> {
	if let Some(active) = doc.take_state::<ActivePopup>(owner) {
		let same = invoker.is_some() && active.invoker == invoker;
		if active.handle.is_open(doc) {
			close_menu(doc, active.handle.root, None, MenuClose::Silent);
			if same {
				return None;
			}
		}
	}
	let home = doc.body();
	let mut actions = Vec::new();
	let spec = MenuSpec {
		items: build_popup_items(doc, home, items, &mut actions),
		highlight_first: false,
		..Default::default()
	};
	let place = PopupPlace {
		owner,
		home,
		tier: LayerTier::Menu,
		trap: InputTrap::None,
		place: Some(AnchorPlacement {
			anchor: Anchor::Point([x, y].into()),
			prefer: Side::Below,
			gap:    0.0,
			margin: 8.0,
		}),
		invoker,
		confine: None,
	};
	let custom = doc
		.context::<EditorPolicy>(owner)
		.and_then(|p| p.popup.clone());
	let handle = if let Some(open) = custom {
		open(doc, owner, place, &spec)
	} else {
		open_menu(doc, place, &spec)
	};
	let pop_root = handle.root;
	let actions = Rc::new(actions);
	doc.set_state(owner, ActivePopup { handle, invoker });
	doc.on_action::<PopupAction>(pop_root, move |doc, action| {
		match action {
			PopupAction::Menu(key) => {
				if let Ok(i) = key.parse::<usize>()
					&& let Some(f) = actions.get(i)
				{
					f(doc);
				}
			},
			PopupAction::MenuClosed => {
				if doc
					.state::<ActivePopup>(owner)
					.is_some_and(|a| a.handle.root == pop_root)
				{
					let _ = doc.take_state::<ActivePopup>(owner);
				}
			},
			_ => {},
		}
		true
	});
	Some(handle)
}

/// What an editor or file view reports to its host, emitted from its root
/// ([`stencil_ui::Document::emit`]; receive via
/// [`stencil_ui::Document::receive_action`] on [`FileHandle::root`] or a
/// standalone view's root).
#[derive(Clone, Debug, PartialEq)]
pub enum EditorAction {
	/// Saves the document (`version` to write; `as_path` / `ask` for Save As).
	Save(SaveRequest),
	/// Switches or persists the view's mode.
	Mode(Mode),
	/// A toolbar, bar, card, or menu action (`FileAction`).
	File(FileAction),
	/// A local edit was applied to the document (by Markdown, data, or table
	/// views).
	Edited(Transaction),
	/// The carets or selections changed.
	SelectionChanged,
	/// The carets changed without a user move (an edit's own echo or a
	/// deferred reveal): sync host facts without cancelling predictions.
	SelectionSynced,
	/// Opens a link or path clicked in a view.
	Open {
		/// What to open.
		target: OpenTarget,
		/// Modifiers held at the click.
		mods:   Modifiers,
	},
	/// Opens the note a `[[wikilink]]` names, as written (`target`, any
	/// `#heading` included), creating it if the user agrees when there is
	/// none; ⌘-clicked, or clicked while read-only (`beside`: ⌥ held).
	OpenWiki {
		/// What the link names.
		target: String,
		/// Open beside.
		beside: bool,
	},
	/// The wikilink palette opened: send the notes a link can name
	/// ([`crate::markdown::MarkdownEditor::set_wiki_notes`]).
	WikiNotes,
	/// Comments on the selected text, or the passage picked in a PDF
	/// ([`crate::PdfView::passage`]).
	Comment,
	/// Opens the comment whose mark was clicked ([`crate::PdfMark::id`]).
	OpenComment(u64),
	/// Opens the context menu at viewport `(x, y)`.
	Menu {
		/// Viewport x.
		x:  f32,
		/// Viewport y.
		y:  f32,
		/// Context under the pointer.
		at: MenuContext,
	},
	/// Plays a haptic feel for a meaningful moment.
	Feel(Feel),
	/// A bulk edit that the host offers to undo.
	Undoable(Undoable),
	/// Copies plain text to the clipboard.
	CopyText(String),
	/// Copies rendered pixels or SVG data to the clipboard.
	CopyImage(ClipboardData),
	/// Requests decoded bytes for asset `path` (e.g. a Markdown image).
	Asset(String),
	/// Opens mermaid diagram `source` large.
	ViewDiagram(String),
	/// Opens the host's flow for adding a syntax highlighting language.
	AddLanguage,
	/// Selects or appends record `index` in a touch CSV table (`0` = columns).
	Record(usize),
	/// Clicked a location breadcrumb (`crumb`).
	Crumb {
		/// Which crumb was clicked.
		at:   Crumb,
		/// Its button node.
		node: NodeId,
	},
	/// The view took focus or a pointer press.
	Activate,
	/// Keyboard focus left the view.
	FocusLeft,
	/// Context-menu Paste was chosen; read and deliver clipboard contents.
	RequestPaste,
	/// Opens an extracted attachment (`name`, `bytes`).
	OpenAttachment {
		/// File name.
		name:  String,
		/// Raw contents.
		bytes: Arc<[u8]>,
	},
	/// Runs package script `script` (`command`) in a terminal beside the block.
	RunScript {
		/// Script name.
		script:  String,
		/// Command string.
		command: String,
		/// Working directory.
		cwd:     PathBuf,
	},
	/// Runs a one-off `command` in a terminal beside the block.
	RunCommand {
		/// Command string.
		command: String,
		/// Working directory.
		cwd:     PathBuf,
	},
	/// Opens `path` beside the block, revealing key path `key`.
	OpenBeside {
		/// Target file path.
		path: PathBuf,
		/// Structured key path to reveal.
		key:  Vec<String>,
	},
	/// Opens external URL `url`.
	OpenUrl(String),
	/// Checks relative path `rel` against ignore/attribute rules.
	CheckPath(String),
	/// Fetches tags for GitHub Actions repository `repo`.
	ActionTags(String),
	/// Executes git operation `op` for a rules file.
	GitOp(GitOp),
}

/// A git operation a rules view asks of the host ([`EditorAction::GitOp`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitOp {
	/// Stop tracking these paths, keeping the files (`git rm --cached`):
	/// "N files tracked" under an ignore rule.
	Untrack(Vec<String>),
	/// Store files matching the pattern in Git LFS (`git lfs track`).
	LfsTrack(String),
	/// Stop storing files matching the pattern in Git LFS.
	LfsUntrack(String),
}

/// A crumb of a file view's location ([`EditorAction::Crumb`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crumb {
	/// The `i`th folder of [`crate::Status::crumbs`], outermost first.
	Folder(usize),
	/// The file's own name.
	File,
}

/// A save the user asked for ([`EditorAction::Save`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveRequest {
	/// The document version to write.
	pub version: u64,
	/// Save As: the new path.
	pub as_path: Option<PathBuf>,
	/// Save As without a path yet: ask for one (the save dialog, or the
	/// location field for remote files).
	pub ask:     bool,
}

/// One row of a file menu the host shows: the `⋯` menu and the encoding and
/// line-ending menus.
///
/// The host builds its menu from these, with the keys its keymap gives the
/// rows' actions, and hands a chosen row's [`FileAction`] back to
/// [`EditorAction::File`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuEntry {
	/// The label.
	pub label:   String,
	/// What choosing it does; `None` for a separator.
	pub action:  Option<FileAction>,
	/// A check mark (the current encoding or line ending).
	pub checked: bool,
	/// One of a group of exclusive choices (`checked` is the chosen one):
	/// a radio row.
	pub radio:   bool,
	/// It can be chosen now (a disabled row shows grayed).
	pub enabled: bool,
	/// A submenu's rows (`action` is then `None`).
	pub sub:     Vec<Self>,
}

impl MenuEntry {
	/// A row running `action`.
	pub fn new(label: impl Into<String>, action: FileAction) -> Self {
		Self {
			label:   label.into(),
			action:  Some(action),
			checked: false,
			radio:   false,
			enabled: true,
			sub:     Vec::new(),
		}
	}

	/// A submenu of `rows`.
	pub fn submenu(label: impl Into<String>, rows: Vec<Self>) -> Self {
		Self {
			label:   label.into(),
			action:  None,
			checked: false,
			radio:   false,
			enabled: true,
			sub:     rows,
		}
	}

	/// A separator.
	pub const fn separator() -> Self {
		Self {
			label:   String::new(),
			action:  None,
			checked: false,
			radio:   false,
			enabled: true,
			sub:     Vec::new(),
		}
	}

	/// Whether it is a separator.
	pub const fn is_separator(&self) -> bool {
		self.action.is_none() && self.sub.is_empty()
	}

	/// With a check mark when `on`.
	#[must_use]
	pub const fn checked(mut self, on: bool) -> Self {
		self.checked = on;
		self
	}

	/// A radio row, chosen when `on`.
	#[must_use]
	pub const fn radio(mut self, on: bool) -> Self {
		self.radio = true;
		self.checked = on;
		self
	}

	/// Grayed out unless `on`.
	#[must_use]
	pub const fn enabled(mut self, on: bool) -> Self {
		self.enabled = on;
		self
	}
}

/// The encodings a reopen offers, the current one (`current`) checked.
pub fn encoding_entries(
	current: Option<&'static stencil_textbuf::encoding::Encoding>,
) -> Vec<MenuEntry> {
	crate::file::ENCODINGS
		.iter()
		.map(|&(label, key)| {
			let on = current.is_some_and(|c| c.name().eq_ignore_ascii_case(label));
			MenuEntry::new(tr!(key), FileAction::ReopenWith(label)).checked(on)
		})
		.collect()
}

/// The line endings a convert offers, the current style checked.
pub fn line_ending_entries(current: Option<stencil_textbuf::encoding::Eol>) -> Vec<MenuEntry> {
	use stencil_textbuf::encoding::Eol;
	[(Eol::Lf, tr!("file_encoding.lf")), (Eol::CrLf, tr!("file_encoding.crlf"))]
		.into_iter()
		.map(|(eol, label)| {
			MenuEntry::new(label, FileAction::LineEndings(eol)).checked(current == Some(eol))
		})
		.collect()
}

/// An item of a file block's context menu ([`context_command`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextCommand {
	/// Cut the selection.
	Cut,
	/// Copy the selection.
	Copy,
	/// Copy the selection's Markdown as text (rendered Markdown; elsewhere
	/// Copy).
	CopyMarkdown,
	/// Paste at the carets.
	Paste,
	/// Select everything.
	SelectAll,
	/// Put the selection into the find bar's query.
	FindSelection,
	/// Copy the image (in rendered Markdown: the diagram under the
	/// pointer).
	CopyImage,
	/// Copy the mermaid source of the diagram under the pointer.
	CopySource,
	/// Copy the color under the pointer.
	CopyColor,
}

/// Runs context-menu item `what` on file block `root`'s shown view.
pub fn context_command(doc: &mut stencil_ui::Document, root: NodeId, what: ContextCommand) {
	use stencil_ui::EditCommand;
	let Some((mode, is_markup, code_root, hex_root, pdf_root, video_root, media_root, md_root)) =
		FileHandle::from_root(root).with_view(doc, |doc, view| {
			view.focus(doc);
			(
				view.mode(),
				view.kind() == stencil_code::Kind::Markup,
				view.code().map(CodeHandle::root),
				view.hex().map(HexHandle::root),
				view.pdf().map(PdfHandle::root),
				view.video_root(),
				view.media_root(),
				view.markdown_root(),
			)
		})
	else {
		return;
	};
	match (mode, what) {
		(Mode::Rendered, ContextCommand::CopyImage | ContextCommand::CopySource) if !is_markup => {
			if let Some(md) = md_root {
				crate::markdown::menu_diagram(doc, md, what == ContextCommand::CopySource);
			}
		},
		(Mode::Video, ContextCommand::CopyImage) => {
			if let Some(video) = video_root {
				crate::av::copy_video_frame(doc, video);
			}
		},
		(_, ContextCommand::CopyImage) => {
			if let Some(media) = media_root {
				crate::media::copy_image(doc, media);
			}
		},
		(_, ContextCommand::CopySource) => {},
		(Mode::Rendered, ContextCommand::CopyMarkdown) if !is_markup => {
			if let Some(md) = md_root {
				crate::markdown::menu_copy_markdown(doc, md);
			}
		},
		(_, ContextCommand::CopyColor) => {
			if let Some(media) = media_root {
				crate::media::copy_color(doc, media);
			}
		},
		(Mode::Hex, ContextCommand::Copy | ContextCommand::CopyMarkdown | ContextCommand::Cut) => {
			if let Some(hex) = hex_root {
				HexHandle::from_root(hex).with(doc, |doc, hex| hex.copy(doc));
			}
		},
		(Mode::Hex, ContextCommand::SelectAll) => {
			if let Some(hex) = hex_root {
				HexHandle::from_root(hex).with(doc, |doc, hex| hex.select_all(doc));
			}
		},
		(Mode::Hex, _) => {},
		(Mode::Pdf, ContextCommand::Copy | ContextCommand::CopyMarkdown | ContextCommand::Cut) => {
			if let Some(pdf) = pdf_root {
				PdfHandle::from_root(pdf).with(doc, |doc, pdf| pdf.copy(doc));
			}
		},
		(Mode::Pdf, ContextCommand::SelectAll) => {
			if let Some(pdf) = pdf_root {
				PdfHandle::from_root(pdf).with(doc, |doc, pdf| pdf.select_all(doc));
			}
		},
		(Mode::Pdf, ContextCommand::FindSelection) => {
			if let Some(pdf) = pdf_root {
				PdfHandle::from_root(pdf).with(doc, |doc, pdf| pdf.use_selection_for_find(doc));
			}
		},
		(Mode::Pdf, _) => {},
		(Mode::Slides, _) => {},
		(Mode::Font, _) => {},
		(Mode::Audio | Mode::Video, _) => {},
		(Mode::Rendered, ContextCommand::FindSelection) if !is_markup => {
			if let Some(md) = md_root {
				crate::markdown::find::use_selection(doc, md);
			}
		},
		(Mode::Rendered, _) if is_markup => {},
		(_, ContextCommand::FindSelection) => {
			if let Some(code) = code_root {
				FileHandle::from_root(root).with(doc, |ui, _, data| {
					if let Some(data) = data {
						CodeHandle::from_root(code).with_data(ui, data, |ui, v, d| {
							v.use_selection_for_find(ui, d);
						});
					}
				});
			}
		},
		(_, ContextCommand::Paste) => {
			doc.emit(root, EditorAction::RequestPaste);
		},
		(
			_,
			ContextCommand::Cut
			| ContextCommand::Copy
			| ContextCommand::CopyMarkdown
			| ContextCommand::SelectAll,
		) => {
			let cmd = match what {
				ContextCommand::Cut => EditCommand::Cut,
				ContextCommand::Copy | ContextCommand::CopyMarkdown => EditCommand::Copy,
				_ => EditCommand::SelectAll,
			};
			if mode == Mode::Rendered {
				if let Some(md) = md_root {
					crate::markdown::menu_command(doc, md, cmd);
				}
			} else if let Some(code) = code_root {
				CodeHandle::from_root(code).command(doc, cmd);
			}
		},
	}
}

/// A button of the file view that only the app can carry out
/// ([`EditorAction::File`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAction {
	/// Conflict bar: compare the disk version with the buffer.
	Compare,
	/// Conflict bar: keep the buffer, overwrite on the next save.
	KeepMine,
	/// Conflict bar: replace the buffer with the disk version (undoable).
	UseDisk,
	/// Deleted bar: save to recreate the file.
	Recreate,
	/// Close the block.
	Close,
	/// Discard restored unsaved changes.
	Discard,
	/// Reveal the file in the file manager.
	Reveal,
	/// Open the file in the system's default app.
	OpenOutside,
	/// Retry the failed load or save.
	Retry,
	/// Save As….
	SaveAs,
	/// Reopen with the encoding of this `encoding_rs` label.
	ReopenWith(&'static str),
	/// Show the file in the hex view.
	ViewAsHex,
	/// Open an executable binary in the host's native disassembler workspace.
	OpenInDisassembler,
	/// Show a binary file as text anyway.
	ViewAsText,
	/// Save (⌘S from the `⋯` menu).
	Save,
	/// Revert to the saved file (an undoable edit).
	Revert,
	/// Turn soft wrap on or off for the file's kind (persisted by the app).
	ToggleWrap,
	/// Copy the file's absolute path.
	CopyPath,
	/// Copy the file's path relative to the block's working directory or
	/// repository.
	CopyRelativePath,
	/// Create the missing parent folders, then save.
	CreateFolders,
	/// Convert every line break to this style (one undoable edit; Enter
	/// inserts it from now on): [`crate::file::convert_eol`].
	LineEndings(stencil_textbuf::encoding::Eol),
	/// Copy the whole text as Markdown (a note's `⋯` menu).
	CopyAsMarkdown,
	/// Show the file in this mode (the `⋯` menu's mode rows).
	Show(Mode),
	/// The shown view's facts (a phone's `ⓘ`: a sheet of what the image
	/// or model is).
	Info,
	/// Hand the file to the system's share sheet (a phone's Open in…, Save
	/// to Files).
	Share,
	/// Every merge conflict is resolved: save the file, stage it and go
	/// back (a phone's `✓ Stage Resolved`).
	StageResolved,
}

impl FileAction {
	/// The `⋯` menu action's stable id (`wrap`, `view-hex`, `eol:lf`), as
	/// scenarios name it.
	pub fn menu_id(self) -> String {
		use stencil_textbuf::encoding::Eol;
		let id = match self {
			Self::Compare => "compare",
			Self::KeepMine => "keep-mine",
			Self::UseDisk => "use-disk",
			Self::Recreate => "recreate",
			Self::Close => "close",
			Self::Discard => "discard",
			Self::Reveal => "reveal",
			Self::OpenOutside => "open-outside",
			Self::Retry => "retry",
			Self::SaveAs => "save-as",
			Self::ReopenWith(label) => return format!("reopen:{label}"),
			Self::ViewAsHex => "view-hex",
			Self::OpenInDisassembler => "open-disassembler",
			Self::ViewAsText => "view-text",
			Self::Save => "save",
			Self::Revert => "revert",
			Self::ToggleWrap => "wrap",
			Self::CopyPath => "copy-path",
			Self::CopyRelativePath => "copy-relative-path",
			Self::CreateFolders => "create-folders",
			Self::CopyAsMarkdown => "copy-markdown",
			Self::Info => "info",
			Self::Share => "share",
			Self::StageResolved => "stage-resolved",
			Self::Show(mode) => return format!("mode:{}", mode.name()),
			Self::LineEndings(Eol::CrLf) => "eol:crlf",
			Self::LineEndings(Eol::Cr) => "eol:cr",
			Self::LineEndings(_) => "eol:lf",
		};
		id.to_owned()
	}

	/// The action a [`FileAction::menu_id`] names.
	pub fn from_menu_id(id: &str) -> Option<Self> {
		use stencil_textbuf::encoding::Eol;
		if let Some(mode) = id.strip_prefix("mode:") {
			return Mode::parse(mode).map(Self::Show);
		}
		if let Some(label) = id.strip_prefix("reopen:") {
			return crate::file::ENCODINGS
				.iter()
				.find(|(l, _)| *l == label)
				.map(|&(l, _)| Self::ReopenWith(l));
		}
		Some(match id {
			"compare" => Self::Compare,
			"keep-mine" => Self::KeepMine,
			"use-disk" => Self::UseDisk,
			"recreate" => Self::Recreate,
			"close" => Self::Close,
			"discard" => Self::Discard,
			"reveal" => Self::Reveal,
			"open-outside" => Self::OpenOutside,
			"retry" => Self::Retry,
			"save-as" => Self::SaveAs,
			"view-hex" => Self::ViewAsHex,
			"open-disassembler" => Self::OpenInDisassembler,
			"view-text" => Self::ViewAsText,
			"save" => Self::Save,
			"revert" => Self::Revert,
			"wrap" => Self::ToggleWrap,
			"copy-path" => Self::CopyPath,
			"copy-relative-path" => Self::CopyRelativePath,
			"create-folders" => Self::CreateFolders,
			"copy-markdown" => Self::CopyAsMarkdown,
			"stage-resolved" => Self::StageResolved,
			"eol:lf" => Self::LineEndings(Eol::Lf),
			"eol:crlf" => Self::LineEndings(Eol::CrLf),
			"eol:cr" => Self::LineEndings(Eol::Cr),
			_ => return None,
		})
	}
}

/// Applies `changes` to file block `root`'s document as one undo group.
///
/// The changes are made by the host or the file view (line-ending
/// conversion, trimming at save, "Take disk"): the block's code view's
/// selections map through it, the views follow, and [`EditorAction::Edited`] /
/// [`EditorAction::SelectionSynced`] emit from `root`.
pub fn apply_edit(
	doc: &mut stencil_ui::Document,
	root: NodeId,
	changes: ChangeSet,
	kind: EditKind,
) {
	let tx = FileHandle::from_root(root)
		.with(doc, |ui, view, data| {
			let data = data?;
			let now = ui.now;
			let code = view.code();
			let before = code
				.and_then(|c| c.with_view(ui, |_, v| v.selections().clone()))
				.unwrap_or_else(|| Selections::caret(0));
			let after = before.mapped(&changes);
			let tx = Transaction { changes, before, after, kind, at_ms: now };
			match code {
				Some(code) => {
					code.with_data(ui, data, |ui, v, d| v.apply(ui, d, &tx));
				},
				None => data.apply(&tx),
			}
			// A data view shows the edit now: the host re-shows a block only
			// when its dirty state flips.
			if matches!(view.mode(), Mode::Outline | Mode::Form | Mode::Packages | Mode::Rules) {
				view.show(ui, Some(data));
			}
			Some(tx)
		})
		.flatten();
	if let Some(tx) = tx {
		doc.emit(root, EditorAction::Edited(tx));
		doc.emit(root, EditorAction::SelectionSynced);
	}
}
