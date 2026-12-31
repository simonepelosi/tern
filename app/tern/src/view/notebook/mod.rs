//! Notebook blocks: a pane holding a Jupyter notebook (`.ipynb`) the way
//! Jupyter Notebook and `JupyterLab` do — cells edited in place and run
//! against a Python kernel — among the terminals.
//!
//! The session keeps what a block is ([`NotebookBlock`]: the file, the
//! interpreter chosen for it, the right sheet); every window mounting one
//! owns the rest: the cells as loaded from disk ([`model::Model`]: one
//! editor document per cell, the outputs, the selection, the cell undo
//! stack), the kernel ([`kernel::Runner`], a plain `python` running
//! Tern's own stdlib kernel, started on the first run) and the views.
//! Closing the block, its tab or the window with unsaved changes asks Save
//! / Don't Save / Cancel ([`guard_close`]); its kernel ends with its view.
//!
//! ```text
//! .tn-pane.notebook
//!   .tn-body
//!     .tn-nb
//!       .nb-bar    [py] dir/name ●  + ✂ ⧉ ▤ ↑ ↓ ▶ ■ ⟲ ⏩ [Code ▾]  (● Python 3.14 · .venv) ⋯
//!       .nb-main
//!         .nb-scroll     the cells (.nb-cells, see `cells`), the "+ Code + Markdown" end
//!         .nb-sheet      the right sheet (Contents, Properties, Variables, Help), resizable
//!       .nb-state        loading and error cards over the rest
//! ```
//!
//! **Modes.** Command mode: no cell editor has focus (the cell list does),
//! the selected cells take Jupyter's single-letter keys
//! (`crate::view::keymap::notebook`). Edit mode: a cell's editor has focus;
//! Esc goes back, ↑ on its first line and ↓ on its last move to the
//! neighbour cell's editor, ⇧⏎ ⌃⏎ ⌥⏎ ⌘⏎ run. Jupyter's double presses
//! (D,D I,I 0,0) arm on the first press and run on a second within
//! [`TWICE_MS`]: the keymap's `>` sequences would make their first key a
//! global prefix, stalling a plain `d` typed into a terminal.
//!
//! **Editors.** Every code cell keeps an inline code view (its rows
//! virtualized, so long cells cost what shows); markdown and raw cells
//! mount one while edited and otherwise show rendered markdown or their
//! text. The `EditorHost` callbacks reach a cell's view through its editor
//! id ([`code_id`]: the block and the cell's key under the top two bits).

#[cfg(native)]
pub(crate) mod api;
pub mod output;
#[cfg(native)]
pub mod world;

mod cells;
mod complete;
mod contents;
mod drag;
mod find;
mod help;
mod inspect;
mod io;
mod kernel;
mod model;
mod next_input;
mod ops;
mod phone;
mod properties;
mod sheets;
mod variables;
mod views;

use std::{
	borrow::Cow,
	collections::HashMap,
	path::{Path, PathBuf},
	rc::Rc,
};

use stencil_code::{CodeAction, CodeHandle, CodePolicy};
use stencil_i18n::tr;
use stencil_kit::{
	Empty, EmptyKind, EmptySkin, MenuChild, MenuItem, Segmented, SegmentedAction, Select,
	SelectAction,
};
use stencil_notebook::{CellKind, store::Export};
use stencil_ui::{
	Document, Event, EventKind, Key, NodeId, PointerButton, RetainedComponent, Tag, css::Length,
	sheet, ui,
};
use tern_icons::Icon;

pub(crate) use self::io::reattach;
pub use self::io::{new_notebook, open_dialog};
use self::{
	keymap_notebook::{Mode, Twice},
	model::{Model, Run},
	views::Views,
};
/// The keymap's notebook module, by a name that reads here.
use super::keymap::notebook as keymap_notebook;
use super::{
	ShellMode, Tern, guard,
	keymap::{self, NotebookChord},
	menus,
	services::Capability,
};
use crate::{
	session::{
		Pane,
		file::{FileRef, Where},
		hosts::{self, HostId},
		notebook::{MAX_SHEET_WIDTH, MIN_SHEET_WIDTH, NotebookBlock, Sheet},
	},
	settings::DEFAULT_FONT,
};

/// How long a double press's second press may wait (ms).
pub const TWICE_MS: f64 = 500.0;

/// Bits of an editor id holding the block's index
/// ([`crate::view::editor_block_index`]; the cell key sits above them).
const CODE_BLOCK_BITS: u32 = 40;

/// The most cell keys an editor id holds.
const CODE_KEYS: u32 = 1 << 22;

/// Smallest and largest notebook text sizes (px).
const FONT_RANGE: (u16, u16) = (9, 28);

/// The window's side of every notebook block: the wake kernels report
/// through, the outputs' image cache and the cell clipboard.
#[derive(Default)]
pub struct Notebooks {
	/// The window's wake (`Doc::waker`).
	wake:        stencil_thread::Wake,
	/// Decoded output and markdown images, shared by every block.
	pub images:  output::Images,
	/// Cells copied or cut (pasted with V), with the text the system
	/// clipboard got for them.
	clip:        Option<(Vec<stencil_notebook::Cell>, String)>,
	/// Where V or ⇧V pastes once the clipboard was read.
	paste_at:    Option<(u64, ops::Place)>,
	/// A close goes on after its question was answered.
	continuing:  bool,
	/// The folder dialogs used last, on its host.
	last_dir:    Option<FileRef>,
	/// Exports writing on workers: the file and its result.
	exports:     Vec<(PathBuf, flume::Receiver<std::io::Result<()>>)>,
	/// Each other host's session for one-off asks (interpreters, exports,
	/// removals, names), opened on the first.
	hosts:       HashMap<HostId, crate::daemon::client::NotebookSession>,
	/// The host asks waiting for answers, by ticket.
	tickets:     HashMap<u64, io::HostAsk>,
	/// The last ticket given.
	ticket:      u64,
	/// A close or quit waiting for these blocks' saves to end.
	after_saves: Option<(Vec<u64>, io::Then)>,
}

impl Notebooks {
	/// Hands the window's wake to the kernels and the image cache.
	pub fn set_wake(&mut self, wake: stencil_thread::Wake) {
		self.images.set_wake(wake.clone());
		self.wake = wake;
	}

	/// The wake for worker threads (a no-op before the window gave one).
	#[cfg(desktop)]
	fn wake(&self) -> stencil_thread::Wake {
		self.wake.clone()
	}
}

/// Where a block's notebook stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
	/// Not read yet.
	Loading,
	/// Loaded: the cells show.
	Ready,
	/// The file couldn't be read or parsed: the message.
	Failed(String),
}

/// One notebook block's mounted view.
pub struct NotebookView {
	/// The block.
	pub id:      u64,
	/// `.tn-nb` ([`NotebookPane`] root).
	root:        NodeId,
	/// The cells, once loaded.
	pub model:   Option<Model>,
	/// Where the file stands.
	pub phase:   Phase,
	/// The file as a block document, once opened (`None`: untitled).
	file:        Option<io::File>,
	/// A question about the file changing on disk is open.
	asking_disk: bool,
	/// The kernel.
	pub kernel:  kernel::Runner,
	/// The cells' views, by key.
	views:       Views,
	/// The folds of the cells' collapsed headings.
	folds:       ops::FoldCache,
	/// The text size ⌘+ ⌘− set in this block (px; `None`: the font size,
	/// followed as it changes).
	font:        Option<u16>,
	/// A double press's first press and when.
	twice:       Option<(Twice, f64)>,
	/// When the next autosave is due (document ms).
	autosave_at: Option<f64>,
	/// Closing was settled (saved, or its loss accepted) for the notebook at
	/// this [`Model::stamp`]: editing it asks again.
	let_go:      Option<u64>,
	/// A close waits on this block's question.
	closing:     Option<io::Then>,
	/// A gutter drag.
	drag:        Option<drag::Drag>,
	/// The sheet grip's drag: pointer x and width at the press.
	grip:        Option<(f32, f32)>,
	/// Where keyboard focus goes after the next sync (a command moved
	/// between modes or cells).
	refocus:     Option<Focus>,
	/// The active cell scrolls into view after the next sync.
	reveal:      bool,
	/// Find & replace across the cells.
	find:        find::Find,
	/// The right sheet's panes.
	sheets:      sheets::Sheets,
	/// Kernel completion in the edited cell.
	complete:    complete::Completer,
	/// The ⇧⇥ inspection tooltip.
	tip:         inspect::Tooltip,
	/// The Help sheet.
	help:        help::Help,
	/// The phone's chips, action pill, key row and inspector sheet.
	phone:       phone::Phone,
}

/// Where keyboard focus goes after a sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
	/// The cell list (command mode).
	List,
	/// Cell `key`'s editor (edit mode), its caret placed so.
	Editor(u32, Caret),
}

/// Where an editor taking focus puts its caret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caret {
	/// Where it was.
	Keep,
	/// At the start (coming from above).
	Start,
	/// At the end (coming from below).
	End,
}

/// The block identity inherited by the pane's cells.
#[derive(Clone, Copy, PartialEq, Eq)]
struct NotebookId(u64);

/// Props rendered by [`NotebookPane`].
struct NotebookProps {
	id:    u64,
	name:  String,
	dir:   String,
	loc:   String,
	dirty: bool,
	phase: Phase,
	chip:  (kernel::Chip, String, String),
	kind:  Option<CellKind>,
	busy:  bool,
	sheet: (Option<Sheet>, u16),
	empty: bool,
	font:  u16,
	note:  Option<(String, String)>,
}

const NOTEBOOK: stencil_ui::Sheet = sheet!("../../../styles/notebook.css");
const OUTPUT: stencil_ui::Sheet = sheet!("../../../styles/notebook-output.css");
const PHONE: stencil_ui::Sheet = sheet!("../../../styles/notebook-phone.css");

/// An immediate slot in the retained template. Never search another cell's
/// subtree.
fn slot(doc: &Document, parent: NodeId, class: &str) -> NodeId {
	doc.children(parent)
		.iter()
		.copied()
		.find(|&node| doc.has_class(node, class))
		.expect("notebook template slot")
}

/// Actions emitted by [`NotebookPane`] and notebook timers/subviews.
#[derive(Clone, Copy, Debug)]
pub(super) enum NotebookAction {
	Chord(NotebookChord),
	SetKind(CellKind),
	ChipMenu(NodeId),
	MoreMenu(NodeId),
	ToggleSheet(Sheet),
	SetSheet(Option<Sheet>),
	Append(CellKind),
	Retry,
	OpenAnother,
	PageScrolled,
	GripDown { x: f32, grip: NodeId },
	GripMove(f32),
	GripUp(NodeId),
	Autosave,
	Complete(u64),
	HelpFollow(u64),
}

/// Retained chrome and slots of one notebook block.
struct NotebookPane;

/// The accessible label for a toolbar chord (dropping trailing ellipsis).
fn chord_aria(chord: NotebookChord) -> Cow<'static, str> {
	match chord.label() {
		Cow::Borrowed(text) => Cow::Borrowed(text.trim_end_matches('…')),
		Cow::Owned(mut text) => {
			text.truncate(text.trim_end_matches('…').len());
			Cow::Owned(text)
		},
	}
}

impl RetainedComponent for NotebookPane {
	type Action = NotebookAction;
	type Props<'a> = NotebookProps;
	type State = NotebookProps;

	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> =
		Some(("tn-notebook", &NOTEBOOK));
	const SKINS: &'static [stencil_ui::Sheet] = &[OUTPUT, super::block_pill::BLOCK_PILL, PHONE];

	fn mount(doc: &mut Document, parent: NodeId, props: NotebookProps) -> (NodeId, NotebookProps) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		doc.provide(root, NotebookId(props.id));
		doc.provide(root, AssistState::default());
		doc.provide(root, notebook_code_policy());
		(root, props)
	}

	fn slot(doc: &Document, root: NodeId, _: &NotebookProps) -> NodeId {
		slot(doc, Self::scroll(doc, root), "nb-cells")
	}

	fn patch(_: &mut Document, _: NodeId, state: &mut NotebookProps, props: NotebookProps) {
		*state = props;
	}

	fn render(doc: &mut Document, root: NodeId, props: &mut NotebookProps) {
		let on_phone = doc
			.use_context::<ShellMode>(root)
			.is_some_and(|mode| mode.phone);
		let ready = props.phase == Phase::Ready;
		let run_on = ready && !props.empty;
		let stop_on = props.busy;
		let (chip_state, chip_label, chip_title) = &props.chip;
		let chip_aria =
			tr!("blocks.notebook.kernel_title", title = stencil_i18n::Arg::display(chip_title));
		let mut kind_sel = Select::default()
			.options(kind_options())
			.placeholder("—")
			.label(tr!("blocks.notebook.cell_type"))
			.sm(true);
		if let Some(kind) = props.kind {
			kind_sel = kind_sel.value(kind_key(kind).to_owned());
		}
		let sheet_seg = Segmented::default()
			.options(
				Sheet::ALL
					.iter()
					.map(|s| (s.code().to_owned(), s.label().to_owned()))
					.collect(),
			)
			.value(props.sheet.0.unwrap_or(Sheet::Contents).code());
		let (note_title, note_detail) = match &props.note {
			Some((t, d)) => (t.as_str(), d.as_str()),
			None => ("", ""),
		};
		let mut empty_node = None;
		let mut loading_node = None;
		let mut failed_node = None;
		let aria_nb =
			tr!("blocks.notebook.notebook_name", name = stencil_i18n::Arg::display(&props.name));
		let active_sheet = props.sheet.0;
		ui!(patch doc, root =>
			<div class="tn-nb" role="region" aria-label={aria_nb}
				class:sheeted={active_sheet.is_some()}
				class:empty={ready && props.empty}
				class:noted={props.phase != Phase::Ready}>
				<div class="nb-bar" aria-label={tr!("blocks.notebook.notebook")}>
					<span class="nb-ic" aria-hidden="true"><i:app-python/></span>
					<span class="nb-loc" title={props.loc.as_str()}>
						<span class="nb-dir">{props.dir.as_str()}</span>
						<span class="nb-name">{props.name.as_str()}</span>
					</span>
					<span class="nb-dot" class:on={props.dirty} role="img"
						aria-label={tr!("blocks.notebook.unsaved_changes")}
						title={tr!(
							"blocks.notebook.unsaved_changes_s",
							shortcut = keymap::shown_label(&keymap::Action::Notebook(NotebookChord::Save))
						)}/>
					<span class="nb-sp"/>
					<span class="nb-acts" on:pointerdown={|_doc, ev| ev.stop()}>
						<button class="icon-btn nb-hb"
							title={chord_title(NotebookChord::InsertBelow)}
							aria-label={chord_aria(NotebookChord::InsertBelow)}
							on:click={NotebookAction::Chord(NotebookChord::InsertBelow)}><i:plus/></button>
						<span class="nb-div"/>
						<button class="icon-btn nb-hb nb-x"
							title={chord_title(NotebookChord::Cut)}
							aria-label={chord_aria(NotebookChord::Cut)}
							on:click={NotebookAction::Chord(NotebookChord::Cut)}><i:scissors/></button>
						<button class="icon-btn nb-hb nb-x"
							title={chord_title(NotebookChord::Copy)}
							aria-label={chord_aria(NotebookChord::Copy)}
							on:click={NotebookAction::Chord(NotebookChord::Copy)}><i:copy/></button>
						<button class="icon-btn nb-hb nb-x"
							title={chord_title(NotebookChord::PasteBelow)}
							aria-label={chord_aria(NotebookChord::PasteBelow)}
							on:click={NotebookAction::Chord(NotebookChord::PasteBelow)}><i:clipboard/></button>
						<span class="nb-div nb-x"/>
						<button class="icon-btn nb-hb nb-x"
							title={chord_title(NotebookChord::MoveUp)}
							aria-label={chord_aria(NotebookChord::MoveUp)}
							on:click={NotebookAction::Chord(NotebookChord::MoveUp)}><i:arrow-up/></button>
						<button class="icon-btn nb-hb nb-x"
							title={chord_title(NotebookChord::MoveDown)}
							aria-label={chord_aria(NotebookChord::MoveDown)}
							on:click={NotebookAction::Chord(NotebookChord::MoveDown)}><i:arrow-down/></button>
						<span class="nb-div nb-x"/>
						<button class="icon-btn nb-hb nb-run"
							class:dis={!run_on}
							disabled={(!run_on).then_some("")}
							aria-disabled={(!run_on).then_some("true")}
							title={chord_title(NotebookChord::RunSelectBelow)}
							aria-label={chord_aria(NotebookChord::RunSelectBelow)}
							on:click={NotebookAction::Chord(NotebookChord::RunSelectBelow)}><i:play/></button>
						<button class="icon-btn nb-hb"
							class:dis={!stop_on}
							disabled={(!stop_on).then_some("")}
							aria-disabled={(!stop_on).then_some("true")}
							title={chord_title(NotebookChord::Interrupt)}
							aria-label={chord_aria(NotebookChord::Interrupt)}
							on:click={NotebookAction::Chord(NotebookChord::Interrupt)}><i:stop/></button>
						<button class="icon-btn nb-hb"
							title={chord_title(NotebookChord::Restart)}
							aria-label={chord_aria(NotebookChord::Restart)}
							on:click={NotebookAction::Chord(NotebookChord::Restart)}><i:repeat/></button>
						<button class="icon-btn nb-hb nb-x"
							title={chord_title(NotebookChord::RestartRunAll)}
							aria-label={chord_aria(NotebookChord::RestartRunAll)}
							on:click={NotebookAction::Chord(NotebookChord::RestartRunAll)}><i:fast-forward/></button>
						<span class="nb-div"/>
						<span class="nb-kind">
							<Select
								on:action={|doc, node, action: &SelectAction| {
									let SelectAction::Change(key) = action;
									if let Some(kind) = kind_of(key) {
										doc.emit(node, NotebookAction::SetKind(kind));
									}
									true
								}}
								props={kind_sel}/>
						</span>
						<button class="nb-chip" aria-haspopup="menu"
							class:off={*chip_state == kernel::Chip::NotStarted}
							class:starting={*chip_state == kernel::Chip::Starting}
							class:idle={*chip_state == kernel::Chip::Idle}
							class:busy={*chip_state == kernel::Chip::Busy}
							class:dead={*chip_state == kernel::Chip::Dead}
							title={chip_title.as_str()}
							aria-label={chip_aria}
							on:click={|doc, ev| { doc.emit(ev.current, NotebookAction::ChipMenu(ev.current)); }}>
							<i:app-python/>
							<span class="nb-chip-l">{chip_label.as_str()}</span>
							<span class="nb-chip-dot"/>
						</button>
						<span class="nb-div nb-x"/>
						<button class="icon-btn nb-hb nb-tg nb-x"
							class:on={active_sheet == Some(Sheet::Contents)}
							aria-pressed={if active_sheet == Some(Sheet::Contents) { "true" } else { "false" }}
							title={chord_title(NotebookChord::Sheet(Sheet::Contents))}
							aria-label={chord_aria(NotebookChord::Sheet(Sheet::Contents))}
							on:click={NotebookAction::ToggleSheet(Sheet::Contents)}><i:list/></button>
						<button class="icon-btn nb-hb nb-tg nb-x"
							class:on={active_sheet == Some(Sheet::Properties)}
							aria-pressed={if active_sheet == Some(Sheet::Properties) { "true" } else { "false" }}
							title={chord_title(NotebookChord::Sheet(Sheet::Properties))}
							aria-label={chord_aria(NotebookChord::Sheet(Sheet::Properties))}
							on:click={NotebookAction::ToggleSheet(Sheet::Properties)}><i:sliders/></button>
						<button class="icon-btn nb-hb nb-tg nb-x"
							class:on={active_sheet == Some(Sheet::Variables)}
							aria-pressed={if active_sheet == Some(Sheet::Variables) { "true" } else { "false" }}
							title={chord_title(NotebookChord::Sheet(Sheet::Variables))}
							aria-label={chord_aria(NotebookChord::Sheet(Sheet::Variables))}
							on:click={NotebookAction::ToggleSheet(Sheet::Variables)}><i:braces/></button>
						<button class="icon-btn nb-hb nb-tg nb-x"
							class:on={active_sheet == Some(Sheet::Help)}
							aria-pressed={if active_sheet == Some(Sheet::Help) { "true" } else { "false" }}
							title={chord_title(NotebookChord::Sheet(Sheet::Help))}
							aria-label={chord_aria(NotebookChord::Sheet(Sheet::Help))}
							on:click={NotebookAction::ToggleSheet(Sheet::Help)}><i:help/></button>
						<button class="icon-btn nb-hb"
							aria-label={tr!("blocks.notebook.notebook_menu")}
							title={tr!("blocks.notebook.notebook")}
							on:click={|doc, ev| { doc.emit(ev.current, NotebookAction::MoreMenu(ev.current)); }}><i:more/></button>
					</span>
				</div>
				if on_phone {
					{|doc, parent| phone::chips(doc, parent, *chip_state, chip_label)}
				}
				<div class="nb-note" role="status" hidden={props.note.is_none().then_some("")}>
					<span class="nb-note-ic" aria-hidden="true"><i:warn/></span>
					<span class="nb-note-text">
						<span class="nb-note-t">{note_title}</span>
						<span class="nb-note-d">{note_detail}</span>
					</span>
				</div>
				<div class="nb-main">
					<div class="nb-scroll" tabindex="0" role="list"
						aria-label={tr!("blocks.notebook.cells")}
						on:scroll={NotebookAction::PageScrolled}>
						<div class="nb-cells"/>
						<Empty ref={&mut empty_node} icon={Icon::AppPython}
							title={tr!("blocks.notebook.an_empty_notebook")}
							body={tr!("blocks.notebook.add_a_cell_to_start_code_runs_in_the")}
							skin={EmptySkin {
								root: "nb-empty",
								icon: "nb-ring",
								title: "nb-empty-t",
								body: "nb-empty-s",
								actions: "nb-empty-acts",
								..Default::default()
							}}/>
						<div class="nb-end">
							<button class="nb-add" title={tr!("blocks.notebook.add_a_code_cell_at_the_end")}
								on:click={NotebookAction::Append(CellKind::Code)}><i:plus/>{tr!("blocks.notebook.code")}</button>
							<button class="nb-add" title={tr!("blocks.notebook.add_a_markdown_cell_at_the_end")}
								on:click={NotebookAction::Append(CellKind::Markdown)}><i:plus/>{tr!("blocks.notebook.markdown")}</button>
						</div>
					</div>
					<div class="kit-bar-host"/>
					<aside class="nb-sheet" aria-label={tr!("blocks.notebook.sheet")}
						on:keydown={|doc, ev| {
							let m = ev.mods;
							if ev.key == Some(Key::Escape)
								&& !(m.primary || m.secondary || m.alt || m.shift)
								&& let Some(nb) = doc.closest(ev.current, ".tn-nb")
							{
								ev.prevent();
								ev.stop();
								doc.focus(NotebookPane::scroll(doc, nb));
							}
						}}>
						<div class="nb-grip" title={tr!("blocks.notebook.drag_to_resize")}
							on:pointerdown={|doc, ev| {
								if ev.button == PointerButton::Primary {
									ev.stop();
									ev.prevent();
									doc.emit(ev.current, NotebookAction::GripDown { x: ev.x, grip: ev.current });
								}
							}}
							on:pointermove={|doc, ev| { doc.emit(ev.current, NotebookAction::GripMove(ev.x)); }}
							on:pointerup={|doc, ev| { doc.emit(ev.current, NotebookAction::GripUp(ev.current)); }}/>
						<div class="nb-sheet-head">
							<span class="nb-sheet-modes">
								<Segmented class:mode-seg={true}
									aria-label={tr!("blocks.notebook.sheet")}
									on:action={|doc, node, action: &SegmentedAction| {
										let SegmentedAction::Select(val) = action;
										if let Some(sheet) = Sheet::from_code(val) {
											doc.emit(node, NotebookAction::SetSheet(Some(sheet)));
										}
										true
									}}
									props={sheet_seg}/>
							</span>
							<span class="nb-sp"/>
							<button class="icon-btn nb-hb"
								aria-label={tr!("blocks.notebook.close_sheet")}
								title={tr!("blocks.notebook.close_sheet")}
								on:click={NotebookAction::SetSheet(None)}><i:x/></button>
						</div>
						<div class="nb-sheet-body"/>
					</aside>
				</div>
				<div class="nb-state">
					if props.phase == Phase::Loading {
						<Empty ref={&mut loading_node}
							class:loading={true}
							icon={Icon::AppPython}
							title={tr!("blocks.notebook.opening_name", name = stencil_i18n::Arg::display(&props.name))}
							kind={EmptyKind::Loading}
							skin={EmptySkin {
								root: "nb-card",
								icon: "nb-ring",
								title: "nb-card-t",
								..Default::default()
							}}/>
					} else if let Phase::Failed(message) = &props.phase {
						<Empty ref={&mut failed_node}
							icon={Icon::Warn}
							title={tr!("blocks.notebook.couldn_t_open_name", name = stencil_i18n::Arg::display(&props.name))}
							body={message.as_str()}
							kind={EmptyKind::Error}
							skin={EmptySkin {
								root: "nb-card",
								icon: "nb-ring",
								title: "nb-card-t",
								body: "nb-card-err",
								actions: "nb-card-acts",
								..Default::default()
							}}/>
					}
				</div>
			</div>
		);
		if let Some(empty) = empty_node
			&& let Some(actions) = doc.component_state::<Empty>(empty).map(|s| s.actions)
		{
			// Kit's Empty owns its descendants, including caller-supplied
			// actions (the loading skeleton and Help's start button).
			doc.attach_component_sheets(empty, "empty", &[NOTEBOOK]);
			ui!(patch doc, actions =>
				<div>
					<button class="btn" on:click={NotebookAction::Append(CellKind::Code)}>
						<i:plus/>{tr!("blocks.notebook.code")}
					</button>
					<button class="btn quiet" on:click={NotebookAction::Append(CellKind::Markdown)}>
						<i:plus/>{tr!("blocks.notebook.markdown")}
					</button>
				</div>
			);
		}
		if let Some(empty) = loading_node
			&& let Some(actions) = doc.component_state::<Empty>(empty).map(|s| s.actions)
		{
			ui!(patch doc, actions =>
				<div>
					<div class="nb-skel"><i/><i/><i/></div>
				</div>
			);
		}
		if let Some(empty) = failed_node
			&& let Some(actions) = doc.component_state::<Empty>(empty).map(|s| s.actions)
		{
			ui!(patch doc, actions =>
				<div>
					<button class="btn" on:click={NotebookAction::Retry}>
						<i:repeat/>{tr!("blocks.notebook.try_again")}
					</button>
					<button class="btn quiet" on:click={NotebookAction::OpenAnother}>
						{tr!("blocks.notebook.open_another")}
					</button>
				</div>
			);
		}
		let zoom = f32::from(props.font) / f32::from(DEFAULT_FONT);
		doc.style(root)
			.var("--nb-sheet-w", Length::Px(f32::from(props.sheet.1)))
			.var("--nb-fs", Length::Px(f32::from(props.font)))
			.var("--nb-zoom", zoom);
	}
}

impl NotebookPane {
	fn scroll(doc: &Document, root: NodeId) -> NodeId {
		slot(doc, slot(doc, root, "nb-main"), "nb-scroll")
	}

	fn sheet(doc: &Document, root: NodeId) -> NodeId {
		slot(doc, slot(doc, root, "nb-main"), "nb-sheet")
	}
}

impl Drop for NotebookView {
	/// The kernel ends with the view (pane or window closed).
	fn drop(&mut self) {
		self.kernel.shutdown();
	}
}

impl NotebookView {
	/// `.nb-scroll`, the scroll container (command mode's focus).
	pub fn scroll(&self, doc: &Document) -> NodeId {
		NotebookPane::scroll(doc, self.root)
	}

	/// `.nb-cells`, the cell views container.
	pub fn list(&self, doc: &Document) -> NodeId {
		doc.component_slot::<NotebookPane>(self.root)
	}

	/// `.nb-sheet-body`, where side sheet panes mount.
	pub fn sheet_body(&self, doc: &Document) -> NodeId {
		slot(doc, NotebookPane::sheet(doc, self.root), "nb-sheet-body")
	}

	/// The active shell's anchor for the interpreter picker.
	fn chip(&self, doc: &Document) -> NodeId {
		if doc
			.context::<ShellMode>(self.root)
			.is_some_and(|mode| mode.phone)
		{
			slot(doc, slot(doc, self.root, "nb-pchips"), "nb-pc-k")
		} else {
			let bar = slot(doc, self.root, "nb-bar");
			slot(doc, slot(doc, bar, "nb-acts"), "nb-chip")
		}
	}

	/// The compatibility note banner under the toolbar.
	#[cfg(all(test, desktop))]
	pub fn note(&self, doc: &Document) -> NodeId {
		slot(doc, self.root, "nb-note")
	}

	/// Whether the toolbar last rendered `dirty` true.
	fn dirty_shown(&self, doc: &Document) -> bool {
		doc.component_state::<NotebookPane>(self.root)
			.is_some_and(|p| p.dirty)
	}

	/// Whether keyboard focus is inside the block.
	pub fn holds_focus(&self, doc: &Document) -> bool {
		doc.focused()
			.is_some_and(|f| doc.inclusive_ancestors(f).any(|node| node == self.root))
	}

	/// Command mode: the cell list takes the keys.
	pub fn focus(&self, doc: &mut Document) {
		let scroll = self.scroll(doc);
		doc.focus(scroll);
	}

	/// The key of the cell whose editor has focus (edit mode).
	pub fn editing(&self, doc: &Document) -> Option<u32> {
		self.views.values().find(|v| v.editing(doc)).map(|v| v.key)
	}

	/// The text size the cells show (px): this block's own, else the font
	/// size `base`.
	fn text_size(&self, base: u16) -> u16 {
		self.font.unwrap_or(base).clamp(FONT_RANGE.0, FONT_RANGE.1)
	}

	/// Sets this block's text size to `px`; the font size `base` itself
	/// sets none, so the block follows it again.
	fn set_text_size(&mut self, px: u16, base: u16) {
		let px = px.clamp(FONT_RANGE.0, FONT_RANGE.1);
		self.font = (px != base).then_some(px);
	}

	/// Whether the notebook has unsaved changes.
	pub fn dirty(&self) -> bool {
		self.model.as_ref().is_some_and(Model::dirty)
	}

	/// Whether closing loses changes its user did not let go of.
	fn loses(&self) -> bool {
		self
			.model
			.as_ref()
			.is_some_and(|model| model.dirty() && self.let_go != Some(model.stamp()))
	}

	/// Whether the kernel runs or waits on something (world commands wait
	/// for it).
	pub fn busy(&self) -> bool {
		self.kernel.busy()
			|| self
				.model
				.as_ref()
				.is_some_and(|m| m.cells.iter().any(|c| c.run != Run::Idle))
	}
}

/// The stable logical id of a cell kind in the kind select.
fn kind_key(kind: CellKind) -> &'static str {
	match kind {
		CellKind::Code => "code",
		CellKind::Markdown => "markdown",
		CellKind::Raw => "raw",
	}
}

/// The cell kind a kind-select logical id names.
fn kind_of(key: &str) -> Option<CellKind> {
	match key {
		"code" => Some(CellKind::Code),
		"markdown" => Some(CellKind::Markdown),
		"raw" => Some(CellKind::Raw),
		_ => None,
	}
}

/// The kind select's choices under their stable ids.
fn kind_options() -> Vec<stencil_kit::SelectOption<String>> {
	vec![
		stencil_kit::SelectOption::new(
			kind_key(CellKind::Code).to_owned(),
			tr!("blocks.notebook.code"),
		),
		stencil_kit::SelectOption::new(
			kind_key(CellKind::Markdown).to_owned(),
			tr!("blocks.notebook.markdown"),
		),
		stencil_kit::SelectOption::new(
			kind_key(CellKind::Raw).to_owned(),
			tr!("blocks.notebook.raw"),
		),
	]
}

/// Synchronous popup/drag state provided on `.tn-nb` for `CodePolicy::keeps`
/// and key handlers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AssistState {
	complete_open: bool,
	tip_open:      bool,
	drag_moving:   bool,
}

/// Updates `view.root`'s [`AssistState`] context after completion, tooltip, or
/// drag visibility changes.
pub(super) fn sync_assist(app: &mut Tern, id: u64) {
	let Some((root, state)) = app.stage.registered::<NotebookView>(id).map(|v| {
		(v.root, AssistState {
			complete_open: v.complete.is_open(),
			tip_open:      v.tip.is_open(),
			drag_moving:   v.drag.as_ref().is_some_and(drag::Drag::is_moving),
		})
	}) else {
		return;
	};
	app.ui.provide(root, state);
}

/// Synchronous code-view policy provided at a notebook's root: the window's
/// (its actions such as ⇧⏎ and Esc, rebound code chords) plus the open
/// completion list's and tooltip's keys.
fn notebook_code_policy() -> CodePolicy {
	let mut policy = crate::view::keys::code_policy();
	let window = policy.keeps.take();
	policy.keeps = Some(Rc::new(move |doc, root, press| {
		let assist = doc
			.context::<AssistState>(root)
			.copied()
			.unwrap_or_default();
		(assist.complete_open && complete::takes_key(press))
			|| (assist.tip_open && press.key == Key::Escape)
			|| window.as_ref().is_some_and(|keeps| keeps(doc, root, press))
	}));
	policy
}

/// Subscribes a cell or metadata [`CodeHandle`] to actions and activation.
pub(super) fn wire_code_editor(doc: &mut Document, code: CodeHandle, block: u64, key: u32) {
	let root = code.root();
	let id = code_id(block, key);
	doc.on_action::<CodeAction>(root, move |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| match action {
			CodeAction::Edited(tx) => edited(app, id, &tx),
			CodeAction::SelectionChanged | CodeAction::SelectionSynced => selection_changed(app, id),
			CodeAction::Menu { x, y, at } => {
				editor_menu_at(app, code, block, !properties::owns(key), x, y, &at);
			},
			CodeAction::FontSize(px) => set_font_size(app, id, px),
			CodeAction::Exit(exit) => code_exit(app, id, exit),
			CodeAction::Feel(feel) => play_feel(app, feel),
			CodeAction::Open { target, mods } => open_code_target(app, target, mods),
			CodeAction::ToggleWrap
			| CodeAction::Stage(_)
			| CodeAction::Refused
			| CodeAction::Undoable(_)
			| CodeAction::AtomHover(_)
			| CodeAction::RunTarget(_)
			| CodeAction::LspHover(_)
			| CodeAction::LspTyped(_)
			| CodeAction::LspBlur
			| CodeAction::Preedit
			| CodeAction::InlineAiSubmit(_)
			| CodeAction::InlineAiCancel
			| CodeAction::VimEx(_)
			| CodeAction::JumpRecord(_)
			| CodeAction::OpenCommit(_) => {},
		});
		true
	});
	doc.on_capture(root, EventKind::PointerDown, move |doc, _| {
		crate::view::defer(doc, move |app| activate(app, id));
	});
	doc.on_capture(root, EventKind::FocusIn, move |doc, ev| {
		let target = ev.target;
		if doc.focused() == Some(target) {
			crate::view::defer(doc, move |app| activate(app, id));
		}
	});
}

fn play_feel(app: &mut Tern, feel: stencil_code::Feel) {
	use crate::view::touch::Haptic;
	let h = match feel {
		stencil_code::Feel::Selection => Haptic::Selection,
		stencil_code::Feel::Light => Haptic::Light,
		stencil_code::Feel::Medium => Haptic::Medium,
		stencil_code::Feel::Success => Haptic::Success,
		stencil_code::Feel::Warning => Haptic::Warning,
		stencil_code::Feel::Error => Haptic::Error,
	};
	crate::view::touch::haptic(app, h);
}

fn open_code_target(app: &mut Tern, target: stencil_code::OpenTarget, mods: stencil_ui::Modifiers) {
	if let stencil_code::OpenTarget::Url(url) = target {
		let focus = app.session.focus_id().unwrap_or_default();
		if mods.alt {
			crate::view::browser::open(app, &url);
		} else if !crate::view::github::route(app, focus, &url) {
			app.system.open_url(url);
		}
	}
}

/// Mounts notebook block `id`'s view into its pane body: the toolbar, the
/// cell list, the sheet and the state card. The file loads on the first
/// sync.
fn mount(doc: &mut Document, body: NodeId, id: u64, block: &NotebookBlock) -> NotebookView {
	let dir = block
		.path
		.parent()
		.map_or_default(|p| format!("{}/", crate::session::display_path(p)));
	let initial = NotebookProps {
		id,
		name: block.name().to_owned(),
		dir,
		loc: block.path.to_string_lossy().into_owned(),
		dirty: false,
		phase: Phase::Loading,
		chip: (kernel::Chip::NotStarted, String::new(), String::new()),
		kind: Some(CellKind::Code),
		busy: false,
		sheet: (block.sheet, block.sheet_width),
		empty: false,
		font: DEFAULT_FONT,
		note: None,
	};
	let root = doc.mount_component::<NotebookPane>(body, initial);
	let main = slot(doc, root, "nb-main");
	let nb_scroll = NotebookPane::scroll(doc, root);
	let nb_cells = slot(doc, nb_scroll, "nb-cells");
	let bar_host = slot(doc, main, "kit-bar-host");
	let _ = stencil_kit::Scrollbar::attach(doc, bar_host, nb_scroll).observe_content(doc, nb_cells);
	// The keyboard and its accessories resize the page, not the editor.
	doc.observe_size(nb_scroll, |doc, page, size| {
		if size.h > 0.0 && size.w > 0.0 {
			CodeHandle::reveal_in_page(doc, page);
		}
	});
	let bar = slot(doc, root, "nb-bar");
	stencil_kit::Toolbar::attach(doc, bar);
	doc.set_focus_boundary(NotebookPane::sheet(doc, root), true);
	doc.on(root, EventKind::PointerDown, move |doc, ev| pressed(doc, id, ev));
	doc.on(root, EventKind::KeyDown, move |doc, ev| assist_key(doc, id, ev));
	doc.on_action::<NotebookAction>(root, move |doc, act| {
		let act = *act;
		crate::view::defer(doc, move |app| match act {
			NotebookAction::Chord(chord) => chord_in(app, id, chord),
			NotebookAction::SetKind(kind) => ops::set_kind(app, id, kind),
			NotebookAction::ChipMenu(anchor) => kernel::chip_menu(app, id, anchor),
			NotebookAction::MoreMenu(anchor) => more_menu(app, id, anchor),
			NotebookAction::ToggleSheet(sheet) => toggle_sheet(app, id, sheet),
			NotebookAction::SetSheet(sheet) => set_sheet(app, id, sheet),
			NotebookAction::Append(kind) => ops::append(app, id, kind),
			NotebookAction::Retry => io::retry(app, id),
			NotebookAction::OpenAnother => open_dialog(app),
			NotebookAction::PageScrolled => page_scrolled(app, id),
			NotebookAction::GripDown { x, grip } => grip_down(app, id, x, grip),
			NotebookAction::GripMove(x) => grip_move(app, id, x),
			NotebookAction::GripUp(grip) => grip_up(app, id, grip),
			NotebookAction::Autosave => autosave(app, id),
			NotebookAction::Complete(typed_now) => complete::due_complete(app, id, typed_now),
			NotebookAction::HelpFollow(moves) => help::due(app, id, moves),
		});
		true
	});
	let phone = phone::mount(doc, root, id);
	NotebookView {
		id,
		root,
		model: None,
		phase: Phase::Loading,
		file: None,
		asking_disk: false,
		kernel: kernel::Runner::default(),
		views: Views::default(),
		folds: ops::FoldCache::default(),
		font: None,
		twice: None,
		autosave_at: None,
		let_go: None,
		closing: None,
		drag: None,
		grip: None,
		refocus: None,
		reveal: false,
		find: find::Find::default(),
		sheets: sheets::Sheets::default(),
		complete: complete::Completer::default(),
		tip: inspect::Tooltip::default(),
		help: help::Help::default(),
		phone,
	}
}

/// A chord's tooltip: its label and keys (`Run cell, select below  ⇧⏎`).
fn chord_title(chord: NotebookChord) -> String {
	let keys = keymap::shown_label(&keymap::Action::Notebook(chord));
	let label = chord.label();
	if keys.is_empty() {
		label.into_owned()
	} else {
		format!("{label}  {keys}")
	}
}

/// The key text about saving names.
fn save_label() -> String {
	keymap::action_label(&keymap::Action::Notebook(NotebookChord::Save), "cmd+s")
}

/// The keycaps a menu row shows for `chord`.
fn chord_sub(chord: NotebookChord) -> MenuChild {
	crate::view::menus::chord(&keymap::shown_caps(&keymap::Action::Notebook(chord)))
}

/// Kernels and files share a window's image cache, including chat images
/// that can finish loading with no notebook mounted.
pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::Notebooks, Capability::Files], poll);
}

/// Applies what landed since the last poll: kernel events, finished
/// starts, decoded images, the files' loads, saves and changes on disk;
/// re-renders when anything did.
pub fn poll(app: &mut Tern) {
	let ids: Vec<u64> = app
		.stage
		.registered_views::<crate::view::notebook::NotebookView>()
		.map(|v| v.id)
		.collect();
	let mut landed = false;
	for id in ids {
		landed |= kernel::poll(app, id);
		landed |= io::poll_file(app, id);
		landed |= complete::poll(app, id);
		landed |= inspect::poll(app, id);
		landed |= next_input::apply(app, id);
	}
	landed |= io::poll_exports(app);
	landed |= io::poll_hosts(app);
	landed |= io::poll_close(app);
	fetch_images(app);
	if app.notebooks.images.poll() {
		let Tern { ui, stage, .. } = app;
		for view in stage.registered_views_mut::<crate::view::notebook::NotebookView>() {
			for cell in view.views.ordered_mut() {
				cell.refresh_images(ui);
			}
			view.phone.refresh_images(ui);
		}
		landed = true;
	}
	if landed {
		app.render();
	}
}

/// Reads the image files other hosts' panes name through their hubs, and
/// hands the cache what arrived.
///
/// A notebook and a chat can share an image even after the first pane closes.
fn fetch_images(app: &mut Tern) {
	for file in app.notebooks.images.wanted(|host| app.files.reaches(host)) {
		super::file::fetch_image(app, file);
	}
	// A browser tab decodes in the cooperative work queue.
	stencil_code::work::drive(&mut app.ui);
}

/// The notebook block's stage registration. Its sync also sweeps the output
/// image cache chats share, so it runs with no notebook mounted too.
pub(in crate::view) static FACTORY: super::block::Factory = super::block::Factory {
	accepts: |_, pane| pane.notebook().is_some(),
	prepare: None,
	mount:   |mut cx| {
		cx.chrome(Icon::AppPython, "notebook");
		let block = cx.pane.notebook().expect("a notebook block");
		Box::new(mount(cx.ui, cx.slots.body, cx.pane.id, block))
	},
	sync:    None,
	detach:  None,
	focus:   Some(|app, id| {
		super::block::take_keys(app, id, NotebookView::holds_focus, NotebookView::focus);
	}),
	fit:     None,
	head:    None,
	phone:   None,
};

/// Brings every notebook block's view up to date: loads files not read
/// yet, then the chrome and the cells.
pub(in crate::view) fn sync_provider(app: &mut Tern) {
	let _span = tracing::trace_span!("notebook_sync").entered();
	let loading: Vec<u64> = app
		.stage
		.registered_views::<crate::view::notebook::NotebookView>()
		.filter(|v| v.phase == Phase::Loading)
		.map(|v| v.id)
		.collect();
	for id in loading {
		io::load(app, id);
	}
	let ids: Vec<u64> = app
		.stage
		.registered_views::<crate::view::notebook::NotebookView>()
		.map(|v| v.id)
		.collect();
	for id in ids {
		drag::cancel_replaced(app, id);
		find::prepare(app, id);
		sync_view(app, id);
		phone::sync(app, id);
		find::sync(app, id);
		sheets::sync(app, id);
		complete::sync(app, id);
		inspect::sync(app, id);
	}
	app.notebooks.images.sweep(&mut app.ui);
	schedule_autosaves(app);
}

/// Arms an autosave on each notebook that turned dirty (the interval
/// setting; 0 never), and disarms clean ones.
fn schedule_autosaves(app: &mut Tern) {
	let secs = app.session.settings.notebook.autosave_secs;
	let now = app.ui.now;
	let mut armed = Vec::new();
	let Tern { session, stage, .. } = app;
	for view in stage.registered_views_mut::<crate::view::notebook::NotebookView>() {
		// An untitled notebook has no file to autosave to.
		let untitled = session
			.pane(view.id)
			.and_then(Pane::notebook)
			.is_some_and(|b| b.untitled);
		let dirty = view.dirty() && !untitled;
		if !dirty || secs == 0 {
			view.autosave_at = None;
		} else if view.autosave_at.is_none() {
			let ms = f64::from(secs) * 1000.0;
			view.autosave_at = Some(now + ms);
			armed.push((view.root, ms));
		}
	}
	for (root, ms) in armed {
		app.ui.after_for(root, ms, move |doc| {
			doc.emit(root, NotebookAction::Autosave);
		});
	}
}

/// An armed autosave of block `id` came due: saves it (no checkpoint) if
/// still dirty.
fn autosave(app: &mut Tern, id: u64) {
	let now = app.ui.now;
	let due = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
		.is_some_and(|v| v.dirty() && v.autosave_at.is_some_and(|at| now + 1.0 >= at));
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	{
		view.autosave_at = None;
	}
	if due {
		tracing::debug!(id, "notebook autosave");
		io::save(app, id, false);
	}
}

/// Brings block `id`'s view up to date.
fn sync_view(app: &mut Tern, id: u64) {
	let Some(block) = app.session.pane(id).and_then(Pane::notebook).cloned() else {
		return;
	};
	let settings = app.session.settings.notebook.clone();
	let base = app.session.settings.font_size;
	let images = app.notebooks.images.clone();
	// Web pages are written here on process targets; a browser tab makes
	// `blob:` pages instead, and iOS shows interactive output as static HTML.
	#[cfg(desktop)]
	let runtime = crate::notebook::host::runtime_dir();
	#[cfg(not(desktop))]
	let runtime = PathBuf::new();
	let interactive = settings.interactive_html && cfg!(hosts);
	let note = kernel::note(app, id);
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
		return;
	};
	let font = view.text_size(base);
	let dir = block.path.parent().map_or_default(Path::to_path_buf);
	let bar_dir = block
		.path
		.parent()
		.map_or_default(|p| format!("{}/", crate::session::display_path(p)));
	let editing = view.editing(ui);
	let props = NotebookProps {
		id,
		name: block.name().to_owned(),
		dir: bar_dir,
		loc: block.path.to_string_lossy().into_owned(),
		dirty: view.dirty(),
		phase: view.phase.clone(),
		chip: view.kernel.chip(),
		kind: view.model.as_ref().and_then(|m| {
			let selected = &m.cells[m.selected()];
			let kind = selected.first()?.kind;
			selected
				.iter()
				.all(|cell| cell.kind == kind)
				.then_some(kind)
		}),
		busy: view.busy(),
		sheet: (block.sheet, block.sheet_width),
		empty: view.model.as_ref().is_some_and(|m| m.cells.is_empty()),
		font,
		note,
	};
	ui.patch_component::<NotebookPane>(view.root, props);
	let Some(model) = &view.model else {
		return;
	};
	// Cell order and generations change only with the list revision. The
	// editor handles survive moves; content and streaming outputs patch below.
	let list = view.list(ui);
	ui.memo::<Views, _>(list, model.cells.rev(), |doc, list| {
		view.views.rebuild(doc, list, id, model);
	});
	let selected = model.selected();
	let folds = view.folds.refresh(model);
	let input = view.kernel.input.as_ref();
	for (i, ((cell, cv), fold)) in model
		.cells
		.iter()
		.zip(view.views.ordered_mut())
		.zip(folds)
		.enumerate()
	{
		let cx = cells::Cx {
			block: id,
			dir: &dir,
			images: &images,
			runtime: &runtime,
			interactive,
			scroll: settings.scroll_outputs_lines,
			numbers: settings.line_numbers,
			wrap: settings.wrap_code,
			font,
			sel: selected.contains(&i),
			active: model.selection.active == cell.key,
			edit: editing == Some(cell.key),
			folded: fold.hidden,
			hides: fold.hides,
			input: input.filter(|i| i.cell == cell.key),
		};
		cv.sync(ui, id, cell, &cx);
	}
	let reveal = std::mem::take(&mut view.reveal);
	match view.refocus.take() {
		Some(Focus::List) => {
			let scroll = view.scroll(ui);
			ui.focus(scroll);
		},
		Some(Focus::Editor(key, caret)) => {
			if let (Some(cv), Some(cell)) = (view.views.get_mut(key), model.get(key)) {
				let cx = cells::Cx {
					block: id,
					dir: &dir,
					images: &images,
					runtime: &runtime,
					interactive,
					scroll: settings.scroll_outputs_lines,
					numbers: settings.line_numbers,
					wrap: settings.wrap_code,
					font,
					sel: true,
					active: true,
					edit: true,
					folded: false,
					hides: 0,
					input: input.filter(|i| i.cell == cell.key),
				};
				cv.focus_editor(ui, id, cell, &cx);
				if let Some(code) = cv.code {
					let cell_doc = cell.doc.borrow();
					match caret {
						Caret::Keep => {},
						Caret::Start => {
							code.with_view(ui, |ui, v| v.set_caret(ui, &cell_doc, 0));
						},
						Caret::End => {
							let len = cell_doc.text.len();
							code.with_view(ui, |ui, v| v.set_caret(ui, &cell_doc, len));
						},
					}
				}
				cv.sync(ui, id, cell, &cx);
			}
		},
		None => {},
	}
	if reveal && let Some(cv) = view.views.get(model.selection.active) {
		ui.scroll_into_view(cv.root, stencil_ui::ScrollBlock::Nearest);
	}
}

/// Every frame: the cells' editors (highlighting, blink, wrap) and the
/// double press window; whether frames are still needed.
pub fn tick(app: &mut Tern, visible: &[u64], window: bool) -> bool {
	// A light-dismissed cell menu doesn't render: its cell settles here.
	let lifted: Vec<u64> = app
		.stage
		.registered_views::<crate::view::notebook::NotebookView>()
		.filter(|v| visible.contains(&v.id) && v.phone.lifted().is_some())
		.map(|v| v.id)
		.collect();
	for id in lifted {
		phone::unlift(app, id);
	}
	let now = app.ui.now;
	let mut frames = false;
	let Tern { ui, stage, .. } = app;
	for view in stage.registered_views_mut::<crate::view::notebook::NotebookView>() {
		if !visible.contains(&view.id) {
			continue;
		}
		frames |= view.sheets.tick(ui, now, window);
		let scroll = view.scroll(ui);
		let Some(model) = &mut view.model else {
			continue;
		};
		if ui.box_size(scroll).h <= 0.0 {
			continue;
		}
		let port = ui.rect_now(scroll).raw();
		for cell in &mut model.cells {
			let Some(cv) = view.views.get_mut(cell.key) else {
				continue;
			};
			let Some(code) = cv.code else {
				continue;
			};
			// Views off screen tick once laid out (their height must be
			// right for the scroll); after that only what shows, and the
			// focused one, keeps frames.
			let r = ui.rect_now(cv.root).raw();
			let near = r.y + r.h >= port.y - port.h && r.y <= port.y + port.h * 2.0;
			let needs = near
				|| code
					.view(ui)
					.is_some_and(|v| !v.laid_out() || v.focused(ui));
			if needs {
				let mut cell_doc = cell.doc.borrow_mut();
				frames |= code
					.with_data(ui, &mut *cell_doc, |ui, v, d| v.tick(ui, d, now, window))
					.unwrap_or(false);
			}
		}
	}
	frames
}

/// The notebook scrolled: long editors and outputs fill what shows.
fn page_scrolled(app: &mut Tern, id: u64) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::notebook::NotebookView>(id) else {
		return;
	};
	let Some(model) = &view.model else {
		return;
	};
	for cell in &model.cells {
		if let Some(cv) = view.views.get_mut(cell.key) {
			cv.page_scrolled(ui, cell);
		}
	}
}

/// The focused pane, when it is a notebook block.
pub fn focused(app: &Tern) -> Option<u64> {
	app.session
		.focused()
		.filter(|p| p.notebook().is_some())
		.map(|p| p.id)
}

/// Whether a notebook cell's editor has keyboard focus (edit mode).
pub fn editor_focused(app: &Tern) -> bool {
	focused(app)
		.and_then(|id| {
			app.stage
				.registered::<crate::view::notebook::NotebookView>(id)
		})
		.is_some_and(|v| v.editing(&app.ui).is_some())
}

/// The mode of the focused block: `None` outside one, or while focus is in
/// a field (the stdin row, a dialog) or its toolbar.
fn mode(app: &Tern) -> Option<Mode> {
	let view = focused(app).and_then(|id| {
		app.stage
			.registered::<crate::view::notebook::NotebookView>(id)
	})?;
	if view.phase != Phase::Ready {
		return None;
	}
	if view.editing(&app.ui).is_some() {
		return Some(Mode::Edit);
	}
	let f = app.ui.focused()?;
	let scroll = view.scroll(&app.ui);
	let in_list = f == scroll || app.ui.ancestors(f).any(|a| a == scroll);
	let field = app.ui.closest(f, "input,textarea,button").is_some();
	(in_list && !field).then_some(Mode::Command)
}

/// Whether `chord`'s keys run it now: in the focused notebook block, in
/// the mode its keys belong to.
pub fn applies(app: &Tern, chord: NotebookChord) -> bool {
	if chord == NotebookChord::ApplyMetadata {
		return focused(app).is_some_and(|id| properties::json_focused(app, id));
	}
	if chord == NotebookChord::Complete {
		return complete::wants_tab(app);
	}
	if chord == NotebookChord::Inspect {
		return inspect::applies(app);
	}
	let Some(mode) = mode(app) else {
		return false;
	};
	match chord.mode() {
		Mode::Any => true,
		m => m == mode,
	}
}

/// Runs `chord` in the focused block (keys, the palette, menus).
pub fn run_chord(app: &mut Tern, chord: NotebookChord) {
	let Some(id) = focused(app) else {
		return;
	};
	chord_in(app, id, chord);
}

/// Runs `chord` in block `id`.
fn chord_in(app: &mut Tern, id: u64, chord: NotebookChord) {
	if app.session.focus_id() != Some(id) {
		app.session.focus(id);
	}
	let _span = tracing::debug_span!("notebook_chord", id, chord = %chord.id()).entered();
	match chord {
		NotebookChord::Twice(twice) => {
			let now = app.ui.now;
			let Some(view) = app
				.stage
				.registered_mut::<crate::view::notebook::NotebookView>(id)
			else {
				return;
			};
			match view.twice {
				Some((t, at)) if t == twice && now - at <= TWICE_MS => {
					view.twice = None;
					chord_in(app, id, twice.chord());
				},
				_ => view.twice = Some((twice, now)),
			}
			return;
		},
		NotebookChord::Interrupt => kernel::interrupt(app, id),
		NotebookChord::Restart => kernel::ask_restart(app, id, kernel::After::Nothing),
		NotebookChord::RestartClear => kernel::ask_restart(app, id, kernel::After::Clear),
		NotebookChord::RestartRunAll => kernel::ask_restart(app, id, kernel::After::RunAll),
		NotebookChord::Shutdown => kernel::shut_down(app, id),
		NotebookChord::Interpreter => kernel::open_picker(app, id),
		NotebookChord::Save | NotebookChord::SaveKey => io::save(app, id, true),
		NotebookChord::SaveAs => io::ask_save_as(app, id, false),
		NotebookChord::Rename => io::ask_save_as(app, id, true),
		NotebookChord::RevertCheckpoint => io::ask_revert(app, id),
		NotebookChord::Reload => io::ask_reload(app, id),
		NotebookChord::ExportPython => io::ask_export(app, id, Export::Python),
		NotebookChord::ExportMarkdown => io::ask_export(app, id, Export::Markdown),
		NotebookChord::ExportHtml => io::ask_export(app, id, Export::Html),
		NotebookChord::Sheet(sheet) => toggle_sheet(app, id, sheet),
		NotebookChord::Shortcuts => {
			super::prefs::open(app, Some(super::prefs::Page::Keyboard));
			stencil_kit::prefs::set_query(&mut app.ui, app.prefs.kit, "notebook");
			return;
		},
		NotebookChord::ZoomIn => zoom(app, id, 1),
		NotebookChord::ZoomOut => zoom(app, id, -1),
		NotebookChord::ZoomReset => zoom(app, id, 0),
		NotebookChord::FindReplace => find::open(app, id, true),
		NotebookChord::ApplyMetadata => properties::apply_focused(app, id),
		NotebookChord::Complete => {
			complete::tab(app, id);
			return;
		},
		NotebookChord::Inspect => {
			inspect::toggle(app, id);
			return;
		},
		other => ops::chord(app, id, other),
	}
	app.render();
}

/// The chords the palette lists while a notebook block has focus (the
/// double presses' keys aside: their chords are listed).
pub fn palette_chords(app: &Tern) -> Vec<NotebookChord> {
	let Some(view) = focused(app).and_then(|id| {
		app.stage
			.registered::<crate::view::notebook::NotebookView>(id)
	}) else {
		return Vec::new();
	};
	if view.phase != Phase::Ready {
		return vec![NotebookChord::Reload];
	}
	NotebookChord::ALL
		.into_iter()
		.filter(|c| {
			!matches!(
				c,
				NotebookChord::Twice(_)
					| NotebookChord::SaveKey
					| NotebookChord::ApplyMetadata
					| NotebookChord::Complete
					| NotebookChord::Inspect
			)
		})
		.collect()
}

/// A menu item running `chord` in block `id`.
fn chord_item(id: u64, chord: NotebookChord, icon: Option<Icon>, disabled: bool) -> MenuItem {
	let mut item = MenuItem::new(chord.label())
		.sub(chord_sub(chord))
		.disabled(disabled)
		.on_click(move |doc: &mut Document| {
			crate::view::defer(doc, move |app| chord_in(app, id, chord));
		});
	if let Some(icon) = icon {
		item = item.lead(icon);
	}
	item
}

/// The pane menu's notebook rows for block `id`: run, the cell
/// operations, the kernel. What does not apply (Undo with nothing to undo,
/// Interrupt with nothing running) is left out.
pub fn pane_items(app: &Tern, id: u64) -> Vec<MenuItem> {
	let Some(view) = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
	else {
		return Vec::new();
	};
	if view.phase != Phase::Ready {
		return vec![
			chord_item(id, NotebookChord::Reload, Some(Icon::Revert), false),
			MenuItem::separator(),
		];
	}
	let can_undo = view.model.as_ref().is_some_and(Model::can_undo);
	let busy = view.busy();
	let insert = |chord: NotebookChord, icon: Icon| menus::RowButton {
		icon,
		title: chord_title(chord),
		on: false,
		run: Rc::new(move |app: &mut Tern| chord_in(app, id, chord)),
	};
	let mut items = vec![
		chord_item(id, NotebookChord::Run, Some(Icon::Play), false),
		chord_item(id, NotebookChord::RunAll, None, false),
		MenuItem::separator(),
		menus::icon_row(tr!("blocks.notebook.insert_cell"), Icon::Plus, vec![
			insert(NotebookChord::InsertAbove, Icon::ArrowUp),
			insert(NotebookChord::InsertBelow, Icon::ArrowDown),
		]),
		chord_item(id, NotebookChord::Cut, Some(Icon::Scissors), false),
		chord_item(id, NotebookChord::Copy, Some(Icon::Copy), false),
		chord_item(id, NotebookChord::PasteBelow, Some(Icon::Clipboard), false),
		chord_item(id, NotebookChord::Delete, Some(Icon::Trash), false),
	];
	if can_undo {
		items.push(chord_item(id, NotebookChord::Undo, Some(Icon::Undo), false));
	}
	items.push(MenuItem::separator());
	if busy {
		items.push(chord_item(id, NotebookChord::Interrupt, Some(Icon::Stop), false));
	}
	items.push(chord_item(id, NotebookChord::Restart, Some(Icon::Repeat), false));
	items.push(MenuItem::separator());
	items
}

/// The ⋯ menu's rows: every notebook command, grouped.
fn more_items(app: &Tern, id: u64) -> Vec<MenuItem> {
	let view = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id);
	let model = view.and_then(|v| v.model.as_ref());
	let ready = model.is_some();
	let dirty = view.is_some_and(NotebookView::dirty);
	let has_kernel = view.is_some_and(|v| v.kernel.started());
	let row = |chord: NotebookChord, icon: Option<Icon>, enabled: bool| {
		chord_item(id, chord, icon, !enabled)
	};
	vec![
		row(NotebookChord::Save, Some(Icon::Save), ready),
		row(NotebookChord::SaveAs, None, ready),
		row(NotebookChord::Rename, None, ready),
		row(
			NotebookChord::RevertCheckpoint,
			Some(Icon::Revert),
			ready && io::has_checkpoint(app, id),
		),
		row(NotebookChord::Reload, None, true),
		MenuItem::submenu(tr!("blocks.notebook.export_as"), vec![
			row(NotebookChord::ExportPython, Some(Icon::FileCode), ready),
			row(NotebookChord::ExportMarkdown, Some(Icon::Markdown), ready),
			row(NotebookChord::ExportHtml, Some(Icon::Globe), ready),
		]),
		MenuItem::separator(),
		row(NotebookChord::RunAll, Some(Icon::Play), ready),
		row(NotebookChord::RunAbove, None, ready),
		row(NotebookChord::RunBelow, None, ready),
		MenuItem::separator(),
		row(NotebookChord::ClearOutput, None, ready),
		row(NotebookChord::ClearAll, Some(Icon::Eraser), ready),
		row(NotebookChord::CollapseInput, None, ready),
		row(NotebookChord::CollapseOutput, None, ready),
		row(NotebookChord::AllLineNumbers, Some(Icon::Hash), ready),
		MenuItem::separator(),
		row(NotebookChord::Interrupt, Some(Icon::Stop), has_kernel),
		row(NotebookChord::Restart, Some(Icon::Repeat), ready),
		row(NotebookChord::RestartClear, None, ready),
		row(NotebookChord::RestartRunAll, Some(Icon::FastForward), ready),
		row(NotebookChord::Shutdown, Some(Icon::Power), has_kernel),
		row(NotebookChord::Interpreter, Some(Icon::AppPython), true),
		MenuItem::separator(),
		MenuItem::submenu(
			tr!("blocks.notebook.sheets"),
			Sheet::ALL
				.iter()
				.map(|&s| {
					let on = app
						.session
						.pane(id)
						.and_then(Pane::notebook)
						.is_some_and(|b| b.sheet == Some(s));
					MenuItem::new(NotebookChord::Sheet(s).label())
						.sub(chord_sub(NotebookChord::Sheet(s)))
						.checked(on)
						.on_click(move |doc: &mut Document| {
							crate::view::defer(doc, move |app| toggle_sheet(app, id, s));
						})
				})
				.collect(),
		),
		row(NotebookChord::Shortcuts, Some(Icon::Keyboard), true),
		MenuItem::separator(),
		MenuItem::new(if dirty {
			tr!("blocks.notebook.close_notebook")
		} else {
			tr!("blocks.notebook.close_notebook_2")
		})
		.lead(Icon::X)
		.on_click(move |doc: &mut Document| {
			crate::view::defer(doc, move |app| {
				guard::close(app, guard::Target::Pane(id));
			});
		}),
	]
}

/// The ⋯ button's menu under it.
fn more_menu(app: &mut Tern, id: u64, anchor: NodeId) {
	app.session.focus(id);
	let items = more_items(app, id);
	menus::toggle_below(app, anchor, items);
}

/// A press anywhere in block `id`: the secondary button off the outputs'
/// own menus opens the pane menu.
fn pressed(doc: &mut Document, id: u64, ev: &mut Event) {
	let secondary =
		ev.button == PointerButton::Secondary || (cfg!(target_os = "macos") && ev.mods.secondary);
	if !secondary || doc.closest(ev.target, "input,textarea").is_some() {
		return;
	}
	ev.prevent();
	ev.stop();
	let (target, x, y) = (ev.target, ev.x, ev.y);
	crate::view::defer(doc, move |app| pressed_secondary(app, id, target, x, y));
}

/// Handles a deferred secondary press in block `id`: cell menu on phone,
/// otherwise pane menu.
fn pressed_secondary(app: &mut Tern, id: u64, target: NodeId, x: f32, y: f32) {
	if phone::held_at(app, id, target) {
		return;
	}
	menus::pane_menu(app, id, stencil_termview::GridMenu { x, y, ..Default::default() });
}

/// A press on cell `key` outside its editor: it becomes the selection
/// (⇧ extends it) and command mode takes the keys; a press in its editor
/// selects it too and leaves the editor the caret.
fn cell_press_action(
	app: &mut Tern,
	id: u64,
	key: u32,
	in_editor: bool,
	in_output: bool,
	shift: bool,
) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	else {
		return;
	};
	let Some(model) = &mut view.model else {
		return;
	};
	let Some(index) = model.index(key) else {
		return;
	};
	if shift && !in_editor {
		model.extend(index);
	} else {
		model.select(index);
	}
	if !in_editor && !in_output {
		view.refocus = Some(Focus::List);
	}
	app.render();
}

/// Shows `sheet` (or none) in block `id`.
pub fn set_sheet(app: &mut Tern, id: u64, sheet: Option<Sheet>) {
	// The phone has no side sheet: its panes open as the inspector sheet.
	if super::phone::on(app) {
		if let Some(pane) = sheet.and_then(phone::Pane::of) {
			phone::inspector(app, id, pane);
		}
		return;
	}
	// Focus follows the sheet: into it when it opens from elsewhere, back
	// to the cells when it closes holding focus (never left on a hidden
	// node); switching panes from inside it keeps focus there.
	let inside = sheets::holds_focus(app, id);
	app.session.set_notebook_sheet(id, sheet);
	app.render();
	match sheet {
		Some(_) if !inside => sheets::enter(app, id),
		None if inside => {
			if let Some(view) = app
				.stage
				.registered::<crate::view::notebook::NotebookView>(id)
			{
				let scroll = view.scroll(&app.ui);
				app.ui.focus(scroll);
			}
		},
		_ => {},
	}
}

/// Shows `sheet` in block `id`, or hides it when it shows.
pub fn toggle_sheet(app: &mut Tern, id: u64, sheet: Sheet) {
	let now = app
		.session
		.pane(id)
		.and_then(Pane::notebook)
		.and_then(|b| b.sheet);
	set_sheet(app, id, (now != Some(sheet)).then_some(sheet));
}

/// Starts dragging block `id`'s sheet edge.
fn grip_down(app: &mut Tern, id: u64, x: f32, grip: NodeId) {
	let width = app
		.session
		.pane(id)
		.and_then(Pane::notebook)
		.map_or_default(|b| b.sheet_width);
	app.ui.add_class(grip, "dragging");
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	{
		view.grip = Some((x, f32::from(width)));
	}
}

/// Follows the pointer with block `id`'s sheet edge, within the block.
fn grip_move(app: &mut Tern, id: u64, x: f32) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	else {
		return;
	};
	let Some((x0, w0)) = view.grip else {
		return;
	};
	let room = (app.ui.box_size(view.root).w - 320.0).max(f32::from(MIN_SHEET_WIDTH));
	let raw = (w0 + x0 - x).clamp(f32::from(MIN_SHEET_WIDTH), room.min(f32::from(MAX_SHEET_WIDTH)));
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to the sheet's px range"
	)]
	let width = raw.round() as u16;
	let root = view.root;
	app.ui
		.style(root)
		.var("--nb-sheet-w", Length::Px(f32::from(width)));
	app.session.set_notebook_sheet_width(id, width);
}

/// Ends block `id`'s sheet drag.
fn grip_up(app: &mut Tern, id: u64, grip: NodeId) {
	app.ui.remove_class(grip, "dragging");
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	{
		view.grip = None;
	}
	app.render();
}

/// ⌘+ (`step` 1), ⌘− (−1) or ⌘0 (0) in block `id`: the notebook's text
/// size.
fn zoom(app: &mut Tern, id: u64, step: i8) {
	let base = app.session.settings.font_size;
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(id)
	else {
		return;
	};
	let now = view.text_size(base);
	match step {
		0 => view.font = None,
		s if s > 0 => view.set_text_size(now.saturating_add(1), base),
		_ => view.set_text_size(now.saturating_sub(1), base),
	}
}

/// Copies block `id`'s selected cells (command mode; an editor copies its
/// own text); whether it did.
pub fn copy(app: &mut Tern, id: u64) -> bool {
	if editor_focused(app) || mode(app) != Some(Mode::Command) {
		return false;
	}
	ops::copy(app, id, false)
}

/// Pastes clipboard `text` into the focused block in command mode: our own
/// copied cells (the text the clipboard got with them) paste as cells,
/// other text as a new code cell; whether it took it.
pub fn paste(app: &mut Tern, text: &str) -> bool {
	let Some(id) = focused(app) else {
		return false;
	};
	let place = match app.notebooks.paste_at.take() {
		Some((block, place)) if block == id => place,
		_ if mode(app) == Some(Mode::Command) => ops::Place::Below,
		_ => return false,
	};
	ops::paste(app, id, text, place);
	true
}

/// Whether a paste into the focused block may take an image: a markdown
/// cell's editor has focus (it becomes an attachment).
pub fn wants_image(app: &Tern) -> bool {
	let Some(view) = focused(app).and_then(|id| {
		app.stage
			.registered::<crate::view::notebook::NotebookView>(id)
	}) else {
		return false;
	};
	view.editing(&app.ui).is_some_and(|key| {
		view
			.model
			.as_ref()
			.and_then(|m| m.get(key))
			.is_some_and(|c| c.kind == CellKind::Markdown)
	})
}

/// Pastes the clipboard's image into the edited markdown cell as an
/// attachment (`![image.png](attachment:image.png)` at the caret); whether
/// it took it.
pub fn paste_data(app: &mut Tern, data: stencil_window::ClipboardData) -> bool {
	if !wants_image(app) {
		return false;
	}
	let Some(id) = focused(app) else {
		return false;
	};
	match data.image {
		Some(image) => ops::attach_image(app, id, &image),
		None => false,
	}
}

/// ⌘F in the focused block: the notebook's find bar (every cell); whether
/// it took it.
pub fn find(app: &mut Tern) -> bool {
	let Some(id) = focused(app).filter(|&id| {
		app.stage
			.registered::<crate::view::notebook::NotebookView>(id)
			.is_some_and(|v| v.phase == Phase::Ready)
	}) else {
		return false;
	};
	find::open(app, id, false);
	app.render();
	true
}

/// Block `id`'s find bar while it is open.
pub fn find_bar(app: &Tern, id: u64) -> Option<NodeId> {
	app.stage
		.registered::<crate::view::notebook::NotebookView>(id)?
		.find
		.open_root()
}

/// The guard's notebook part: asks Save / Don't Save / Cancel before
/// closing `target` drops unsaved changes. True while it asks (the answer
/// goes on with the close).
pub fn guard_close(app: &mut Tern, target: guard::Target) -> bool {
	let blocks = io::blocks_of(app, target);
	io::ask_close(app, &blocks, io::Then::Close(target))
}

/// Every notebook block of the window.
fn all_blocks(app: &Tern) -> Vec<u64> {
	app.stage
		.registered_views::<crate::view::notebook::NotebookView>()
		.map(|v| v.id)
		.collect()
}

/// A quit begins: what earlier closes settled is asked about again.
pub fn start_quit(app: &mut Tern) {
	let blocks = all_blocks(app);
	io::start_over(app, &blocks);
}

/// [`guard_close`] for quitting: true while it asks (the answer goes on
/// with the quit [`start_quit`] began).
pub fn guard_quit(app: &mut Tern) -> bool {
	let blocks = all_blocks(app);
	io::ask_close(app, &blocks, io::Then::Quit)
}

/// Whether the window's quit waits for saves here that can end: not one to
/// a host out of reach, which waits for it to come back.
pub fn quit_waits(app: &Tern) -> bool {
	matches!(&app.notebooks.after_saves, Some((blocks, io::Then::Quit)) if blocks
		.iter()
		.all(|&id| !io::saving(app, id) || app.session.reaches(hosts::host_of(id))))
}

/// Goes on with a close whose saves ended ([`io::poll_close`]).
pub fn poll_close(app: &mut Tern) -> bool {
	io::poll_close(app)
}

/// Whether [`guard_quit`] would ask, or wait for a save.
pub fn quit_loses(app: &Tern) -> bool {
	app.stage
		.registered_views::<crate::view::notebook::NotebookView>()
		.any(|v| v.loses() || io::saving(app, v.id))
}

/// File menu item ids.
const NEW_ITEM: &str = "notebook.new";
/// Open Notebook….
const OPEN_ITEM: &str = "notebook.open";
/// Save Notebook As… (the focused block's).
const SAVE_AS_ITEM: &str = "notebook.save_as";
/// Export as Python….
const EXPORT_ITEM: &str = "notebook.export_python";

/// `menu` with the File menu's notebook items after it, their ids routed
/// back through [`menu_action`].
pub fn file_menu(_app: &Tern, menu: stencil_window::Menu) -> stencil_window::Menu {
	use stencil_window::Action;
	// The menu bar isn't rebuilt as focus moves: the block items say why
	// when no notebook has focus.
	menu
		.item(Action::new(NEW_ITEM, tr!("blocks.notebook.new_notebook")))
		.item(Action::new(OPEN_ITEM, tr!("blocks.notebook.open_notebook_2")))
		.item(Action::new(SAVE_AS_ITEM, tr!("blocks.notebook.save_notebook_as")))
		.item(Action::new(EXPORT_ITEM, tr!("blocks.notebook.export_notebook_as_python")))
}

/// A File menu item chosen; whether it was one of these.
pub fn menu_action(app: &mut Tern, id: &str) -> bool {
	let block = |app: &mut Tern| {
		let block = focused(app);
		if block.is_none() {
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Info,
				&tr!("blocks.notebook.no_notebook_has_focus"),
				&tr!("blocks.notebook.click_into_a_notebook_block_first"),
			);
		}
		block
	};
	match id {
		NEW_ITEM => new_notebook(app),
		OPEN_ITEM => open_dialog(app),
		SAVE_AS_ITEM => {
			if let Some(id) = block(app) {
				io::ask_save_as(app, id, false);
			}
		},
		EXPORT_ITEM => {
			if let Some(id) = block(app) {
				io::ask_export(app, id, Export::Python);
			}
		},
		_ => return false,
	}
	app.render();
	true
}

/// Opens notebook `file` in a notebook block on its host where `how` says.
///
/// A block already showing it takes focus; returns the block, `None`
/// when the host is not attached. Only this machine's paths are made
/// canonical here: a host's hub names its own.
pub fn open_file(app: &mut Tern, file: FileRef, how: Where) -> Option<u64> {
	#[cfg(native)]
	let file = if hosts::on_this_machine(file.host) {
		FileRef { path: std::fs::canonicalize(&file.path).unwrap_or(file.path), host: file.host }
	} else {
		file
	};
	let id = app.session.new_notebook(file, how);
	app.render();
	id
}

/// Reads loaded notebook cells, retaining source and textual output under the
/// read caps.
pub fn read(app: &Tern, id: u64, caps: &super::read::Caps) -> serde_json::Value {
	use serde_json::json;
	use stencil_notebook::Output;
	let Some(view) = app
		.stage
		.registered::<crate::view::notebook::NotebookView>(id)
	else {
		return json!({ "phase": "loading", "cells": [] });
	};
	let block = app.session.pane(id).and_then(Pane::notebook);
	let mut value = json!({
		"path": block.map(|b| b.path.to_string_lossy()),
		"phase": match &view.phase {
			Phase::Loading => json!("loading"), Phase::Ready => json!("ready"),
			Phase::Failed(message) => json!({ "failed": message }),
		},
		"kernel": view.kernel.state(), "dirty": view.dirty(),
		"active": view.model.as_ref().and_then(Model::active), "cells": [],
	});
	let Some(model) = &view.model else {
		return value;
	};
	let from = caps
		.from
		.unwrap_or(1)
		.saturating_sub(1)
		.min(model.cells.len());
	let clipped = |text: &str| {
		let lines = xutf::lines_str(text, xutf::LineEnds::Lf).count();
		(
			super::read::prefix(text, caps.chars)
				.lines()
				.take(caps.lines)
				.collect::<Vec<_>>()
				.join("\n"),
			lines.saturating_sub(caps.lines),
		)
	};
	let selected = model.cells.iter().enumerate().skip(from).take(caps.rows);
	let cells: Vec<_> = selected
		.map(|(i, c)| {
			let cell_doc = c.doc.borrow();
			let end = if caps.lines >= cell_doc.text.len_lines() {
				cell_doc.text.len()
			} else {
				cell_doc.text.line_to_byte(caps.lines)
			};
			let char_end: usize = cell_doc
				.text
				.chars_at(0)
				.take(caps.chars.min(cell_doc.text.byte_to_char(end)))
				.map(char::len_utf8)
				.sum();
			let source = cell_doc.text.text(0..end.min(char_end));
			let source_lines = cell_doc.text.len_lines();
			let outputs: Vec<_> = c
				.outputs
				.items()
				.iter()
				.take(caps.rows)
				.map(|item| {
					let mut output = match &item.output {
						Output::Error { ename, evalue, .. } => json!({
							"type": "error", "ename": super::read::prefix(ename, caps.chars),
							"evalue": super::read::prefix(evalue, caps.chars),
							"chars_clipped": super::read::prefix(ename, caps.chars).len() < ename.len()
								|| super::read::prefix(evalue, caps.chars).len() < evalue.len(),
						}),
						other => ops::output_kind(other),
					};
					match &item.output {
						Output::Stream { text, .. } => {
							output["chars_clipped"] =
								json!(super::read::prefix(text, caps.chars).len() < text.len());
							let (text, more) = clipped(text);
							output["text"] = json!(text);
							output["more"] = json!(more);
						},
						Output::DisplayData { data, .. } | Output::ExecuteResult { data, .. } => {
							output["mime"] = json!(data.0.keys().collect::<Vec<_>>());
							if let Some(text) = data
								.get(stencil_filetype::mime::TEXT_PLAIN)
								.and_then(serde_json::Value::as_str)
							{
								output["chars_clipped"] =
									json!(super::read::prefix(text, caps.chars).len() < text.len());
								let (text, more) = clipped(text);
								output["text"] = json!(text);
								output["more"] = json!(more);
							}
						},
						Output::Error { traceback, .. } => {
							let mut left = caps.lines;
							let mut chars = caps.chars;
							let mut text = String::new();
							let mut total = 0;
							let mut cut = false;
							for frame in traceback {
								total += xutf::lines_str(frame, xutf::LineEnds::Lf).count();
								for line in frame.lines().take(left) {
									if chars == 0 {
										cut = true;
										break;
									}
									if !text.is_empty() {
										text.push('\n');
										chars -= 1;
									}
									let prefix = super::read::prefix(line, chars);
									cut |= prefix.len() < line.len();
									text.push_str(prefix);
									chars -= prefix.chars().count();
									left -= 1;
								}
							}
							output["text"] = json!(text);
							output["more"] = json!(total.saturating_sub(caps.lines - left));
							output["chars_clipped"] =
								json!(cut || output["chars_clipped"].as_bool().unwrap_or(false));
						},
					}
					output
				})
				.collect();
			json!({
				"index": i, "kind": match c.kind {
					CellKind::Code => "code", CellKind::Markdown => "markdown", CellKind::Raw => "raw",
				},
				"count": c.count, "state": match c.run {
					Run::Idle => "idle", Run::Queued => "queued", Run::Running(_) => "running",
				},
				"source": source, "source_more": source_lines.saturating_sub(caps.lines),
				"source_chars_clipped": char_end < end,
				"outputs_more": c.outputs.items().len().saturating_sub(outputs.len()),
				"outputs": outputs, "tags": c.tags(),
			})
		})
		.collect();
	value["first"] = json!(from + 1);
	value["total"] = json!(model.cells.len());
	value["more"] = json!(model.cells.len().saturating_sub(from + cells.len()));
	value["cells"] = json!(cells);
	value
}

/// Every notebook block's view for `state.notebook_blocks[]`.
pub fn state(app: &Tern) -> serde_json::Value {
	use serde_json::json;
	let focus = app.session.focus_id();
	let blocks: Vec<serde_json::Value> = app
		.stage
		.registered_views::<crate::view::notebook::NotebookView>()
		.map(|view| {
			let block = app.session.pane(view.id).and_then(Pane::notebook);
			let editing = view.editing(&app.ui);
			let mode = if editing.is_some() { "edit" } else { "command" };
			let model = view.model.as_ref();
			let folds = model.map(ops::folds);
			let cells: Vec<serde_json::Value> = model
				.map_or_default(|m| {
					m.cells
						.iter()
						.enumerate()
						.map(|(i, c)| {
							let kind = match c.kind {
								CellKind::Code => "code",
								CellKind::Markdown => "markdown",
								CellKind::Raw => "raw",
							};
							let state = match c.run {
								Run::Idle => "idle",
								Run::Queued => "queued",
								Run::Running(_) => "running",
							};
							json!({
								"index": i,
								"id": c.id,
								"kind": kind,
								"count": c.count,
								"state": state,
								"prompt": cells::prompt(c),
								"lines": c.doc.borrow().text.len_lines(),
								"source": c.source().chars().take(80).collect::<String>(),
								"outputs": c.outputs.items().iter().map(|item| ops::output_kind(&item.output)).collect::<Vec<_>>(),
								"rendered": c.kind != CellKind::Code && c.rendered,
								"input_hidden": c.input_hidden(),
								"output_hidden": c.output_hidden(),
								"folded": folds.as_ref().is_some_and(|f| f.hidden.contains(&c.key)),
								"took_ms": c.took.map(|d| d.as_millis()),
								"tags": c.tags(),
								"edited": c.edited(),
							})
						})
						.collect()
				});
			let selected: Vec<usize> = model.map_or_default(|m| m.selected().collect());
			json!({
				"id": view.id,
				"focused": focus == Some(view.id),
				"path": block.map(|b| b.path.to_string_lossy().into_owned()),
				"python": block.and_then(|b| b.python.as_ref()).map(|p| p.to_string_lossy().into_owned()),
				"sheet": block.and_then(|b| b.sheet).map(Sheet::code),
				"phase": match &view.phase {
					Phase::Loading => json!("loading"),
					Phase::Ready => json!("ready"),
					Phase::Failed(e) => json!({ "failed": e }),
				},
				"dirty": view.dirty(),
				"mode": mode,
				"active": model.and_then(Model::active),
				"selected": selected,
				"editing": editing.and_then(|k| model.and_then(|m| m.index(k))),
				"can_undo": model.is_some_and(Model::can_undo),
				"can_redo": model.is_some_and(Model::can_redo),
				"font": view.text_size(app.session.settings.font_size),
				"kernel": view.kernel.state(),
				"completion": view.complete.state(&app.ui),
				"tooltip": view.tip.state(&app.ui),
				"help": view.help.state(&app.ui),
				"cells": cells,
			})
		})
		.collect();
	serde_json::Value::Array(blocks)
}

/// Whether every notebook block settled (world commands wait for it).
///
/// Loaded, nothing queued or running, no kernel starting, no listing or
/// value its sheets asked the kernel for still out, no image in their cache
/// still loading.
pub fn settled(app: &Tern) -> bool {
	app.stage
		.registered_views::<crate::view::notebook::NotebookView>()
		.all(|v| {
			v.phase != Phase::Loading
			&& !v.busy()
			// The process can answer side requests before announcing readiness.
			&& v.kernel.chip_state() != kernel::Chip::Starting
			&& !sheets::waiting(v)
			&& !phone::waiting(v)
			&& v.file.as_ref().is_none_or(io::File::idle)
		})
		&& !app.notebooks.images.loading(|host| app.files.reaches(host))
}

/// The editor id of cell `key` of block `block`.
///
/// The id is `(0b11 << 62) | key << 40 | index`, with the block given by its
/// index ([`crate::view::editor_block_index`]), as its pane id may not fit.
/// The `EditorHost` callbacks carry only an id.
pub fn code_id(block: u64, key: u32) -> u64 {
	(0b11 << 62)
		| (u64::from(key % CODE_KEYS) << CODE_BLOCK_BITS)
		| (crate::view::editor_block_index(block) & ((1 << CODE_BLOCK_BITS) - 1))
}

/// The block and cell key editor id `id` stands for ([`code_id`]); `None`
/// for other ids.
pub fn code_of(id: u64) -> Option<(u64, u32)> {
	if id >> 62 != 0b11 {
		return None;
	}
	let key = u32::try_from((id >> CODE_BLOCK_BITS) & (u64::from(CODE_KEYS) - 1)).ok()?;
	Some((crate::view::editor_block(id & ((1 << CODE_BLOCK_BITS) - 1))?, key))
}

/// An edit in cell editor `id`: the notebook turns dirty.
pub fn edited(app: &mut Tern, id: u64, tx: &stencil_textbuf::Transaction) {
	let Some((block, key)) = code_of(id) else {
		return;
	};
	if !properties::owns(key) {
		complete::edited(app, block, key, tx);
		inspect::caret_moved(app, block);
	}
	if let Some(view) = app.stage.registered::<NotebookView>(block)
		&& !view.dirty_shown(&app.ui)
	{
		app.render();
	}
}

/// The caret moved in cell editor `id`: the completion list and the tooltip
/// close once it leaves their spot, the Help sheet follows it.
pub fn selection_changed(app: &mut Tern, id: u64) {
	let Some((block, key)) = code_of(id) else {
		return;
	};
	if properties::owns(key) {
		return;
	}
	if let Some(view) = app.stage.registered::<NotebookView>(block) {
		let page = view.scroll(&app.ui);
		CodeHandle::reveal_in_page(&mut app.ui, page);
	}
	complete::caret_moved(app, block);
	inspect::caret_moved(app, block);
	help::follow(app, block);
}

/// A key bubbling out of block `id`'s cell editors: the completion list's
/// and the tooltip's keys while they show.
fn assist_key(doc: &mut Document, id: u64, ev: &mut Event) {
	let assist = doc
		.context::<AssistState>(ev.current)
		.copied()
		.unwrap_or_default();
	let m = ev.mods;
	if ev.key == Some(Key::Escape) && assist.drag_moving {
		ev.prevent();
		ev.stop();
		crate::view::defer(doc, move |app| {
			drag::cancel(app, id);
		});
		return;
	}
	if assist.complete_open
		&& !(m.primary || m.secondary || m.alt || m.shift)
		&& let Some(key) = ev.key
		&& matches!(
			key,
			Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::Enter | Key::Tab | Key::Escape
		) {
		ev.prevent();
		ev.stop();
		crate::view::defer(doc, move |app| complete::handle_key(app, id, key));
		return;
	}
	if assist.tip_open && ev.key == Some(Key::Escape) {
		ev.prevent();
		ev.stop();
		crate::view::defer(doc, move |app| inspect::close(app, id));
		return;
	}
	section_key(doc, ev);
}

/// ← / → in command mode on a heading cell: collapses or expands its
/// section (the cell's caret, which takes no Tab stop).
fn section_key(doc: &mut Document, ev: &mut Event) {
	let m = ev.mods;
	let expand = match ev.key {
		Some(Key::Left) => false,
		Some(Key::Right) => true,
		_ => return,
	};
	if m.primary || m.secondary || m.alt || m.shift {
		return;
	}
	let nb = ev.current;
	if doc.focused() != Some(NotebookPane::scroll(doc, nb)) {
		return;
	}
	let list = doc.component_slot::<NotebookPane>(nb);
	let Some(cell_root) = doc
		.children(list)
		.iter()
		.copied()
		.find(|&n| doc.has_class(n, "active"))
	else {
		return;
	};
	if !doc.has_class(cell_root, "heading") || doc.has_class(cell_root, "h-collapsed") != expand {
		return;
	}
	ev.prevent();
	ev.stop();
	doc.emit(cell_root, cells::CellAction::ToggleHeading);
}

/// Cell editor `id`'s context menu at (`x`, `y`): the text commands, then
/// the cell's run and split.
fn editor_menu_at(
	app: &mut Tern,
	handle: CodeHandle,
	block: u64,
	cell: bool,
	x: f32,
	y: f32,
	at: &stencil_code::MenuContext,
) {
	let stencil_code::MenuContext::Text { selection, read_only, .. } = *at else {
		return;
	};
	use stencil_code::keys::Chord as CodeChord;
	use stencil_ui::EditCommand;
	let item = |label: Cow<'static, str>, keys: &str, disabled: bool, cmd: EditCommand| {
		MenuItem::new(label)
			.sub(menus::spelled(keys))
			.disabled(disabled)
			.on_click(move |doc: &mut Document| stencil_code::command(doc, handle, cmd))
	};
	let code_chord = |label: Cow<'static, str>, c: CodeChord| {
		// Properties' metadata editors get the host's Edit commands, not
		// the code bindings that apply while a cell is editing.
		let keys = match (cell, c) {
			(false, CodeChord::Undo) => menus::spelled("cmd+z"),
			(false, CodeChord::Redo) => menus::spelled("shift+cmd+z"),
			_ => menus::action(&keymap::Action::Code(c)),
		};
		MenuItem::new(label)
			.sub(keys)
			.on_click(move |doc: &mut Document| stencil_code::run_chord(doc, handle, c))
	};
	let mut items = vec![
		code_chord(tr!("blocks.notebook.undo"), CodeChord::Undo),
		code_chord(tr!("blocks.notebook.redo"), CodeChord::Redo),
		MenuItem::separator(),
		item(tr!("blocks.notebook.cut"), "cmd+x", !selection || read_only, EditCommand::Cut),
		item(tr!("blocks.notebook.copy"), "cmd+c", !selection, EditCommand::Copy),
		MenuItem::new(tr!("blocks.notebook.paste"))
			.sub(menus::spelled("cmd+v"))
			.on_click(|doc: &mut Document| {
				crate::view::defer(doc, |app| app.input.paste = Some(super::Paste::Text));
			}),
		item(tr!("blocks.notebook.select_all"), "cmd+a", false, EditCommand::SelectAll),
		MenuItem::separator(),
	];
	if cell {
		items.extend([
			MenuItem::new(tr!("blocks.notebook.find_in_notebook_2"))
				.sub(menus::keycaps(super::commands::Command::Find))
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						find::open(app, block, false);
						app.render();
					});
				}),
			code_chord(tr!("blocks.notebook.toggle_comment"), CodeChord::Comment),
			MenuItem::separator(),
			chord_item(block, NotebookChord::Run, Some(Icon::Play), false),
			chord_item(block, NotebookChord::RunInsertBelow, None, false),
			chord_item(block, NotebookChord::Split, None, false),
		]);
	} else {
		items.pop();
	}
	menus::open_at(app, x, y, items);
}

/// Cell editor `id` asked for text size `px` (pinch, its own keys): the
/// notebook's size.
pub fn set_font_size(app: &mut Tern, id: u64, px: u16) {
	let base = app.session.settings.font_size;
	if let Some((block, _)) = code_of(id)
		&& let Some(view) = app
			.stage
			.registered_mut::<crate::view::notebook::NotebookView>(block)
	{
		view.set_text_size(px, base);
		app.render();
	}
}

/// Cell editor `id` took focus or a press: its cell becomes the selection
/// (edit mode).
pub fn activate(app: &mut Tern, id: u64) {
	let Some((block, key)) = code_of(id) else {
		return;
	};
	if let Some(model) = app
		.stage
		.registered_mut::<crate::view::notebook::NotebookView>(block)
		.and_then(|v| v.model.as_mut())
		&& let Some(index) = model.index(key)
		&& model.selection.active != key
	{
		model.select(index);
		app.render();
	}
}

/// The caret leaves cell editor `id` (`CodeAction::Exit`): Esc goes
/// to command mode; ↑ on its first row and ↓ on its last move to the
/// neighbour cell (its editor, or the selection for rendered markdown).
pub fn code_exit(app: &mut Tern, id: u64, exit: stencil_code::Exit) {
	let Some((block, key)) = code_of(id) else {
		return;
	};
	match exit {
		stencil_code::Exit::Escape | stencil_code::Exit::Leave => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::notebook::NotebookView>(block)
			{
				view.refocus = Some(Focus::List);
			}
		},
		stencil_code::Exit::Up => ops::step_editor(app, block, key, -1),
		stencil_code::Exit::Down => ops::step_editor(app, block, key, 1),
	}
	app.render();
}

#[cfg(test)]
pub(super) mod tests {
	#[cfg(desktop)]
	use super::{HostId, Tern};
	use super::{code_id, code_of};

	/// A new notebook in window `app`, with an unsaved cell.
	#[cfg(desktop)]
	pub(in crate::view) fn draft(app: &mut super::Tern) -> u64 {
		super::new_notebook(app);
		app.render();
		let id = app.session.focus_id().expect("the notebook");
		assert!(app.session.pane(id).is_some_and(|p| p.notebook().is_some()));
		let deadline = web_time::Instant::now() + std::time::Duration::from_secs(10);
		while app
			.stage
			.registered::<super::NotebookView>(id)
			.is_none_or(|view| view.model.is_none())
		{
			assert!(web_time::Instant::now() < deadline, "the notebook never opened");
			app.poll();
			app.render();
			std::thread::sleep(std::time::Duration::from_millis(5));
		}
		add_cell(app, id);
		id
	}

	/// Collapses the input of notebook `id`'s selected cell.
	#[cfg(desktop)]
	pub(in crate::view) fn collapse_cell(app: &mut super::Tern, id: u64) {
		let view = app.stage.registered::<super::NotebookView>(id).unwrap();
		let key = view.model.as_ref().unwrap().selection.active;
		super::ops::toggle_input(app, id, key);
	}

	/// Edits notebook `id`: a new cell.
	#[cfg(desktop)]
	pub(in crate::view) fn add_cell(app: &mut super::Tern, id: u64) {
		use stencil_notebook::CellKind;

		super::ops::insert(app, id, super::ops::Place::Below, CellKind::Code, false);
	}

	#[test]
	fn editor_ids_round_trip_and_stay_out_of_sqlite_s() {
		let id = code_id(42, 7);
		assert_eq!(code_of(id), Some((42, 7)));
		assert_eq!(id >> 62, 0b11);
		assert_eq!(code_of(1 << 63), None, "SQLite's ids are not ours");
		assert_eq!(code_of(5), None);
	}

	#[test]
	fn editor_ids_name_blocks_past_forty_bits() {
		// A window the daemon welcomed as its 300th, and a pane on host 2.
		for block in [1 + 300 * (1 << 32) + 5, (2 << 56) | 7] {
			assert_eq!(code_of(code_id(block, 3)), Some((block, 3)));
			let sqlite = crate::view::sqlite::code_id(block, 9);
			assert_eq!(crate::view::sqlite::code_of(sqlite), Some((block, 9)));
		}
	}

	/// Closing an unsaved notebook again while it asks opens no second
	/// question; once cancelled, closing asks again.
	#[cfg(desktop)]
	#[test]
	fn closing_an_unsaved_notebook_again_keeps_its_one_question() {
		use crate::{
			session::Session,
			settings::{ConfirmClose, Settings},
			view::{Tern, guard},
		};

		let dir = tempfile::tempdir().expect("tmp");
		let settings = Settings {
			shell: String::from("/bin/sh"),
			confirm_close: ConfirmClose::Never,
			..Settings::default()
		};
		let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.session.set_wake(stencil_thread::Wake::Noop);
		let id = draft(&mut app);

		for (button, closes) in [(2, false), (1, true)] {
			for _ in 0..3 {
				let asked = guard::close(&mut app, guard::Target::Pane(id));
				assert_eq!(asked, guard::Closing::Asking);
			}
			let [question] = app.system.dialogs().collect::<Vec<_>>()[..] else {
				panic!("one question for three requests");
			};
			let result = stencil_window::system::DialogResult::Message { button, checked: false };
			stencil_window::system::answer_dialog(&mut app, question, result);
			assert_eq!(app.system.dialogs().count(), 0, "button {button}");
			assert_eq!(app.session.pane(id).is_none(), closes, "button {button}");
		}
	}

	#[cfg(desktop)]
	fn image_host(
		app: &mut Tern,
		name: &str,
		client: crate::daemon::client::Client,
	) -> (HostId, u64) {
		use crate::daemon::{client::Welcome, identity::Identity, wire};

		let welcome = Welcome {
			ids:      1 << 20,
			layout:   None,
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  wire::VERSION,
			plugins:  None,
			window:   None,
		};
		let host = app.session.attach_client(name, client, welcome).unwrap();
		app.session.new_space_on(host, None);
		(host, app.session.focus_id().unwrap())
	}

	#[cfg(desktop)]
	#[test]
	fn a_reused_host_slot_inherits_no_image_reads() {
		use std::path::Path;

		use stencil_term::{Config, Inbox, Screen, SurfaceEnv, Terminal};

		use crate::{
			daemon::{client, wire},
			files::wire as files,
			session::{Session, tests::Played},
			settings::Settings,
		};

		for render_between in [false, true] {
			let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
			app.ui.set_viewport(1280.0, 800.0, 1.0);
			let (first, sent) = client::recording(wire::VERSION, None);
			let (host, pane) = image_host(&mut app, "first", first);
			app.poll();
			let images = app.notebooks.images.clone();
			let show = |app: &mut Tern, pane, name: &str| {
				images.lookup(&mut app.ui, pane, Path::new("/srv"), None, name);
			};
			show(&mut app, pane, "private.png");
			app.deliver_services();
			assert!(
				sent
					.lock()
					.iter()
					.any(|r| matches!(r, wire::Request::File(files::Request::Bytes { .. })))
			);
			show(&mut app, pane, "queued.png");
			app.session.detach_host(host);
			if render_between {
				app.poll();
			}
			let (second, sent) = client::recording(wire::VERSION, None);
			let (reused, pane) = image_host(&mut app, "second", second.clone());
			assert_eq!(reused, host);
			// Unlike the virtual transcript, the chat dock resolves its
			// images during stage sync, before document bindings run.
			let mut screen =
				Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
			screen.set_surface_env(SurfaceEnv { enabled: true, ..SurfaceEnv::default() });
			let open = serde_json::json!({"id": "s1", "mode": "inline", "chat": true});
			let frame = serde_json::json!({"sf": "s1", "s": 1, "ops": [
				["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
					{"id": "preview", "k": "md", "p": {"text": "![a](/srv/private.png) ![b](/srv/new.png)"}}
				]}]
			]});
			screen.feed(format!("\x1b_tsp;o;{open}\x1b\\\x1b_tsp;f;{frame}\x1b\\").as_bytes());
			app.session.pane_mut(pane).unwrap().term =
				Some(Terminal::remote(screen, Played, &Inbox::new()));
			app.render();
			assert_eq!(app.ui.query_all(".md-img").unwrap().len(), 2);
			app.deliver_services();
			let reads = sent
				.lock()
				.iter()
				.filter_map(|r| match r {
					wire::Request::File(files::Request::Bytes { path, .. }) => Some(path.clone()),
					_ => None,
				})
				.collect::<Vec<_>>();
			assert_eq!(reads, ["/srv/private.png", "/srv/new.png"]);
			let pulsing = |app: &Tern| app.ui.query_all(".md-img.loading").unwrap().len();
			assert_eq!(pulsing(&app), 2);
			second.relink(false);
			app.deliver_services();
			assert_eq!(pulsing(&app), 0);
			second.relink(true);
			app.deliver_services();
			assert_eq!(pulsing(&app), 2);
		}
	}

	#[cfg(desktop)]
	#[test]
	fn remote_images_take_read_slots_in_request_order() {
		use std::path::Path;

		use crate::{
			daemon::{client, wire},
			files::wire as files,
			session::Session,
			settings::Settings,
		};

		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let (client, sent) = client::recording(wire::VERSION, None);
		let (_, pane) = image_host(&mut app, "box", client.clone());
		app.poll();
		for name in ["z.png", "a.png", "b.png"] {
			app.notebooks
				.images
				.lookup(&mut app.ui, pane, Path::new("/srv"), None, name);
		}
		assert!(!super::settled(&app));
		let reads = |app: &mut Tern| {
			app.deliver_services();
			std::mem::take(&mut *sent.lock())
				.into_iter()
				.filter_map(|r| match r {
					wire::Request::File(files::Request::Bytes { id, path, .. }) => Some((id, path)),
					_ => None,
				})
				.collect::<Vec<_>>()
		};
		let [(id, first), (_, second)] = &reads(&mut app)[..] else {
			panic!("expected two reads in flight")
		};
		assert_eq!(first, "/srv/z.png");
		assert_eq!(second, "/srv/a.png");
		client.hear(wire::Reply::File(files::Reply::Failed {
			id:    *id,
			error: files::Error::NotFound,
		}));
		assert!(matches!(&reads(&mut app)[..], [(_, path)] if path == "/srv/b.png"));
	}

	/// A picture whose read a dropped connection took with it is read over
	/// the next one, even when the window hears of both at once. One the host
	/// has no file for is not asked for again.
	#[cfg(desktop)]
	#[test]
	fn a_picture_outlasts_a_dropped_connection() {
		use std::path::Path;

		use stencil_markdown_view::Picture;

		use crate::{
			daemon::{client, wire},
			files::wire as files,
			session::Session,
			settings::Settings,
		};

		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let (client, sent) = client::recording(wire::VERSION, None);
		let (host, pane) = image_host(&mut app, "box", client.clone());
		app.poll();
		let show = |app: &mut Tern, pane, path: &str| {
			let images = app.notebooks.images.clone();
			images
				.lookup(&mut app.ui, pane, Path::new("/srv"), None, path)
				.1
		};
		// Only what was woken runs, as in a window.
		let asked = |app: &mut Tern| -> Vec<u64> {
			app.deliver_services();
			let sent = std::mem::take(&mut *sent.lock());
			sent
				.into_iter()
				.filter_map(|request| match request {
					wire::Request::File(files::Request::Bytes { id, .. }) => Some(id),
					_ => None,
				})
				.collect()
		};

		let path = "/srv/a.svg";
		assert_eq!(show(&mut app, pane, path), Picture::Queued);
		assert_eq!(asked(&mut app).len(), 1);
		app.session.new_space_on(host, None);
		let other = app.session.focus_id().unwrap();
		assert!(matches!(show(&mut app, other, path), Picture::Loading { .. }));
		client.relink(false);
		assert!(asked(&mut app).is_empty());
		assert_eq!(show(&mut app, other, path), Picture::Queued);
		assert!(super::settled(&app));
		app.session.close_pane(pane);
		assert!(app.session.pane(pane).is_none());
		client.relink(true);
		assert_eq!(asked(&mut app).len(), 1);
		assert!(matches!(show(&mut app, other, path), Picture::Loading { .. }));
		client.relink(false);
		client.relink(true);
		let [id] = asked(&mut app)[..] else {
			panic!("asked for once more")
		};
		let (tx, rx) = flume::unbounded();
		let images = app.notebooks.images.clone();
		images.set_wake(stencil_thread::Wake::Channel(tx));
		let bytes = bytes::Bytes::from_static(
			br#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><path d="M0 0H4V4Z"/></svg>"#,
		);
		client.hear(wire::Reply::File(files::Reply::Bytes {
			id,
			offset: 0,
			size: bytes.len() as u64,
			bytes,
			last: true,
		}));
		assert!(asked(&mut app).is_empty());
		// Only the decoder keeps a sender now: a dropped reply fails instead of
		// hanging.
		images.set_wake(app.notebooks.wake());
		rx.recv().unwrap();
		images.poll();
		assert!(matches!(show(&mut app, other, path), Picture::Vector { .. }));
		for (path, dropped) in [("/srv/b.png", false), ("/srv/c.png", true)] {
			assert_eq!(show(&mut app, other, path), Picture::Queued);
			let [id] = asked(&mut app)[..] else {
				panic!("asked once")
			};
			let error = files::Error::NotFound;
			client.hear(wire::Reply::File(files::Reply::Failed { id, error }));
			if dropped {
				client.relink(false);
				client.relink(true);
			}
			assert!(asked(&mut app).is_empty());
			assert!(matches!(show(&mut app, other, path), Picture::Missing));
		}
	}

	/// A notebook on a host whose daemon predates notebook sessions loads
	/// through its hub but shows the too-old bar, and runs nothing there.
	#[cfg(desktop)]
	#[test]
	fn a_notebook_on_a_host_too_old_for_kernels_shows_the_too_old_bar() {
		use std::{path::PathBuf, time::Duration};

		use crate::{
			daemon::{client::Client, wire},
			session::{
				Session,
				file::{FileRef, Where},
			},
			settings::Settings,
			view::Tern,
		};

		let dir = tempfile::tempdir().expect("tmp");
		let socket = crate::daemon::private_socket(dir.path());
		let path = socket.clone();
		stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
			.spawn(move || crate::daemon::serve(&path))
			.expect("daemon thread");
		let deadline = web_time::Instant::now() + Duration::from_secs(5);
		let (client, welcome) = loop {
			match Client::connect_to(&socket) {
				Ok(attached) => break attached,
				Err(error) => {
					assert!(web_time::Instant::now() < deadline, "no daemon: {error}");
					std::thread::sleep(Duration::from_millis(5));
				},
			}
		};
		client.pretend_level(wire::NOTEBOOK_LEVEL - 1);
		let mut app = Tern::new(Session::new(Settings::default(), dir.path().to_path_buf(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let host = app
			.session
			.attach_client("box", client, welcome)
			.expect("the host attaches");
		let file = FileRef { host, path: PathBuf::from("/srv/nb/a.ipynb") };
		let id = super::open_file(&mut app, file, Where::Default).expect("the block opens");
		app.render();
		let name = app
			.session
			.host(host)
			.map(|h| h.name.clone())
			.expect("the host");
		let (title, detail) = super::kernel::note(&app, id).expect("the too-old note");
		assert_eq!(title, format!("{name} runs an older Tern"));
		assert!(detail.ends_with("to run notebooks there."), "{detail}");
		let view = app
			.stage
			.registered::<crate::view::notebook::NotebookView>(id)
			.expect("the view mounts");
		let note = view.note(&app.ui);
		assert!(app.ui.attr(note, "hidden").is_none(), "the bar shows");
		super::kernel::start(&mut app, id);
		let view = app
			.stage
			.registered::<crate::view::notebook::NotebookView>(id)
			.expect("the view");
		assert!(!view.kernel.started(), "nothing starts on the host");
		assert!(
			view
				.kernel
				.dead
				.as_deref()
				.is_some_and(|d| d.contains("older Tern"))
		);
	}
}
