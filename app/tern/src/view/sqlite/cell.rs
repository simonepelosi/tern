//! The Edit Cell sheet (DB4S's Edit Database Cell dock): the current
//! cell's value as text, right-to-left text, bytes, an image, JSON, XML,
//! SVG or an SQL expression, editable when the cell is.
//!
//! The grids hand their current cell over ([`follow`]; a double-click
//! [`open`]s the sheet on it); Apply (⌘⏎) writes the edited value back
//! through Browse Data (`browse::apply_cell`, an `UPDATE` in the block's
//! savepoints). Cells of query results, views without a key and read-only
//! databases are shown read-only, as in DB4S.
//!
//! ```text
//! .sq-cell
//!   .sq-ce-head   [Mode ▾]  albums · row 3 · meta        read-only
//!   .sq-ce-bar    Auto-switch · Wrap · Format · Sort keys   ⤓ ⤒ ↗ ∅ ⋯
//!   .sq-ce-body   code view | RTL text | hex editor | image (SVG: both)
//!   .sq-ce-ext    the external-app banner (Apply from file / Cancel)
//!   .sq-ce-foot   Type: Valid JSON; Size: 112 characters     [Apply ⌘⏎]
//! ```
//!
//! Modes follow DB4S (`EditDialog`): the data's kind picks one when
//! Auto-switch is on (`data::kind_of`: image → Image, SVG → SVG, bytes →
//! Binary, JSON, XML, right-to-left text, text); switching modes carries
//! the edited buffer over. JSON and XML pretty-print on load and compact
//! on Apply when Auto-format is on (JSON keys sorted with Sort keys);
//! invalid data is underlined where it breaks and Apply asks before
//! writing it anyway. Evaluation runs `SELECT <text>` and stores the
//! result (as a blob unless it is text). Set as NULL empties the editor
//! and writes `NULL` on Apply; Esc discards the edits. Import reads a file
//! into the editor (Save file reference: its path as text), Export writes
//! the buffer (Binary mode: also as a hex dump), Open in external
//! application writes it to a temporary file, opens that, watches it and
//! offers to apply the saved file; Open in default application opens the
//! text as a URL or path (relative to the database's folder). Insert (or
//! the foot's chip) switches every editor between inserting (the start)
//! and overwriting.
//!
//! Unapplied edits are resolved before anything replaces them: switching
//! to another cell, the editor turning read-only, or a caller of
//! [`resolve_then`] asks Apply or Discard first. Apply writes to the
//! edited cell even while its invalid-data box or evaluation is pending;
//! the next cell shows, and what waited runs, only once the edits are
//! written or discarded (Cancel keeps them and runs nothing).

mod hex;

use std::{
	cell::RefCell,
	fmt::{self, Write as _},
	num::ParseIntError,
	path::{Path, PathBuf},
	rc::Rc,
	str::FromStr,
	sync::Arc,
};

use stencil_code::{
	CodeAction, CodeData, CodeHandle, CodeSource, Diagnostic, Document as CodeDocument, FileMeta,
	Layout, MenuContext,
};
use stencil_db::sqlite::{
	ObjectId, Value,
	data::{self, Kind, json, xml},
	ops::{Op, Reply, Ticket},
};
use stencil_editor::{EditorPolicy, ImageHandle, Zoom};
#[cfg(native)]
use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_kit::{
	Chip, Kbds, MenuChild, MenuItem, Select, SelectAction, SelectOption, SubmitPolicy, TextArea,
	TextAreaAction, TextAreaHandle, ToastLevel, Toolbar,
};
use stencil_textbuf::{Rope, Transaction};
use stencil_ui::{Document, EventKind, FieldBehavior, Key, NodeId, Signal, Tag, css::Length, ui};
use stencil_window::{
	grammar::{Arg, Grammar, OnOff},
	system::{DialogResult, FileFilter, MessageBox, MessageKind, OpenDialog, SaveDialog},
};
use tern_icons::Icon;

use self::hex::HexEditor;
use super::SqliteView;
use crate::{
	session::{
		Pane,
		sqlite::{Area, Sheet, SqliteBlock},
	},
	settings::sqlite::SqliteSettings,
	view::{
		Tern,
		keymap::{SqliteChord, sqlite::cell::Key as Chord},
		menus,
	},
};

/// The editor slot of the sheet's code, hex and image views
/// (`super::code_id(block, SLOT)`).
pub const SLOT: u32 = 0xffff;
/// How often an externally edited file is checked (ms).
const WATCH_MS: f64 = 1000.0;
/// Whether the sheet names this window's paths (a file reference, the
/// external editor): not in a browser tab, whose pages name none (import
/// and export go through the browser's chooser and downloads there).
const WINDOW_PATHS: bool = cfg!(native);

/// The grid a cell comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
	/// Browse Data's table grid (editable when the table is).
	Browse,
	/// Execute SQL's results grid (read-only).
	Execute,
}

/// The cell Edit Cell shows: where it is, what it holds, whether it may
/// change. The grids hand it over through [`follow`] and [`open`]; Apply
/// hands it back to `browse::apply_cell` with the new value.
#[derive(Clone, Debug, PartialEq)]
pub struct CellRef {
	/// Its grid.
	pub source:   Source,
	/// The browsed table (`None` for results).
	pub table:    Option<ObjectId>,
	/// The model row, 0-based.
	pub row:      usize,
	/// The model column, 0-based (the rowid column excluded).
	pub column:   usize,
	/// The column's name.
	pub name:     String,
	/// The row's identity for writing back (the grid's rowid value;
	/// `NULL` for results); opaque here.
	pub key:      Value,
	/// The value.
	pub value:    Value,
	/// Whether Apply may write it (an editable table, not read-only).
	pub editable: bool,
}

impl CellRef {
	/// Whether `other` is the same cell (perhaps with another value).
	fn same(&self, other: &Self) -> bool {
		self.source == other.source
			&& self.table == other.table
			&& self.column == other.column
			&& if self.source == Source::Browse {
				self.key == other.key
			} else {
				self.row == other.row
			}
	}
}

/// An editor mode (DB4S's Mode combo, plus SVG: a preview over its XML).
/// Scenarios spell it by its [`Mode::code`] (`sqlite cell mode json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Grammar)]
pub enum Mode {
	/// Plain text.
	#[op("text")]
	Text,
	/// Right-to-left text.
	#[op("rtl")]
	RtlText,
	/// Bytes in the hex editor.
	#[op("binary")]
	Binary,
	/// An image.
	#[op("image")]
	Image,
	/// JSON, validated and formatted.
	#[op("json")]
	Json,
	/// XML, validated and formatted.
	#[op("xml")]
	Xml,
	/// An SVG image with its source.
	#[op("svg")]
	Svg,
	/// An SQL expression, evaluated on Apply.
	#[op("evaluation")]
	Evaluation,
}

impl Mode {
	/// Every mode, in the combo's order.
	pub const ALL: [Self; 8] = [
		Self::Text,
		Self::RtlText,
		Self::Binary,
		Self::Image,
		Self::Json,
		Self::Xml,
		Self::Svg,
		Self::Evaluation,
	];

	/// What the combo calls it.
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Text => tr!("sqlite.cell.text"),
			Self::RtlText => tr!("sqlite.cell.rtl_text"),
			Self::Binary => tr!("sqlite.cell.binary"),
			Self::Image => tr!("sqlite.cell.image"),
			Self::Json => tr!("sqlite.cell.json"),
			Self::Xml => tr!("sqlite.cell.xml"),
			Self::Svg => tr!("sqlite.cell.svg"),
			Self::Evaluation => tr!("sqlite.cell.evaluation"),
		}
	}

	/// Its word (`data-mode`, `state`), as scenarios spell it (`Display`)
	/// without allocating.
	pub const fn code(self) -> &'static str {
		match self {
			Self::Text => "text",
			Self::RtlText => "rtl",
			Self::Binary => "binary",
			Self::Image => "image",
			Self::Json => "json",
			Self::Xml => "xml",
			Self::Svg => "svg",
			Self::Evaluation => "evaluation",
		}
	}

	/// The mode Auto-switch picks for `kind` (DB4S `updateCellInfoAndMode`;
	/// SVG gets its own mode here).
	pub const fn for_kind(kind: Kind) -> Self {
		match kind {
			Kind::Null | Kind::Text => Self::Text,
			Kind::RtlText => Self::RtlText,
			Kind::Json => Self::Json,
			Kind::Xml => Self::Xml,
			Kind::Svg { .. } => Self::Svg,
			Kind::Image(_) => Self::Image,
			Kind::Binary => Self::Binary,
		}
	}

	/// Whether the code view edits it.
	const fn coded(self) -> bool {
		matches!(self, Self::Text | Self::Json | Self::Xml | Self::Svg | Self::Evaluation)
	}

	/// The file name its highlighting is chosen by.
	const fn grammar_path(self) -> &'static str {
		match self {
			Self::Json => "cell.json",
			Self::Xml | Self::Svg => "cell.xml",
			Self::Evaluation => "cell.sql",
			_ => "cell.txt",
		}
	}

	/// Its icon.
	const fn icon(self) -> Icon {
		match self {
			Self::Text => Icon::Type,
			Self::RtlText => Icon::AlignRight,
			Self::Binary => Icon::Binary,
			Self::Image => Icon::Image,
			Self::Json => Icon::Braces,
			Self::Xml => Icon::Code,
			Self::Svg => Icon::Vector,
			Self::Evaluation => Icon::Run,
		}
	}
}

/// A native dialog the sheet opened.
pub enum Asked {
	/// "Apply the edited data?" before the sheet moves on (button 0
	/// applies, 1 discards, 2 cancels when offered).
	Unsaved,
	/// "Invalid data for this mode": button 0 writes `value` anyway to
	/// the edited cell; Cancel keeps the edits.
	Invalid(Value),
	/// Import a file (`reference`: its path as text).
	Import {
		/// Save file reference.
		reference: bool,
	},
	/// Export the buffer (`dump`: as a readable hex dump).
	Export {
		/// A hex dump.
		dump: bool,
	},
	/// The buffer offered as a download (a browser tab).
	Saved,
}

/// A cell open in another application.
struct External {
	/// The temporary file.
	path:    PathBuf,
	/// Its modification time when written.
	written: Option<std::time::SystemTime>,
	/// The file changed since.
	changed: bool,
	/// When to look again (ms).
	next:    f64,
}

/// An op the sheet waits on.
enum Job {
	/// A cell read by `sqlite cell load`: the cell, its value and row to
	/// come.
	#[cfg(native)]
	Load(Ticket, CellRef),
	/// An evaluation for `cell`.
	Eval(Ticket, CellRef),
}

/// What runs once unapplied edits are applied or discarded.
type Then = Box<dyn FnOnce(&mut Tern)>;

/// Unapplied edits being resolved before the sheet moves on (DB4S
/// resolves the old buffer before a cell switch): an "apply the edited
/// data?" box, an "apply invalid data anyway?" box or an evaluation is
/// pending.
struct Resolving {
	/// The edited cell: Apply writes here, whatever the grids show
	/// meanwhile.
	cell: CellRef,
	/// The cell the grids moved to meanwhile, followed once the edits are
	/// applied or discarded.
	next: Next,
	/// What runs after Apply's write or Discard, in order; Cancel drops it.
	then: Vec<Then>,
}

/// Where the grids moved while edits were being resolved.
enum Next {
	/// They did not move.
	Stay,
	/// They moved to this cell (`None`: no cell).
	To(Option<CellRef>),
}

/// Actions emitted by the Edit Cell sheet.
#[derive(Clone)]
enum CellAct {
	Mode(Mode),
	Toggle(Toggle),
	Import,
	Export,
	SetNull,
	More(NodeId),
	ExternalApply,
	ExternalCancel,
	ToggleOverwrite,
	Apply,
}

struct CellPaneProps<'a> {
	has_cell:       bool,
	wrap:           bool,
	font_px:        Option<f32>,
	mode:           Mode,
	place:          String,
	place_title:    String,
	read_only:      bool,
	why:            String,
	auto_switch:    bool,
	indent_compact: bool,
	sort_keys:      bool,
	unshown:        bool,
	note_title:     &'a str,
	note_detail:    &'a str,
	null_mark:      Option<&'a str>,
	ext_on:         bool,
	ext_changed:    bool,
	ext_text:       String,
	ext_title:      String,
	error:          String,
	overwrite:      bool,
	modified:       bool,
	import_title:   String,
	export_title:   String,
	null_title:     String,
}

impl Default for CellPaneProps<'_> {
	fn default() -> Self {
		Self {
			has_cell:       false,
			wrap:           false,
			font_px:        None,
			mode:           Mode::Text,
			place:          String::new(),
			place_title:    String::new(),
			read_only:      true,
			why:            String::new(),
			auto_switch:    true,
			indent_compact: true,
			sort_keys:      false,
			unshown:        false,
			note_title:     "",
			note_detail:    "",
			null_mark:      None,
			ext_on:         false,
			ext_changed:    false,
			ext_text:       String::new(),
			ext_title:      String::new(),
			error:          String::new(),
			overwrite:      false,
			modified:       false,
			import_title:   String::new(),
			export_title:   String::new(),
			null_title:     String::new(),
		}
	}
}

impl CellPaneProps<'_> {
	/// The returned hosts are used only on first mount. Later patches keep
	/// the native editors, their selection and their documents in place.
	fn patch(
		self,
		doc: &mut Document,
		root: NodeId,
		rtl: NodeId,
		hex: NodeId,
		info: &Signal<String>,
		apply_keys: &[std::borrow::Cow<'static, str>],
	) -> (NodeId, NodeId, NodeId) {
		let p = self;
		let mode_opts: Vec<SelectOption<String>> = Mode::ALL
			.iter()
			.enumerate()
			.map(|(i, m)| SelectOption::new(i.to_string(), m.label()).icon(m.icon()))
			.collect();
		let mode_idx = Mode::ALL.iter().position(|&m| m == p.mode).unwrap_or(0);
		let mode_sel = Select::default()
			.options(mode_opts)
			.value(mode_idx.to_string())
			.label(tr!("sqlite.cell.mode"))
			.sm(true);
		let ro_chip = Chip::<()>::default()
			.label(tr!("sqlite.cell.read_only"))
			.class(if p.read_only {
				"sq-chip ro on"
			} else {
				"sq-chip ro"
			})
			.title(p.why);
		let show_image = matches!(p.mode, Mode::Image | Mode::Svg) && !p.unshown;
		let show_wrap = matches!(
			p.mode,
			Mode::Text | Mode::RtlText | Mode::Json | Mode::Xml | Mode::Svg | Mode::Evaluation
		);
		let show_ovr = p.mode != Mode::Image && !p.unshown && !p.read_only;
		let dis = p.read_only.then_some("");
		let sort_dis = (!p.indent_compact).then_some("");
		let (ovr_label, ovr_title) = if p.overwrite {
			(tr!("sqlite.cell.overwrite"), tr!("sqlite.cell.overwrite_hint"))
		} else {
			(tr!("sqlite.cell.insert"), tr!("sqlite.cell.insert_hint"))
		};
		let (apply_title, kbds) = super::chord_button(SqliteChord::Cell(Chord::Apply), apply_keys);
		let mut bar = NodeId::default();
		let mut mode_button = NodeId::default();
		let mut tools = NodeId::default();
		let mut code_box = NodeId::default();
		let mut image_box = NodeId::default();
		ui!(patch doc, root =>
			<section class="sq-sheet-pane sq-cell" aria-label={tr!("sqlite.cell.edit_cell")}>
				<div class="sq-empty" class:off={p.has_cell}>
					<span class="sq-ring"><i:pen/></span>
					<div class="sq-empty-t">{tr!("sqlite.cell.no_cell_selected")}</div>
					<div class="sq-empty-s">{tr!("sqlite.cell.select_a_cell_in_browse_or_in")}</div>
				</div>
				<div class="sq-ce" class:on={p.has_cell} class:wrap={p.wrap}
					data-mode={p.mode.code()} style:--sq-ce-font={p.font_px.map(Length::Px)}>
					<div class="sq-ce-head">
						<span class="sq-ce-mode">
							<Select ref={&mut mode_button} props={mode_sel}
								on:action={move |doc, node, act: &SelectAction| {
									let SelectAction::Change(v) = act;
									if let Ok(idx) = v.parse::<usize>()
										&& let Some(&m) = Mode::ALL.get(idx)
									{
										doc.emit(node, CellAct::Mode(m));
									}
									true
								}}/>
						</span>
						<span class="sq-ce-place" title={p.place_title}>{p.place}</span>
						<span class="sq-sp"/>
						<Chip props={ro_chip}/>
					</div>
					<div ref={&mut bar} class="sq-ce-bar" aria-label={tr!("sqlite.cell.edit_cell_2")}>
						<button class="sq-ce-tg" class:on={p.auto_switch} role="switch"
							aria-checked={if p.auto_switch { "true" } else { "false" }}
							title={tr!("sqlite.cell.automatically_adjust_the_editor_mode_to_the")}
							on:click={CellAct::Toggle(Toggle::AutoSwitch)}><i:check/>{tr!("sqlite.cell.auto")}</button>
						<button class="sq-ce-tg" class:on={p.wrap} class:off={!show_wrap} role="switch"
							aria-checked={if p.wrap { "true" } else { "false" }}
							title={tr!("sqlite.cell.word_wrap")}
							on:click={CellAct::Toggle(Toggle::Wrap)}><i:check/>{tr!("sqlite.cell.wrap")}</button>
						<button class="sq-ce-tg" class:on={p.indent_compact} role="switch"
							aria-checked={if p.indent_compact { "true" } else { "false" }}
							title={tr!("sqlite.cell.auto_format_pretty_print_on_loading_compact")}
							on:click={CellAct::Toggle(Toggle::Format)}><i:check/>{tr!("sqlite.cell.format")}</button>
						<button class="sq-ce-tg" class:on={p.sort_keys} disabled={sort_dis} role="switch"
							aria-checked={if p.sort_keys { "true" } else { "false" }}
							title={tr!("sqlite.cell.sort_keys_when_pretty_print_is_on")}
							on:click={CellAct::Toggle(Toggle::SortKeys)}><i:check/>{tr!("sqlite.cell.sort_keys")}</button>
						<span class="sq-sp"/>
						<span ref={&mut tools} class="sq-ce-tools" class:on={show_image}/>
						<button class="icon-btn sq-hb" disabled={dis}
							aria-label={tr!("sqlite.cell.import_from_file")} title={p.import_title}
							on:click={CellAct::Import}><i:download/></button>
						<button class="icon-btn sq-hb"
							aria-label={tr!("sqlite.cell.export_to_file")} title={p.export_title}
							on:click={CellAct::Export}><i:share/></button>
						<button class="icon-btn sq-hb" disabled={dis}
							aria-label={tr!("sqlite.cell.set_as_null")} title={p.null_title}
							on:click={CellAct::SetNull}><i:slash-circle/></button>
						<button class="icon-btn sq-hb" aria-label={tr!("sqlite.cell.more_cell_actions")}
							title={tr!("sqlite.cell.more_cell_actions")}
							on:click={move |doc, ev| doc.emit(ev.current, CellAct::More(ev.current))}><i:more/></button>
					</div>
					<div class="sq-ce-body">
						<div ref={&mut code_box} class="sq-ce-code" class:on={p.mode.coded() && !p.unshown}/>
						{rtl}
						{hex}
						<div ref={&mut image_box} class="sq-ce-image" class:on={show_image}/>
						<div class="sq-ce-note" class:on={p.unshown} role="note">
							<span class="sq-ring"><i:eye-off/></span>
							<div class="sq-empty-t">{p.note_title}</div>
							<div class="sq-empty-s">{p.note_detail}</div>
						</div>
						<span class="sq-ce-null" class:on={p.null_mark.is_some()} aria-hidden="true">
							{p.null_mark.unwrap_or_default()}
						</span>
					</div>
					<div class="sq-ce-ext" class:on={p.ext_on} class:changed={p.ext_changed} role="status">
						<i:open/>
						<span class="sq-ce-ext-t" title={p.ext_title}>{p.ext_text}</span>
						<button class="btn sm" on:click={CellAct::ExternalApply}>{tr!("sqlite.cell.apply_from_file")}</button>
						<button class="btn sm quiet" on:click={CellAct::ExternalCancel}>{tr!("sqlite.cell.cancel")}</button>
					</div>
					<div class="sq-ce-foot">
						<span class="sq-ce-msgs">
							<span class="sq-ce-info" bind:attr:title={info} bind:text={info}/>
							<span class="sq-ce-err" class:on={!p.error.is_empty()} role="alert">{p.error}</span>
						</span>
						<button class="sq-chip sq-ce-ovr" class:on={show_ovr} class:ovr={p.overwrite}
							title={ovr_title} aria-pressed={if p.overwrite { "true" } else { "false" }}
							on:click={CellAct::ToggleOverwrite}>{ovr_label}</button>
						<button class="btn sm sq-ce-apply" class:dirty={p.modified} disabled={dis}
							title={apply_title} on:click={CellAct::Apply}>
							<span class="lbl">{tr!("sqlite.cell.apply")}</span><Kbds props={kbds}/>
						</button>
					</div>
				</div>
			</section>
		);
		Toolbar::attach(doc, bar);
		doc.set_attr(mode_button, "title", tr!("sqlite.cell.editor_mode"));
		(code_box, image_box, tools)
	}
}

struct OptDoc(Rc<RefCell<Option<CodeDocument>>>);

impl CodeData for OptDoc {
	fn with_doc(&self, f: &mut dyn FnMut(&mut CodeDocument)) -> bool {
		let Ok(mut guard) = self.0.try_borrow_mut() else {
			return false;
		};
		let Some(doc) = guard.as_mut() else {
			return false;
		};
		f(doc);
		true
	}
}

/// The Edit Cell sheet.
pub struct CellView {
	/// `.sq-sheet-pane.sq-cell`.
	pub root:    NodeId,
	/// The code view.
	code:        CodeHandle,
	/// Its document.
	doc:         Rc<RefCell<Option<CodeDocument>>>,
	/// The right-to-left text field.
	rtl:         TextAreaHandle,
	/// The hex editor.
	hex:         HexEditor,
	/// The image view.
	image:       ImageHandle,
	/// Note shown instead of data: title & detail.
	note_title:  String,
	note_detail: String,
	/// The cell.
	cell:        Option<CellRef>,
	/// The mode.
	mode:        Mode,
	/// The editor holds `NULL`.
	null:        bool,
	/// The byte order mark removed from the text.
	bom:         Vec<u8>,
	/// The bytes the editors were filled with (the image's, unchanged
	/// text the mode can't show).
	data:        Vec<u8>,
	/// The editor shows a note instead of the data.
	unshown:     bool,
	/// Edits not applied yet.
	modified:    bool,
	/// Apply is refused.
	read_only:   bool,
	/// Why, for the refusal.
	why:         std::borrow::Cow<'static, str>,
	/// The cell needs loading once the sheet shows.
	stale:       bool,
	/// The JSON or XML error Apply found.
	invalid:     Option<data::Invalid>,
	/// Jobs.
	jobs:        Vec<Job>,
	/// The external edit.
	external:    Option<External>,
	/// Unapplied edits being resolved (a box or an evaluation is pending).
	resolving:   Option<Resolving>,
	/// Becoming read-only waits for the unapplied edits to be resolved.
	ro_due:      bool,
	/// Apply's write is running (its own follow refreshes the value).
	writing:     bool,
	/// Typing replaces instead of inserting, in every editor (DB4S:
	/// Insert; insertion at first).
	overwrite:   bool,
	/// The window's waker (the code view's highlighting, the image).
	waker:       stencil_thread::Wake,
	/// The settings last applied (wrap, font size), and whether the phone
	/// shell showed (it hides the line-number gutter).
	applied:     Option<(bool, u8, bool)>,
	/// The info line updates independently as the caret moves.
	info:        Signal<String>,

	/// The pane resolves shared shortcuts; editor-only patches reuse them.
	pub(super) apply_keys: Vec<std::borrow::Cow<'static, str>>,
}

/// Mounts block `id`'s Edit Cell sheet into `parent`.
pub fn mount(ui: &mut Document, parent: NodeId, id: u64, waker: stencil_thread::Wake) -> CellView {
	let props = CellPaneProps {
		import_title: title(Chord::Import),
		export_title: title(Chord::Export),
		null_title: title(Chord::SetNull),
		..CellPaneProps::default()
	};
	let root = ui.create(Tag::Section);
	ui.append(parent, root);
	let rtl = TextArea::<()>::default()
		.label(tr!("sqlite.cell.right_to_left_text"))
		.spellcheck(false)
		.submit_policy(SubmitPolicy::Never)
		.render(ui, root);
	ui.add_class(rtl.root, "sq-ce-rtl");
	ui.set_attr(rtl.input, "dir", "rtl");
	ui.on_action(rtl.root, move |doc, act: &TextAreaAction| {
		if matches!(act, TextAreaAction::Input(_)) {
			crate::view::defer(doc, move |app| rtl_input(app, id));
		}
		true
	});
	let hex = HexEditor::mount(ui, root, id);
	let info = Signal::new(String::new());
	let (code_box, image_box, tools) = props.patch(ui, root, rtl.root, hex.root, &info, &[]);
	let doc: Rc<RefCell<Option<CodeDocument>>> = Rc::new(RefCell::new(None));
	let source: CodeSource = Rc::new(OptDoc(Rc::clone(&doc)));
	let code = CodeHandle::mount(ui, code_box, source, Layout::Block);
	ui.provide(code.root(), crate::view::keys::code_policy());
	ui.on_action::<CodeAction>(code.root(), move |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| match action {
			CodeAction::Edited(tx) => edited(app, id, &tx),
			CodeAction::Refused => refused(app, id),
			CodeAction::Menu { x, y, at } => menu(app, id, x, y, &at),
			_ => {},
		});
		true
	});
	let image = ImageHandle::mount(ui, image_box, tools);
	let policy_waker = waker.clone();
	ui.provide(image.root(), EditorPolicy {
		waker: Some(Rc::new(move |_, _| policy_waker.clone())),
		..EditorPolicy::default()
	});
	ui.on(root, EventKind::KeyDown, move |doc, ev| {
		if ev.key == Some(Key::Other(stencil_ui::Code::Insert)) {
			ev.prevent();
			ev.stop();
			crate::view::defer(doc, move |app| toggle_overwrite(app, id));
		}
	});
	ui.on_action(root, move |doc, act: &CellAct| {
		let act = act.clone();
		crate::view::defer(doc, move |app| match act {
			CellAct::Mode(mode) => set_mode(app, id, mode),
			CellAct::Toggle(which) => toggle(app, id, which),
			CellAct::Import => ask_import(app, id, false),
			CellAct::Export => ask_export(app, id, false),
			CellAct::SetNull => set_null(app, id),
			CellAct::More(anchor) => {
				let items = cell_items(app, id);
				crate::view::menus::toggle_below(app, anchor, items);
			},
			CellAct::ExternalApply => external_apply(app, id),
			CellAct::ExternalCancel => external_cancel(app, id),
			CellAct::ToggleOverwrite => toggle_overwrite(app, id),
			CellAct::Apply => apply(app, id),
		});
		true
	});
	CellView {
		root,
		code,
		doc,
		rtl,
		hex,
		image,
		note_title: String::new(),
		note_detail: String::new(),
		cell: None,
		mode: Mode::Text,
		null: false,
		bom: Vec::new(),
		data: Vec::new(),
		unshown: false,
		modified: false,
		read_only: true,
		why: tr!("sqlite.cell.no_cell_is_selected"),
		stale: false,
		invalid: None,
		jobs: Vec::new(),
		external: None,
		resolving: None,
		ro_due: false,
		writing: false,
		overwrite: false,
		waker,
		applied: None,
		info,
		apply_keys: Vec::new(),
	}
}

impl CellView {
	/// A sheet toggle reveals the last cell followed, which can differ
	/// from the grid's selection (for instance after cancelling a move).
	pub(super) fn follows_browse_cell(
		&self,
		table: &ObjectId,
		row: usize,
		column: usize,
		key: &Value,
	) -> bool {
		self.cell.as_ref().is_some_and(|cell| {
			cell.source == Source::Browse
				&& cell.table.as_ref() == Some(table)
				&& cell.row == row
				&& cell.column == column
				&& &cell.key == key
		})
	}

	/// Whether jobs run (a cell read, an evaluation).
	pub const fn busy(&self) -> bool {
		!self.jobs.is_empty()
	}

	/// Whether the shown sheet waits for its picture: Image or SVG mode
	/// with the image view still decoding, parsing or not yet drawn sharp
	/// (its `settled`), which [`tick`] lands. A live SVG edit waiting for
	/// typing to pause comes due on the app's clock, not by waiting.
	pub fn picture_pending(&self, ui: &Document) -> bool {
		ui.has_class(self.root, "on")
			&& self.cell.is_some()
			&& matches!(self.mode, Mode::Image | Mode::Svg)
			&& !self.unshown
			&& !self.null
			&& self
				.image
				.get(ui)
				.is_some_and(|img| !img.debouncing() && !img.settled())
	}

	/// The editor's mode.
	pub const fn mode(&self) -> Mode {
		self.mode
	}

	/// Whether edits wait to be applied or resolved.
	pub const fn pending(&self) -> bool {
		self.modified || self.resolving.is_some()
	}

	/// Whether edits are being resolved: asked about, or applied.
	pub const fn resolves(&self) -> bool {
		self.resolving.is_some()
	}

	/// Whether closing asks about edits here ([`resolve_then`]).
	pub const fn unresolved(&self) -> bool {
		self.resolving.is_some() || (self.modified && self.cell.is_some())
	}

	/// Whether keyboard focus is inside the sheet.
	fn focused(&self, ui: &Document) -> bool {
		ui.focused()
			.is_some_and(|f| f == self.root || ui.ancestors(f).any(|a| a == self.root))
	}

	/// The code view's text.
	fn text(&self) -> String {
		self
			.doc
			.borrow()
			.as_ref()
			.map_or_default(|d| d.text.to_string())
	}

	/// The edited value's bytes (`None`: `NULL`).
	fn bytes(&self, ui: &Document) -> Option<Vec<u8>> {
		if self.null {
			return None;
		}
		if self.unshown {
			return Some(self.data.clone());
		}
		Some(match self.mode {
			Mode::Binary => self.hex.bytes().to_vec(),
			Mode::Image => self.data.clone(),
			Mode::RtlText => [self.bom.as_slice(), ui.input_value(self.rtl.input).as_bytes()].concat(),
			Mode::Svg => self.text().into_bytes(),
			_ => [self.bom.as_slice(), self.text().as_bytes()].concat(),
		})
	}
}

/// A chord's tooltip: its label and keys.
fn title(chord: Chord) -> String {
	let keys = crate::view::keymap::shown_label(&crate::view::keymap::Action::Sqlite(
		crate::view::keymap::SqliteChord::Cell(chord),
	));
	if keys.is_empty() {
		chord.label().into_owned()
	} else {
		format!("{}  {keys}", chord.label())
	}
}

/// A chord's keycaps for a menu's `.sub`.
fn caps(chord: Chord) -> MenuChild {
	let caps = crate::view::keymap::shown_caps(&crate::view::keymap::Action::Sqlite(
		crate::view::keymap::SqliteChord::Cell(chord),
	));
	crate::view::menus::chord(&caps)
}

/// Block `id`'s sheet with the UI and the settings.
fn parts(app: &mut Tern, id: u64) -> Option<(&mut Document, &mut CellView, &SqliteSettings)> {
	let Tern { ui, stage, session, .. } = app;
	let view = stage.registered_mut::<crate::view::sqlite::SqliteView>(id)?;
	Some((ui, &mut view.cell, &session.settings.sqlite))
}

/// The current cell of block `id`'s grid moved to `cell` (or there is none).
///
/// Also called when its value changed after a fetch: the grids call it. Moving
/// away from unapplied edits asks to apply them first (DB4S
/// `promptSaveData`).
pub fn follow(app: &mut Tern, id: u64, cell: Option<CellRef>) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	if let Some(resolving) = cv.resolving.as_mut() {
		if cv.writing {
			// Apply's own write hands the stored value back.
			if let Some(new) = cell.as_ref().filter(|new| resolving.cell.same(new)) {
				resolving.cell.clone_from(new);
				if let Some(old) = cv.cell.as_mut().filter(|old| old.same(new)) {
					old.clone_from(new);
				}
			}
		} else {
			resolving.next = Next::To(cell);
		}
		return;
	}
	match (&mut cv.cell, &cell) {
		(Some(old), Some(new)) if old.same(new) => {
			let changed = old.value != new.value || old.editable != new.editable;
			*old = new.clone();
			if changed && !cv.modified {
				reload(ui, cv, settings);
			}
			app.render();
			return;
		},
		(None, None) => return,
		_ => {},
	}
	// Whatever the sheet's read-only state became since the edit, the
	// edits are resolved first (DB4S `setCurrentIndex`).
	if cv.modified && cv.cell.is_some() {
		ask_unsaved(app, id, Next::To(cell), None, true);
		return;
	}
	cv.cell = cell;
	reload(ui, cv, settings);
	app.render();
}

/// Runs `then` once block `id`'s unapplied cell edits are resolved.
///
/// At once when there are none (returns false); else after asking Apply,
/// Discard or Cancel (returns true), `then` running after Apply's write
/// finished or after Discard, never after Cancel or a refused write. The
/// grids, Browse's filters and the close chain call it before replacing
/// what the sheet edits.
pub fn resolve_then(app: &mut Tern, id: u64, then: impl FnOnce(&mut Tern) + 'static) -> bool {
	let Some(cv) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &mut v.cell)
	else {
		then(app);
		return false;
	};
	if let Some(resolving) = cv.resolving.as_mut() {
		resolving.then.push(Box::new(then));
		return true;
	}
	if !cv.modified || cv.cell.is_none() {
		then(app);
		return false;
	}
	ask_unsaved(app, id, Next::Stay, Some(Box::new(then)), true);
	true
}

/// Asks whether to apply the unapplied edits before going on (DB4S
/// `promptSaveData`).
///
/// Keeps the edited cell as Apply's target: `next`
/// is the cell to follow afterwards, `then` what runs; `cancel` offers
/// Cancel (keep editing, nothing runs).
fn ask_unsaved(app: &mut Tern, id: u64, next: Next, then: Option<Then>, cancel: bool) {
	let Some(cv) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &mut v.cell)
	else {
		return;
	};
	let Some(cell) = cv.cell.clone() else {
		return;
	};
	let at = format!("row={}, column={}", cell.row + 1, cell.name);
	cv.resolving = Some(Resolving { cell, next, then: then.into_iter().collect() });
	tracing::debug!(block = id, cancel, "cell edits: asking apply or discard");
	let mut buttons =
		vec![tr!("sqlite.cell.apply").into_owned(), tr!("sqlite.cell.discard").into_owned()];
	if cancel {
		buttons.push(tr!("sqlite.cell.cancel").into_owned());
	}
	let message = MessageBox {
		kind: MessageKind::Question,
		title: Some(tr!("sqlite.cell.unsaved_data_in_the_cell_editor").into_owned()),
		message: tr!("sqlite.cell.unsaved_data_in_the_cell_editor").into_owned(),
		detail: Some(format!(
			"The cell editor contains data not yet applied to the database.\nDo you want to apply \
			 the edited data to {at}?"
		)),
		buttons,
		default: 0,
		cancel: cancel.then_some(2),
		checkbox: None,
	};
	super::message_box_then(app, message, move |app, result| {
		answer(app, id, Asked::Unsaved, result);
	});
}

/// Apply in the "apply the edited data?" box: the buffer goes to the
/// edited cell.
fn apply_resolving(app: &mut Tern, id: u64) {
	let Some(cell) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.cell.resolving.as_ref())
		.map(|r| r.cell.clone())
	else {
		return;
	};
	apply_to(app, id, cell);
}

/// Discard in the "apply the edited data?" box: the cell shows again,
/// then the sheet moves on.
fn discard_resolving(app: &mut Tern, id: u64) {
	if let Some((ui, cv, settings)) = parts(app, id) {
		load(ui, cv, settings);
	}
	tracing::debug!(block = id, "cell edits discarded");
	resolved(app, id);
}

/// Cancel (or a refused write): the edits stay, nothing waiting runs and
/// the sheet keeps its cell.
fn cancel_resolving(app: &mut Tern, id: u64) {
	if let Some((ui, cv, settings)) = parts(app, id)
		&& cv.resolving.take().is_some()
	{
		tracing::debug!(block = id, "cell edits kept");
		show(ui, cv, settings);
	}
	super::stay(app, id);
	app.render();
}

/// The edits are applied or discarded: the cell the grids moved to
/// meanwhile shows, then what waited runs.
fn resolved(app: &mut Tern, id: u64) {
	let Some(resolving) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.cell.resolving.take())
	else {
		return;
	};
	tracing::debug!(block = id, waiting = resolving.then.len(), "cell edits resolved");
	if let Next::To(next) = resolving.next {
		follow(app, id, next);
	}
	for then in resolving.then {
		then(app);
	}
}

/// Edits `cell` (a double-click, the grid's Edit cell): shows the sheet
/// with it loaded and the editor focused (DB4S `doubleClickTable`).
pub fn open(app: &mut Tern, id: u64, cell: CellRef) {
	super::set_sheet(app, id, Some(Sheet::Cell));
	follow(app, id, Some(cell));
	focus_editor(app, id);
}

/// Loads the cell now when the sheet shows, else once it does.
fn reload(ui: &mut Document, cv: &mut CellView, settings: &SqliteSettings) {
	if ui.has_class(cv.root, "on") {
		load(ui, cv, settings);
	} else {
		cv.stale = true;
	}
}

/// Fills the editors from the cell (DB4S `loadData`): Auto-switch picks
/// the mode, edits are gone.
fn load(ui: &mut Document, cv: &mut CellView, settings: &SqliteSettings) {
	cv.stale = false;
	cv.modified = false;
	cv.invalid = None;
	let Some(cell) = cv.cell.clone() else {
		show(ui, cv, settings);
		return;
	};
	cv.null = cell.value.is_null();
	let bytes = cell.value.bytes().into_owned();
	if settings.auto_switch_mode {
		cv.mode = Mode::for_kind(data::kind_of(&cell.value));
	}
	fill(ui, cv, settings, bytes);
}

/// Puts `bytes` (ignored while the editor holds `NULL`) in the editor of
/// the current mode (DB4S `setDataInBuffer`).
fn fill(ui: &mut Document, cv: &mut CellView, settings: &SqliteSettings, bytes: Vec<u8>) {
	let kind = if cv.null {
		Kind::Null
	} else {
		data::kind(&bytes)
	};
	cv.unshown = false;
	cv.note_title.clear();
	cv.note_detail.clear();
	cv.bom.clear();
	let (bom, rest) = data::split_bom(&bytes);
	let note = |cv: &mut CellView, t: &str, s: &str| {
		cv.unshown = true;
		cv.note_title = t.to_owned();
		cv.note_detail = s.to_owned();
	};
	match cv.mode {
		Mode::Binary => cv
			.hex
			.set_bytes(ui, if cv.null { Vec::new() } else { bytes.clone() }),
		Mode::Image => match kind {
			Kind::Image(image) => load_image(ui, cv, &bytes, image.format.extension()),
			Kind::Svg { .. } => load_image(ui, cv, &bytes, "svg"),
			Kind::Null => note(cv, "NULL", &tr!("sqlite.cell.import_an_image_file_to_set_one")),
			_ => note(
				cv,
				&tr!("sqlite.cell.not_an_image"),
				&tr!("sqlite.cell.this_data_isn_t_an_image_tern"),
			),
		},
		Mode::Svg if matches!(kind, Kind::Image(_) | Kind::Binary) => {
			note(
				cv,
				&tr!("sqlite.cell.not_svg"),
				&tr!("sqlite.cell.this_data_isn_t_text_try_switching"),
			);
		},
		Mode::RtlText | Mode::Text | Mode::Json | Mode::Xml | Mode::Evaluation
			if matches!(kind, Kind::Image(_)) =>
		{
			note(
				cv,
				&tr!("sqlite.cell.image_data_can_t_be_viewed_in"),
				&tr!("sqlite.cell.try_switching_to_image_or_binary_mode"),
			);
		},
		Mode::RtlText | Mode::Text | Mode::Json | Mode::Xml | Mode::Evaluation
			if kind == Kind::Binary =>
		{
			note(
				cv,
				&tr!("sqlite.cell.binary_data_can_t_be_viewed_in"),
				&tr!("sqlite.cell.try_switching_to_binary_mode"),
			);
		},
		Mode::RtlText => {
			cv.bom = bom.to_vec();
			cv.rtl.set_value(ui, &String::from_utf8_lossy(rest));
		},
		Mode::Text | Mode::Json | Mode::Xml | Mode::Evaluation | Mode::Svg => {
			cv.bom = if cv.mode == Mode::Svg {
				Vec::new()
			} else {
				bom.to_vec()
			};
			let raw =
				String::from_utf8_lossy(if cv.mode == Mode::Svg { &bytes } else { rest }).into_owned();
			let text = if settings.indent_compact {
				match cv.mode {
					Mode::Json => json::pretty(&raw, 4, keys(settings)).unwrap_or(raw),
					Mode::Xml => xml::pretty(&raw, usize::from(settings.tab_size.max(1))).unwrap_or(raw),
					_ => raw,
				}
			} else {
				raw
			};
			set_doc(ui, cv, &text);
			if cv.mode == Mode::Svg && !cv.null {
				load_image(ui, cv, text.as_bytes(), "svg");
			}
		},
	}
	cv.data = bytes;
	cv.code
		.with(ui, |ui, view, doc| view.set_diagnostics(ui, doc, Vec::new()));
	show(ui, cv, settings);
}

/// JSON key order for the settings.
const fn keys(settings: &SqliteSettings) -> json::Keys {
	if settings.sort_keys {
		json::Keys::Sorted
	} else {
		json::Keys::Document
	}
}

/// Shows `bytes` in the image view.
fn load_image(ui: &mut Document, cv: &mut CellView, bytes: &[u8], ext: &str) {
	let waker = cv.waker.clone();
	cv.image.with(ui, |ui, img| {
		img.load(
			ui,
			Arc::from(bytes),
			&tr!("sqlite.cell.cell_ext", ext = stencil_i18n::Arg::display(&(ext))),
			&waker,
		);
		img.zoom(ui, Zoom::Fit, None);
	});
}

/// Replaces the code view's text (a new document when the grammar
/// changes; the view starts over either way).
fn set_doc(ui: &mut Document, cv: &mut CellView, text: &str) {
	let path = cv.mode.grammar_path();
	let read_only = cv.read_only.then(|| cv.why.to_string());
	{
		let mut slot = cv.doc.borrow_mut();
		match slot.as_mut() {
			Some(doc) if doc.meta.path == path => {
				doc.reset(Rope::from(text));
				doc.meta.read_only = read_only;
			},
			_ => {
				let waker = cv.waker.clone();
				let mut meta = FileMeta::new(
					path,
					stencil_code::Kind::Code,
					text.len() as u64,
					Default::default(),
					false,
				);
				meta.read_only = read_only;
				meta.indent = stencil_textbuf::encoding::Indent::Spaces(4);
				let mut doc = CodeDocument::new(Rope::from(text), meta, &waker);
				// A new document reads as lost to the view: it starts over.
				doc.version = slot.as_ref().map_or(1, |d| d.version + 1);
				*slot = Some(doc);
			},
		}
	}
	cv.code.show(ui);
}

/// Computes the info text for the edited data.
fn compute_info(ui: &Document, cv: &CellView) -> String {
	match cv.bytes(ui) {
		None => data::info_text(Kind::Null, b""),
		Some(bytes) => {
			let kind = data::kind(&bytes);
			let mut line = data::info_text(kind, &bytes);
			if cv.mode == Mode::Binary {
				let (at, _) = cv.hex.caret();
				let sel = cv.hex.selection();
				if sel.is_empty() {
					write!(line, " · offset {at:#x}").ok();
				} else {
					write!(line, " · {} selected at {:#x}", sel.len(), sel.start).ok();
				}
			}
			if cv.jobs.iter().any(|j| matches!(j, Job::Eval(..))) {
				line.push_str(" · evaluating…");
			}
			line
		},
	}
}

/// Brings the chrome up to date with the sheet's state.
fn show(ui: &mut Document, cv: &mut CellView, settings: &SqliteSettings) {
	let has = cv.cell.is_some();
	let mode = cv.mode;
	let points = settings.browse_font_size.max(8);
	if !has {
		cv.info.set(ui, String::new());
		CellPaneProps {
			has_cell: false,
			wrap: settings.editor_word_wrap,
			font_px: Some(super::font_px(points)),
			import_title: title(Chord::Import),
			export_title: title(Chord::Export),
			null_title: title(Chord::SetNull),
			..CellPaneProps::default()
		}
		.patch(ui, cv.root, cv.rtl.root, cv.hex.root, &cv.info, &cv.apply_keys);
		return;
	}
	let cell = cv.cell.as_ref().expect("checked");
	let place = if let (Some(t), _) = (&cell.table, cell.source) {
		tr!(
			"sqlite.cell.value_1_row_value_2_value_3",
			value_1 = stencil_i18n::Arg::display(&(t.name)),
			value_2 = stencil_i18n::Arg::display(&(cell.row + 1)),
			value_3 = stencil_i18n::Arg::display(&(cell.name))
		)
	} else {
		tr!(
			"sqlite.cell.result_row_value_1_value_2",
			value_1 = stencil_i18n::Arg::display(&(cell.row + 1)),
			value_2 = stencil_i18n::Arg::display(&(cell.name))
		)
	};
	let place_title = tr!(
		"sqlite.cell.editing_row_value_1_column_value_2",
		value_1 = stencil_i18n::Arg::display(&(cell.row + 1)),
		value_2 = stencil_i18n::Arg::display(&(cell.name))
	);
	ui.toggle_class(cv.rtl.root, "on", mode == Mode::RtlText && !cv.unshown);
	ui.toggle_class(cv.hex.root, "on", mode == Mode::Binary);
	if cv.read_only {
		ui.set_attr(cv.rtl.input, "readonly", "");
	} else {
		ui.remove_attr(cv.rtl.input, "readonly");
	}
	cv.hex.set_read_only(ui, cv.read_only);
	let null_text = if settings.null_text.is_empty() {
		"NULL"
	} else {
		settings.null_text.as_str()
	};
	update_info(ui, cv);
	let error = cv.invalid.as_ref().map_or_default(ToString::to_string);
	let (ext_on, ext_changed, ext_text, ext_title) = match &cv.external {
		Some(ext) => {
			let name = ext
				.path
				.file_name()
				.map_or_default(|n| n.to_string_lossy().into_owned());
			let text = if ext.changed {
				tr!(
					"sqlite.cell.name_changed_apply_the_saved_data_to",
					name = stencil_i18n::Arg::display(&(name))
				)
			} else {
				tr!(
					"sqlite.cell.opened_name_in_its_default_app_edit",
					name = stencil_i18n::Arg::display(&(name))
				)
			};
			(true, ext.changed, text, ext.path.to_string_lossy().into_owned())
		},
		None => (false, false, String::new(), String::new()),
	};
	CellPaneProps {
		has_cell: true,
		wrap: settings.editor_word_wrap,
		font_px: Some(super::font_px(points)),
		mode,
		place,
		place_title,
		read_only: cv.read_only,
		why: cv.why.clone().into_owned(),
		auto_switch: settings.auto_switch_mode,
		indent_compact: settings.indent_compact,
		sort_keys: settings.sort_keys,
		unshown: cv.unshown,
		note_title: &cv.note_title,
		note_detail: &cv.note_detail,
		null_mark: (cv.null && !cv.unshown).then_some(null_text),
		ext_on,
		ext_changed,
		ext_text,
		ext_title,
		error,
		overwrite: cv.overwrite,
		modified: cv.modified,
		import_title: title(Chord::Import),
		export_title: title(Chord::Export),
		null_title: title(Chord::SetNull),
	}
	.patch(ui, cv.root, cv.rtl.root, cv.hex.root, &cv.info, &cv.apply_keys);
}

/// The info line for the edited data (DB4S `updateCellInfoAndMode`).
fn update_info(ui: &mut Document, cv: &mut CellView) {
	let text = compute_info(ui, cv);
	cv.info.set(ui, text);
}

/// Brings the sheet up to date with the view and its block: read-only
/// state, the settings, a cell waiting to load.
pub fn sync(
	ui: &mut Document,
	view: &mut SqliteView,
	block: &SqliteBlock,
	settings: &SqliteSettings,
) {
	let _span = tracing::trace_span!("sqlite_cell_sync").entered();
	let writable = view.writable();
	let cv = &mut view.cell;
	let (read_only, why) = match &cv.cell {
		None => (true, tr!("sqlite.cell.no_cell_is_selected")),
		Some(c) if c.source == Source::Execute => {
			(true, tr!("sqlite.cell.query_results_are_read_only"))
		},
		Some(_) if block.area != Area::Browse => {
			(true, tr!("sqlite.cell.show_browse_data_to_edit_its_cells"))
		},
		Some(_) if !writable => (true, tr!("sqlite.cell.the_database_is_open_read_only")),
		Some(c) if !c.editable => (true, tr!("sqlite.cell.this_table_or_view_can_t_be")),
		Some(_) => (false, std::borrow::Cow::Borrowed("")),
	};
	// DB4S `setReadOnly`: unapplied edits are applied or discarded before
	// the editor turns read-only (`tick` asks); until then it stays as it
	// was.
	let hold = read_only && !cv.read_only && cv.modified && cv.cell.is_some();
	if hold != cv.ro_due {
		cv.ro_due = hold;
		if hold {
			let now = ui.now;
			ui.wake_at(now);
		}
	}
	if !hold && (read_only, &why) != (cv.read_only, &cv.why) {
		tracing::debug!(block = view.id, read_only, why = %why, "cell editor access");
		cv.read_only = read_only;
		if let Some(doc) = cv.doc.borrow_mut().as_mut() {
			doc.meta.read_only = read_only.then(|| why.to_string());
		}
		cv.why = why;
	}
	let phone = super::phone_query::on(ui);
	let key = (settings.editor_word_wrap, settings.browse_font_size, phone);
	if cv.applied != Some(key) {
		cv.applied = Some(key);
		cv.code.with_view(ui, |ui, view| {
			view.set_line_numbers(ui, !phone);
			let points = settings.browse_font_size.max(8);
			view.set_font(ui, super::code_font_px(points));
		});
		let wrap = if settings.editor_word_wrap {
			stencil_code::WrapMode::Whitespace
		} else {
			stencil_code::WrapMode::Never
		};
		cv.code
			.with(ui, |ui, view, doc| view.set_wrap(ui, doc, wrap));
	}
	if cv.stale {
		load(ui, cv, settings);
	} else {
		show(ui, cv, settings);
	}
	if cv.mode == Mode::Binary {
		cv.hex.render(ui);
	}
}

/// Advances block `id`'s sheet: the code view, the image, the external
/// file's watch; whether frames are needed.
pub fn tick(app: &mut Tern, id: u64, window: bool) -> bool {
	let _span = tracing::trace_span!("sqlite_cell_tick").entered();
	watch(app, id);
	let ask = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| v.cell.ro_due && v.cell.modified && v.cell.resolving.is_none());
	if ask {
		ask_unsaved(app, id, Next::Stay, None, false);
	}
	let now = app.ui.now;
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::sqlite::SqliteView>(id) else {
		return false;
	};
	let cv = &mut view.cell;
	if !ui.has_class(cv.root, "on") || cv.cell.is_none() {
		return false;
	}
	let mut frames = false;
	if cv.mode.coded() && !cv.unshown {
		frames |= cv.code.tick(ui, now, window);
	}
	if matches!(cv.mode, Mode::Image | Mode::Svg) && !cv.unshown {
		frames |= cv.image.with(ui, |ui, v| v.tick(ui, now)).unwrap_or(false);
	}
	frames
}

/// Whether keyboard focus is in an Edit Cell sheet's code view (Tern's
/// editor chords apply there).
pub fn editor_focused(app: &Tern) -> bool {
	app.stage
		.registered_views::<crate::view::sqlite::SqliteView>()
		.any(|v| {
			v.cell.mode.coded()
				&& v
					.cell
					.code
					.view(&app.ui)
					.is_some_and(|c| c.focused(&app.ui))
		})
}

/// The code view applied an edit (`CodeAction::Edited`): the buffer is
/// modified; an SVG's preview follows.
fn edited(app: &mut Tern, id: u64, _tx: &Transaction) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	cv.modified = true;
	cv.null = false;
	cv.invalid = None;
	if cv.mode == Mode::Svg {
		let waker = cv.waker.clone();
		let text = cv.text();
		cv.image
			.with(ui, |ui, img| img.set_svg_source(ui, &text, &waker));
	}
	show(ui, cv, settings);
}

/// The user tried to edit a read-only cell (`CodeAction::Refused`): says
/// why.
fn refused(app: &mut Tern, id: u64) {
	let why = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map_or("", |v| v.cell.why.as_ref());
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Info,
		&tr!("sqlite.cell.this_cell_is_read_only"),
		why,
	);
}

/// The code view's context menu (`CodeAction::Menu`): the text commands
/// that apply (no Cut or Copy without a selection, no Cut or Paste in a
/// read-only cell). The sheet's own actions are its bar's and ⋯ menu's.
fn menu(app: &mut Tern, id: u64, x: f32, y: f32, at: &MenuContext) {
	let (selection, read_only) = match at {
		MenuContext::Text { selection, read_only, .. } => (*selection, *read_only),
		_ => (false, true),
	};
	let Some(code) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| v.cell.code)
	else {
		return;
	};
	let command = |label: &str, icon: Icon, keys: &str, cmd: stencil_ui::EditCommand| {
		MenuItem::new(label)
			.lead(icon)
			.sub(menus::spelled(keys))
			.on_click(move |doc: &mut Document| code.command(doc, cmd))
	};
	let mut items = Vec::new();
	if selection && !read_only {
		items.push(command(
			&tr!("sqlite.execute.cut"),
			Icon::Scissors,
			"cmd+x",
			stencil_ui::EditCommand::Cut,
		));
	}
	if selection {
		items.push(command(
			&tr!("sqlite.cell.copy"),
			Icon::Copy,
			"cmd+c",
			stencil_ui::EditCommand::Copy,
		));
	}
	if !read_only {
		items.push(
			MenuItem::new(tr!("sqlite.cell.paste"))
				.lead(Icon::Clipboard)
				.sub(menus::spelled("cmd+v"))
				.on_click(|doc: &mut Document| {
					crate::view::defer(doc, |app| {
						app.input.paste = Some(crate::view::Paste::Text);
					});
				}),
		);
	}
	items.push(command(
		&tr!("sqlite.cell.select_all"),
		Icon::Selection,
		"cmd+a",
		stencil_ui::EditCommand::SelectAll,
	));
	crate::view::menus::open_at(app, x, y, items);
}

/// The hex editor's context menu at viewport (`x`, `y`): Copy (with a
/// selection), Copy hex and ASCII, Select all.
fn hex_menu(app: &mut Tern, id: u64, x: f32, y: f32) {
	let selection = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| !v.cell.hex.selection().is_empty());
	let mut items = Vec::new();
	if selection {
		items.push(
			MenuItem::new(tr!("sqlite.cell.copy"))
				.lead(Icon::Copy)
				.sub(menus::spelled("cmd+c"))
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| hex::copy_selection(app, id))
				}),
		);
	}
	items.extend([
		MenuItem::new(
			Chord::CopyHexAscii
				.label()
				.trim_start_matches("Edit cell: "),
		)
		.lead(Icon::Copy)
		.sub(caps(Chord::CopyHexAscii))
		.on_click(move |doc: &mut Document| {
			crate::view::defer(doc, move |app| copy_hex_ascii(app, id))
		}),
		MenuItem::new(tr!("sqlite.cell.select_all"))
			.lead(Icon::Selection)
			.sub(menus::spelled("cmd+a"))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| hex::select_all(app, id))
			}),
	]);
	crate::view::menus::open_at(app, x, y, items);
}

/// The sheet's own actions as menu rows.
fn cell_items(app: &Tern, id: u64) -> Vec<MenuItem> {
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return Vec::new();
	};
	let cv = &view.cell;
	let s = &app.session.settings.sqlite;
	let ro = cv.read_only;
	let item = |chord: Chord, icon: Icon, disabled: bool| {
		MenuItem::new(chord.label().trim_start_matches("Edit cell: "))
			.lead(icon)
			.sub(caps(chord))
			.disabled(disabled)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| self::chord(app, id, chord))
			})
	};
	let check = |chord: Chord, on: bool, disabled: bool| {
		MenuItem::new(chord.label().trim_start_matches("Edit cell: "))
			.checked(on)
			.sub(caps(chord))
			.disabled(disabled)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| self::chord(app, id, chord))
			})
	};
	let hex = cv.mode == Mode::Binary;
	let mut items = vec![
		item(Chord::Apply, Icon::Check, ro || !cv.modified),
		item(Chord::SetNull, Icon::SlashCircle, ro),
		item(Chord::Discard, Icon::Revert, !cv.modified),
		MenuItem::separator(),
	];
	items.push(item(Chord::Import, Icon::Download, ro));
	if WINDOW_PATHS {
		items.push(item(Chord::ImportReference, Icon::Link, ro));
	}
	items.extend([
		item(Chord::Export, Icon::Share, cv.null),
		item(Chord::ExportDump, Icon::Binary, cv.null || !hex),
	]);
	if WINDOW_PATHS {
		items.push(item(Chord::OpenExternal, Icon::Open, cv.null));
	}
	items.extend([
		item(
			Chord::OpenDefault,
			Icon::Globe,
			cv.null || !matches!(cv.mode, Mode::Text | Mode::RtlText),
		),
		MenuItem::separator(),
		item(Chord::CopyHexAscii, Icon::Copy, !hex),
		check(Chord::Overwrite, cv.overwrite, ro),
		MenuItem::separator(),
		check(Chord::AutoSwitch, s.auto_switch_mode, false),
		check(Chord::WordWrap, s.editor_word_wrap, false),
		check(Chord::AutoFormat, s.indent_compact, false),
		check(Chord::SortKeys, s.sort_keys, !s.indent_compact),
	]);
	items
}

/// Focuses the editor of the current mode.
pub(super) fn focus_editor(app: &mut Tern, id: u64) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let cv = &mut view.cell;
	match cv.mode {
		Mode::Binary => cv.hex.focus(ui),
		Mode::RtlText => cv.rtl.focus(ui),
		Mode::Image => {
			cv.image.with(ui, |ui, img| img.focus(ui));
		},
		_ => cv.code.focus(ui),
	}
}

/// A settings toggle in the bar, spelled by its word in scenarios
/// (`sqlite cell wrap on`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Toggle {
	/// Auto-switch the mode by the data.
	#[op("auto-switch")]
	AutoSwitch,
	/// Word wrap.
	#[op("wrap")]
	Wrap,
	/// Auto-format JSON and XML.
	#[op("format")]
	Format,
	/// Sort JSON keys.
	#[op("sort-keys")]
	SortKeys,
}

/// Flips `which` (a persisted preference). Formatting toggles re-format
/// the buffer when it was edited, else reload the cell (DB4S).
pub fn toggle(app: &mut Tern, id: u64, which: Toggle) {
	let s = &mut app.session.settings.sqlite;
	match which {
		Toggle::AutoSwitch => s.auto_switch_mode = !s.auto_switch_mode,
		Toggle::Wrap => s.editor_word_wrap = !s.editor_word_wrap,
		Toggle::Format => s.indent_compact = !s.indent_compact,
		Toggle::SortKeys => {
			if !s.indent_compact {
				return;
			}
			s.sort_keys = !s.sort_keys;
		},
	}
	app.session.save_settings();
	if matches!(which, Toggle::Format | Toggle::SortKeys) {
		reformat(app, id);
	}
	app.render();
}

/// Re-formats the edited buffer, or reloads the cell when unedited.
fn reformat(app: &mut Tern, id: u64) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	if !matches!(cv.mode, Mode::Json | Mode::Xml) {
		return;
	}
	if !cv.modified {
		load(ui, cv, settings);
		return;
	}
	let text = cv.text();
	let formatted = match (cv.mode, settings.indent_compact) {
		(Mode::Json, true) => json::pretty(&text, 4, keys(settings)).ok(),
		(Mode::Json, false) => json::compact(&text, json::Keys::Document).ok(),
		(_, true) => xml::pretty(&text, usize::from(settings.tab_size.max(1))).ok(),
		(_, false) => xml::compact(&text).ok(),
	};
	if let Some(formatted) = formatted {
		set_doc(ui, cv, &formatted);
		show(ui, cv, settings);
	}
}

/// Switches the editor to `mode`, carrying the buffer over.
pub fn set_mode(app: &mut Tern, id: u64, mode: Mode) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	if cv.mode == mode {
		return;
	}
	let bytes = cv.bytes(ui).unwrap_or_default();
	let modified = cv.modified;
	cv.mode = mode;
	cv.invalid = None;
	fill(ui, cv, settings, bytes);
	cv.modified = modified;
	show(ui, cv, settings);
	app.render();
}

/// The right-to-left field changed.
fn rtl_input(app: &mut Tern, id: u64) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	cv.modified = true;
	cv.null = false;
	show(ui, cv, settings);
}

/// The hex editor changed its bytes.
fn hex_edited(app: &mut Tern, id: u64) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	cv.modified = true;
	cv.null = false;
	show(ui, cv, settings);
}

/// The hex editor's caret moved: the info line follows.
fn hex_moved(app: &mut Tern, id: u64) {
	if let Some((ui, cv, _)) = parts(app, id) {
		update_info(ui, cv);
	}
}

/// Switches every editor (text, right-to-left text, bytes) between
/// inserting and overwriting (DB4S `toggleOverwriteMode`); refused while
/// the cell is read-only.
pub fn toggle_overwrite(app: &mut Tern, id: u64) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	if cv.read_only {
		refused(app, id);
		return;
	}
	cv.overwrite = !cv.overwrite;
	tracing::debug!(block = id, overwrite = cv.overwrite, "cell editor typing mode");
	cv.hex.set_overwrite(ui, cv.overwrite);
	cv.code
		.with_view(ui, |_, view| view.set_overwrite(cv.overwrite));
	let rtl = cv
		.overwrite
		.then(|| Box::new(Overwrite) as Box<dyn FieldBehavior>);
	ui.set_field_behavior(cv.rtl.input, rtl);
	show(ui, cv, settings);
}

/// The right-to-left text field's overwrite mode: typing replaces the
/// grapheme after the caret, never a line break; pastes and compositions
/// still insert.
struct Overwrite;

impl FieldBehavior for Overwrite {
	fn overwrite(&self) -> bool {
		true
	}
}

/// Set as NULL: empties the editors; Apply writes `NULL`.
pub fn set_null(app: &mut Tern, id: u64) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	if cv.read_only || cv.cell.is_none() {
		return;
	}
	cv.null = true;
	cv.invalid = None;
	fill(ui, cv, settings, Vec::new());
	cv.modified = true;
	show(ui, cv, settings);
	focus_editor(app, id);
	app.render();
}

/// Esc: drops the edits and shows the cell again (DB4S `reject`).
pub fn discard(app: &mut Tern, id: u64) {
	if let Some((ui, cv, settings)) = parts(app, id) {
		load(ui, cv, settings);
	}
	app.render();
}

/// Replaces the buffer with `bytes` from elsewhere (an import, the
/// external file): Auto-switch picks the mode, the buffer is modified.
fn take_bytes(app: &mut Tern, id: u64, bytes: Vec<u8>) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	cv.null = false;
	cv.invalid = None;
	if settings.auto_switch_mode {
		cv.mode = Mode::for_kind(data::kind(&bytes));
	}
	fill(ui, cv, settings, bytes);
	cv.modified = true;
	show(ui, cv, settings);
}

/// Apply (⌘⏎): writes the edited value to the cell (DB4S `accept`);
/// nothing while an earlier Apply still asks or evaluates.
pub fn apply(app: &mut Tern, id: u64) {
	let Some((_, cv, _)) = parts(app, id) else {
		return;
	};
	if cv.resolving.is_some() {
		return;
	}
	let Some(cell) = cv.cell.clone() else {
		return;
	};
	if cv.read_only {
		refused(app, id);
		return;
	}
	apply_to(app, id, cell);
}

/// Writes the edited buffer to `cell`, the edited cell even if the grids
/// moved on. An "apply invalid data anyway?" box or an evaluation keeps
/// the edits resolving (follows wait) until it is answered or lands.
fn apply_to(app: &mut Tern, id: u64, cell: CellRef) {
	let Some((ui, cv, settings)) = parts(app, id) else {
		return;
	};
	if cv.null {
		write(app, id, &cell, Value::Null);
		return;
	}
	let bytes = cv.bytes(ui).unwrap_or_default();
	let old = cell.value.bytes().into_owned();
	if cv.unshown {
		// Data the mode can't show is written as it was.
		if cell.value.is_null() {
			write(app, id, &cell, Value::Blob(bytes));
		} else {
			done(app, id);
		}
		return;
	}
	let text = || String::from_utf8_lossy(&bytes).into_owned();
	match cv.mode {
		Mode::Text | Mode::RtlText => {
			if cell.value.is_null() || old != bytes {
				let value = match String::from_utf8(bytes) {
					Ok(text) => Value::Text(text),
					Err(e) => Value::Blob(e.into_bytes()),
				};
				write(app, id, &cell, value);
			} else {
				done(app, id);
			}
		},
		Mode::Json | Mode::Xml => {
			let body = cv.text();
			let checked = if cv.mode == Mode::Json {
				json::check(&body)
			} else {
				xml::check(&body)
			};
			if let Err(invalid) = checked {
				let what = if cv.mode == Mode::Json { "JSON" } else { "XML" };
				cv.code.with(ui, |ui, view, doc| {
					let at = invalid.offset.min(doc.text.len());
					let end = (at + 1).min(doc.text.len());
					view.set_diagnostics(ui, doc, vec![Diagnostic::error(
						at..end,
						invalid.message.clone(),
					)]);
				});
				let reason = invalid.to_string();
				cv.invalid = Some(invalid);
				show(ui, cv, settings);
				let value = Value::Text(format!("{}{body}", String::from_utf8_lossy(&cv.bom)));
				if cell.value.text() == body {
					// Nothing to write; the error stays underlined.
					unmodified(app, id);
					return;
				}
				// The edited cell stays the target while the box is up.
				cv.resolving.get_or_insert_with(|| Resolving {
					cell: cell.clone(),
					next: Next::Stay,
					then: Vec::new(),
				});
				let message = MessageBox {
					kind:     MessageKind::Warning,
					title:    Some(tr!("sqlite.cell.invalid_data_for_this_mode").into_owned()),
					message:  tr!("sqlite.cell.invalid_data_for_this_mode").into_owned(),
					detail:   Some(format!(
						"The cell contains invalid {what} data. Reason: {reason}. Do you really want to \
						 apply it to the cell?"
					)),
					buttons:  vec![
						tr!("sqlite.cell.apply").into_owned(),
						tr!("sqlite.cell.cancel").into_owned(),
					],
					default:  1,
					cancel:   Some(1),
					checkbox: None,
				};
				super::message_box_then(app, message, move |app, result| {
					answer(app, id, Asked::Invalid(value), result);
				});
			} else {
				let new = if settings.indent_compact {
					let compact = if cv.mode == Mode::Json {
						json::compact(&body, keys(settings))
					} else {
						xml::compact(&body)
					};
					compact.unwrap_or(body)
				} else {
					body
				};
				let new = [cv.bom.as_slice(), new.as_bytes()].concat();
				if cell.value.is_null() || old != new {
					write(app, id, &cell, Value::Text(String::from_utf8_lossy_owned(new)));
				} else {
					done(app, id);
				}
			}
		},
		Mode::Evaluation => {
			let expr = text();
			let Some(ticket) = app
				.stage
				.registered::<crate::view::sqlite::SqliteView>(id)
				.and_then(|v| v.db.as_ref())
				.map(|db| db.submit(Op::Value { sql: format!("SELECT {expr}") }))
			else {
				cancel_resolving(app, id);
				return;
			};
			if let Some((ui, cv, _)) = parts(app, id) {
				// The edited cell stays the target until the result lands.
				cv.resolving.get_or_insert_with(|| Resolving {
					cell: cell.clone(),
					next: Next::Stay,
					then: Vec::new(),
				});
				tracing::debug!(block = id, "cell expression evaluating");
				cv.jobs.push(Job::Eval(ticket, cell));
				update_info(ui, cv);
			}
		},
		Mode::Binary | Mode::Image => {
			if cell.value.is_null() || old != bytes {
				write(app, id, &cell, Value::Blob(bytes));
			} else {
				done(app, id);
			}
		},
		Mode::Svg => {
			if cell.value.is_null() || old != bytes {
				let value = if matches!(cell.value, Value::Blob(_)) {
					Value::Blob(bytes)
				} else {
					Value::Text(text())
				};
				write(app, id, &cell, value);
			} else {
				done(app, id);
			}
		},
	}
}

/// Writes `value` to `cell` through Browse Data; the edits are applied.
/// A read-only database refuses it: the edits stay and nothing waiting
/// runs.
fn write(app: &mut Tern, id: u64, cell: &CellRef, value: Value) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	if !view.writable() {
		tracing::warn!(block = id, "cell write refused: the database is read-only");
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("sqlite.cell.read_only_database"),
			&tr!("sqlite.cell.reopen_it_writable_to_edit"),
		);
		cancel_resolving(app, id);
		return;
	}
	tracing::debug!(block = id, column = %cell.name, "cell value written");
	view.cell.writing = true;
	super::browse::apply_cell(app, id, cell, value);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.cell.writing = false;
	}
	done(app, id);
}

/// The edits are applied (or there was nothing to write).
fn done(app: &mut Tern, id: u64) {
	if let Some((ui, cv, _)) = parts(app, id) {
		cv.invalid = None;
		cv.code
			.with(ui, |ui, view, doc| view.set_diagnostics(ui, doc, Vec::new()));
	}
	unmodified(app, id);
}

/// The buffer stands as the cell's value now: the edits are no longer
/// pending, and what waited on them goes on.
fn unmodified(app: &mut Tern, id: u64) {
	if let Some((ui, cv, settings)) = parts(app, id) {
		cv.modified = false;
		show(ui, cv, settings);
	}
	resolved(app, id);
	app.render();
}

/// Takes the sheet's landed jobs; whether any did.
pub fn poll(app: &mut Tern, id: u64) -> bool {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return false;
	};
	let mut landed: Vec<Result<Result<CellRef, String>, _>> = Vec::new();
	let mut i = 0;
	while i < view.cell.jobs.len() {
		#[cfg(native)]
		let (Job::Load(ticket, _) | Job::Eval(ticket, _)) = view.cell.jobs[i];
		#[cfg(wasm)]
		let Job::Eval(ticket, _) = view.cell.jobs[i];
		let Some(reply) = view.inbox.take_ticket(ticket) else {
			i += 1;
			continue;
		};
		landed.push(match (view.cell.jobs.remove(i), reply) {
			#[cfg(native)]
			(Job::Load(_, cell), Reply::Cell(read)) => Ok(read.map(|read| CellRef {
				value: read.value,
				row: usize::try_from(read.row).unwrap_or(usize::MAX),
				..cell
			})),
			(Job::Eval(_, cell), Reply::Value(value)) => Err(Box::new((cell, value))),
			#[cfg(native)]
			(Job::Load(..), other) => {
				Ok(Err(tr!("sqlite.cell.unexpected_reply_other", other = format!("{:?}", other))))
			},
			(Job::Eval(_, cell), other) => Err(Box::new((
				cell,
				Err(tr!("sqlite.cell.unexpected_reply_other", other = format!("{:?}", other))),
			))),
		});
	}
	let any = !landed.is_empty();
	for result in landed {
		match result {
			Ok(Ok(cell)) => follow(app, id, Some(cell)),
			Ok(Err(message)) => stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("sqlite.cell.couldn_t_read_the_cell"),
				&message,
			),
			Err(eval) => match *eval {
				(cell, Ok(value)) => {
					// Stored as a blob unless the result is text (DB4S
					// `evaluateText`).
					let value = match value {
						Value::Blob(b) if data::is_text_only(&b, None, data::Check::Full) => {
							Value::Text(String::from_utf8_lossy_owned(b))
						},
						Value::Text(t) if !data::is_text_only(t.as_bytes(), None, data::Check::Full) => {
							Value::Blob(t.into_bytes())
						},
						other => other,
					};
					write(app, id, &cell, value);
				},
				(_, Err(message)) => {
					stencil_kit::toast_level(
						&mut app.ui,
						ToastLevel::Error,
						&tr!("sqlite.cell.couldn_t_evaluate_the_expression"),
						&message,
					);
					tracing::warn!(block = id, "cell expression failed to evaluate");
					if let Some((ui, cv, _)) = parts(app, id) {
						update_info(ui, cv);
					}
					// The edits stay; what waited on them doesn't run.
					cancel_resolving(app, id);
				},
			},
		}
	}
	any
}

/// Reads `column` of the row with rowid `rowid` in `table` into the sheet
/// (`sqlite cell load`), as Browse Data's grid would hand it over.
#[cfg(native)]
fn load_cell(
	app: &mut Tern,
	id: u64,
	table: ObjectId,
	rowid: i64,
	column: String,
) -> Result<(), String> {
	let view = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.ok_or_else(|| tr!("sqlite.cell.no_sqlite_block").into_owned())?;
	let db = view
		.db
		.as_ref()
		.ok_or_else(|| tr!("sqlite.cell.the_database_isn_t_open").into_owned())?;
	let found = view.schema.table(&table).ok_or_else(|| {
		tr!("sqlite.cell.no_table_is_called_value", value = format!("{:?}", table.name))
	})?;
	let index = found
		.fields
		.iter()
		.position(|f| f.name == column)
		.ok_or_else(|| {
			tr!(
				"sqlite.cell.value_has_no_column_column",
				value = stencil_i18n::Arg::display(&(table.name)),
				column = format!("{:?}", column)
			)
		})?;
	let editable = view.writable() && !found.without_rowid;
	let ticket = db.submit(Op::LoadCell { table: table.clone(), column: column.clone(), rowid });
	let cell = CellRef {
		source: Source::Browse,
		table: Some(table),
		row: 0,
		column: index,
		name: column,
		key: Value::Integer(rowid),
		value: Value::Null,
		editable,
	};
	tracing::debug!(block = id, rowid, "cell read queued");
	view.cell.jobs.push(Job::Load(ticket, cell));
	Ok(())
}

/// The import filters, the mode's first (DB4S `importData`).
fn import_filters(mode: Mode) -> Vec<FileFilter> {
	let f = |name: &str, ext: &[&str]| FileFilter {
		name:       name.to_owned(),
		extensions: ext.iter().map(|e| (*e).to_owned()).collect(),
	};
	let text = f(&tr!("sqlite.execute_tabs.text_files_txt"), &["txt"]);
	let json = f(&tr!("sqlite.cell.json_files"), &["json", "js"]);
	let xml = f(&tr!("sqlite.cell.xml_files"), &["xml"]);
	let image_exts: Vec<&str> = stencil_image::Format::all_extensions()
		.chain(["svg", "svgz"])
		.collect();
	let image = f(&tr!("sqlite.cell.image_files"), &image_exts);
	let binary = f(&tr!("sqlite.cell.binary_import_files"), &["bin", "dat"]);
	let all = f(&tr!("sqlite.database.all_files"), &["*"]);
	let first = match mode {
		Mode::Json => 1,
		Mode::Xml => 2,
		Mode::Image | Mode::Svg => 3,
		Mode::Binary => 4,
		_ => 0,
	};
	let mut list = vec![text, json, xml, image, binary];
	let chosen = list.remove(first);
	list.insert(0, chosen);
	list.push(all);
	list
}

/// Import from file… (`reference`: Save file reference…, which loads the
/// path as text).
pub fn ask_import(app: &mut Tern, id: u64, reference: bool) {
	let Some(cv) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &v.cell)
	else {
		return;
	};
	if cv.read_only || cv.cell.is_none() {
		return;
	}
	let filters = if reference {
		Vec::new()
	} else {
		import_filters(cv.mode)
	};
	let dialog = OpenDialog {
		title: Some(String::from(if reference {
			tr!("sqlite.cell.choose_file_to_reference")
		} else {
			tr!("sqlite.cell.choose_file_to_import")
		})),
		button: Some(String::from(if reference {
			tr!("sqlite.cell.reference")
		} else {
			tr!("sqlite.dialogs.import")
		})),
		filters,
		..OpenDialog::default()
	};
	super::open_dialog_then(app, dialog, move |app, result| {
		answer(app, id, Asked::Import { reference }, result);
	});
}

/// Reads `path` into the buffer (`reference`: its path as text).
pub fn import(app: &mut Tern, id: u64, path: &Path, reference: bool) {
	if reference {
		let text = path.to_string_lossy().into_owned();
		if let Some((ui, cv, settings)) = parts(app, id) {
			cv.null = false;
			if !matches!(cv.mode, Mode::Text | Mode::RtlText | Mode::Evaluation) {
				cv.mode = Mode::Text;
			}
			fill(ui, cv, settings, text.into_bytes());
			cv.modified = true;
			show(ui, cv, settings);
		}
		app.render();
		return;
	}
	let _span = tracing::debug_span!("sqlite.cell_import", path = %path.display()).entered();
	match std::fs::read(path) {
		Ok(bytes) => take_contents(app, id, &path.display().to_string(), bytes),
		Err(e) => {
			tracing::warn!(block = id, path = %path.display(), error = %e, "cell import failed");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("sqlite.cell.couldn_t_import_the_file"),
				&e.to_string(),
			);
		},
	}
	app.render();
}

/// Puts `bytes` of the file shown as `shown` into the buffer.
fn take_contents(app: &mut Tern, id: u64, shown: &str, bytes: Vec<u8>) {
	tracing::info!(block = id, file = shown, bytes = bytes.len(), "cell imported a file");
	let size = data::human_size(bytes.len() as u64);
	take_bytes(app, id, bytes);
	stencil_kit::toast(
		&mut app.ui,
		&tr!("sqlite.cell.imported_into_the_cell"),
		&tr!(
			"sqlite.cell.shown_size_apply_to_write_it",
			shown = stencil_i18n::Arg::display(&(shown)),
			size = stencil_i18n::Arg::display(&(size))
		),
	);
	app.render();
}

/// The extension the buffer's kind suggests.
fn extension(kind: Kind, mode: Mode) -> &'static str {
	match kind {
		Kind::Image(image) => image.format.extension(),
		Kind::Svg { .. } => "svg",
		Kind::Binary => "bin",
		Kind::Json => "json",
		Kind::Xml => "xml",
		_ if mode == Mode::Xml => "xml",
		_ if mode == Mode::Json => "json",
		_ => "txt",
	}
}

/// Export to file… (`dump`: as the hex editor's readable dump).
pub fn ask_export(app: &mut Tern, id: u64, dump: bool) {
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let cv = &view.cell;
	let Some(bytes) = cv.bytes(&app.ui) else {
		return;
	};
	let kind = data::kind(&bytes);
	let f = |name: &str, ext: &[&str]| FileFilter {
		name:       name.to_owned(),
		extensions: ext.iter().map(|e| (*e).to_owned()).collect(),
	};
	let mut filters = if dump {
		vec![f(&tr!("sqlite.cell.hex_dump_files"), &["dat", "bin"])]
	} else {
		match kind {
			Kind::Image(image) => {
				vec![f(&format!("{} image (*.{})", image.format.label(), image.format.extension()), &[
					image.format.extension(),
				])]
			},
			Kind::Svg { .. } => vec![f(&tr!("sqlite.cell.svg_files"), &["svg"])],
			Kind::Binary => vec![f(&tr!("sqlite.cell.binary_export_files"), &["bin"])],
			Kind::Json => vec![f(&tr!("sqlite.cell.json_files"), &["json", "js"])],
			Kind::Xml => vec![f(&tr!("sqlite.cell.xml_files"), &["xml"])],
			_ if cv.mode == Mode::Xml => {
				vec![
					f(&tr!("sqlite.cell.xml_files"), &["xml"]),
					f(&tr!("sqlite.execute_tabs.text_files_txt"), &["txt"]),
				]
			},
			_ => vec![
				f(&tr!("sqlite.execute_tabs.text_files_txt"), &["txt"]),
				f(&tr!("sqlite.cell.xml_files"), &["xml"]),
			],
		}
	};
	filters.push(f(&tr!("sqlite.database.all_files"), &["*"]));
	let ext = if dump {
		"dat"
	} else {
		extension(kind, cv.mode)
	};
	let name = cv
		.cell
		.as_ref()
		.map_or_else(|| String::from("cell"), |c| c.name.clone());
	let dialog = SaveDialog {
		title: Some(tr!("sqlite.cell.choose_a_filename_to_export_data").into_owned()),
		button: Some(tr!("sqlite.cell.export").into_owned()),
		name: Some(format!("{name}.{ext}")),
		filters,
		..SaveDialog::default()
	};
	// A browser tab downloads what the buffer holds now.
	if !WINDOW_PATHS {
		let Some(out) = export_bytes(app, id, dump) else {
			return;
		};
		super::save_file_then(app, dialog, std::sync::Arc::from(out), move |app, result| {
			answer(app, id, Asked::Saved, result);
		});
		return;
	}
	super::save_dialog_then(app, dialog, move |app, result| {
		answer(app, id, Asked::Export { dump }, result);
	});
}

/// What exporting block `id`'s buffer writes (`dump`: its hex dump).
fn export_bytes(app: &Tern, id: u64, dump: bool) -> Option<Vec<u8>> {
	let cv = &app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)?
		.cell;
	let bytes = cv.bytes(&app.ui)?;
	Some(if dump {
		let sel = cv.hex.selection();
		if cv.mode == Mode::Binary && !sel.is_empty() {
			cv.hex.dump()
		} else {
			data::hex_dump(&bytes)
		}
		.into_bytes()
	} else {
		bytes
	})
}

/// Writes the buffer (or its hex dump) to `path`.
pub fn export(app: &mut Tern, id: u64, path: &Path, dump: bool) {
	let Some(out) = export_bytes(app, id, dump) else {
		return;
	};
	let _span = tracing::debug_span!("sqlite.cell_export", path = %path.display(), dump).entered();
	match std::fs::write(path, &out) {
		Ok(()) => {
			tracing::info!(block = id, path = %path.display(), bytes = out.len(), "cell exported");
			stencil_kit::toast(
				&mut app.ui,
				&tr!("sqlite.cell.exported_the_cell"),
				&format!("{} · {}", path.display(), data::human_size(out.len() as u64)),
			);
		},
		Err(e) => {
			tracing::warn!(block = id, path = %path.display(), error = %e, "cell export failed");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("sqlite.cell.couldn_t_export_the_cell"),
				&e.to_string(),
			);
		},
	}
}

/// Open in external application: the buffer goes to a temporary file the
/// system opens; the sheet watches it and offers to apply it (DB4S
/// `openDataWithExternal`).
pub fn open_external(app: &mut Tern, id: u64) {
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let cv = &view.cell;
	let Some(bytes) = cv.bytes(&app.ui) else {
		return;
	};
	let ext = extension(data::kind(&bytes), cv.mode);
	let stamp = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or_default(|d| d.as_nanos() % 1_000_000);
	let path = std::env::temp_dir().join(format!("Tern-cell-{id}-{stamp:06}.{ext}"));
	if let Err(e) = std::fs::write(&path, &bytes) {
		tracing::warn!(block = id, path = %path.display(), error = %e, "cell temp file failed");
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("sqlite.cell.couldn_t_write_a_temporary_file"),
			&e.to_string(),
		);
		return;
	}
	let written = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
	tracing::info!(block = id, path = %path.display(), "cell opened in its default app");
	app.system.open_path(path.clone());
	let now = app.ui.now;
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		&& let Some(old) = view.cell.external.replace(External {
			path,
			written,
			changed: false,
			next: now + WATCH_MS,
		}) {
		let _ = std::fs::remove_file(old.path);
	}
	app.ui.wake_at(now + WATCH_MS);
	app.render();
}

/// Looks at the external file once a second: a save shows in the banner.
fn watch(app: &mut Tern, id: u64) {
	let now = app.ui.now;
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	let Some(ext) = view.cell.external.as_mut() else {
		return;
	};
	if now < ext.next {
		return;
	}
	ext.next = now + WATCH_MS;
	let modified = std::fs::metadata(&ext.path).and_then(|m| m.modified()).ok();
	let changed = modified.is_some() && modified != ext.written;
	let flipped = changed && !ext.changed;
	ext.changed |= changed;
	if flipped {
		tracing::debug!(block = id, path = %ext.path.display(), "cell external file changed");
	}
	app.ui.wake_at(now + WATCH_MS);
	if flipped {
		app.render();
	}
}

/// Apply from file: reads the external file back into the buffer and
/// applies it; the temporary file goes.
pub fn external_apply(app: &mut Tern, id: u64) {
	let Some(ext) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.cell.external.take())
	else {
		return;
	};
	match std::fs::read(&ext.path) {
		Ok(bytes) => {
			tracing::info!(block = id, path = %ext.path.display(), "cell applied its external file");
			take_bytes(app, id, bytes);
			apply(app, id);
		},
		Err(e) => {
			tracing::warn!(block = id, path = %ext.path.display(), error = %e, "cell external read failed");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("sqlite.cell.couldn_t_read_the_file_back"),
				&e.to_string(),
			);
		},
	}
	let _ = std::fs::remove_file(&ext.path);
	app.render();
}

/// Cancel: forgets the external file (and deletes it).
pub fn external_cancel(app: &mut Tern, id: u64) {
	if let Some(ext) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.cell.external.take())
	{
		let _ = std::fs::remove_file(&ext.path);
	}
	app.render();
}

/// What text names when opened: a URL, or a path (relative ones against
/// `base`, the database's folder).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
	/// A URL with a scheme.
	Url(String),
	/// A file or folder.
	Path(PathBuf),
}

/// The URL or existing path `text` names (DB4S `openUrlOrFile`).
fn target_of(text: &str, base: Option<&Path>) -> Option<Target> {
	let t = text.trim();
	if t.is_empty() || t.contains('\n') {
		return None;
	}
	let scheme = t.split_once(':').map(|(s, _)| s);
	if let Some(s) = scheme
		&& s.len() > 1
		&& s
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
		&& s.starts_with(|c: char| c.is_ascii_alphabetic())
	{
		return Some(Target::Url(t.to_owned()));
	}
	if t.starts_with("www.") {
		return Some(Target::Url(format!("https://{t}")));
	}
	let p = Path::new(t);
	let path = if p.is_absolute() {
		p.to_path_buf()
	} else {
		base?.join(p)
	};
	path.exists().then_some(Target::Path(path))
}

/// Open in default application or browser: the text as a URL or path.
pub fn open_default(app: &mut Tern, id: u64) {
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let Some(bytes) = view.cell.bytes(&app.ui) else {
		return;
	};
	let text = String::from_utf8_lossy_owned(bytes);
	let base = app.session.pane(id).and_then(Pane::sqlite).and_then(|b| {
		b.target
			.path()
			.and_then(Path::parent)
			.map(Path::to_path_buf)
	});
	match target_of(&text, base.as_deref()) {
		Some(target) => {
			let shown = match &target {
				Target::Url(u) => u.clone(),
				Target::Path(p) => p.display().to_string(),
			};
			match target {
				Target::Url(u) => app.system.open_url(u),
				Target::Path(p) => app.system.open_path(p),
			}
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&format!("Opening '{shown}'..."),
				"",
			);
		},
		None => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("sqlite.cell.value_is_not_a_valid_url_or"),
			text.trim(),
		),
	}
}

/// Copy Hex and ASCII: the selection (or everything) as a readable dump.
pub fn copy_hex_ascii(app: &mut Tern, id: u64) {
	let Some(dump) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.filter(|v| v.cell.mode == Mode::Binary)
		.map(|v| v.cell.hex.dump())
	else {
		return;
	};
	let lines = xutf::lines_str(&dump, xutf::LineEnds::Lf).count();
	app.system
		.set_clipboard(stencil_window::ClipboardData { text: Some(dump), ..Default::default() });
	stencil_kit::toast(
		&mut app.ui,
		&tr!("sqlite.cell.copied_hex_and_ascii"),
		&tr!(
			"sqlite.cell.lines_line_value",
			lines = stencil_i18n::Arg::display(&(lines)),
			value = stencil_i18n::Arg::display(&(if lines == 1 { "" } else { "s" }))
		),
	);
}

/// ⌘C in the sheet: the hex editor's selection (the code view copies its
/// own); whether it did.
pub fn copy(app: &mut Tern, id: u64) -> bool {
	let Tern { ui, stage, system, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::sqlite::SqliteView>(id) else {
		return false;
	};
	let cv = &mut view.cell;
	if !cv.focused(ui) {
		return false;
	}
	if cv.mode == Mode::Binary && cv.hex.focused(ui) {
		if let Some(text) = cv.hex.copied() {
			system.set_clipboard(stencil_window::ClipboardData {
				text: Some(text),
				..Default::default()
			});
		}
		return true;
	}
	if cv.mode.coded() && cv.code.view(ui).is_some_and(|v| v.focused(ui)) {
		cv.code.with(ui, |ui, view, doc| view.copy(ui, doc));
		return true;
	}
	false
}

/// A paste while the hex editor has focus goes into it; whether it did.
pub fn paste(app: &mut Tern, id: u64, text: &str) -> bool {
	let focused = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| v.cell.mode == Mode::Binary && v.cell.hex.focused(&app.ui));
	if focused {
		app.ui
			.handle_input(stencil_ui::InputEvent::Paste(text.to_owned()));
	}
	focused
}

/// A native dialog the sheet opened answered.
fn answer(app: &mut Tern, id: u64, asked: Asked, result: DialogResult) {
	match (asked, result) {
		(Asked::Unsaved, DialogResult::Message { button: 0, .. }) => apply_resolving(app, id),
		(Asked::Unsaved, DialogResult::Message { button: 1, .. }) => discard_resolving(app, id),
		(Asked::Invalid(value), DialogResult::Message { button: 0, .. }) => {
			// Written to the cell that was edited, not whichever the grids
			// show now.
			let cell = app
				.stage
				.registered::<crate::view::sqlite::SqliteView>(id)
				.and_then(|v| v.cell.resolving.as_ref())
				.map(|r| r.cell.clone());
			match cell {
				Some(cell) => write(app, id, &cell, value),
				None => cancel_resolving(app, id),
			}
		},
		(Asked::Unsaved | Asked::Invalid(_), _) => cancel_resolving(app, id),
		(Asked::Import { reference }, DialogResult::Open { files, blobs }) => {
			if let Some(path) = files.first() {
				import(app, id, path, reference);
			} else if let Some(blob) = blobs.first() {
				take_contents(app, id, &blob.name, blob.bytes.to_vec());
			}
		},
		(Asked::Export { dump }, DialogResult::Save(Some(path))) => export(app, id, &path, dump),
		(Asked::Saved, DialogResult::Written(Ok(true))) => {
			stencil_kit::toast(&mut app.ui, &tr!("sqlite.cell.exported_the_cell"), "");
		},
		(Asked::Saved, DialogResult::Written(Err(e))) => {
			tracing::warn!(block = id, error = %e, "cell export failed");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("sqlite.cell.couldn_t_export_the_cell"),
				&e,
			);
		},
		_ => {},
	}
}

/// Whether `chord` can run.
pub fn applies(app: &Tern, view: &SqliteView, chord: Chord) -> bool {
	let shown = app
		.session
		.pane(view.id)
		.and_then(Pane::sqlite)
		.is_some_and(|b| b.sheet == Some(Sheet::Cell));
	let cv = &view.cell;
	if !shown || cv.cell.is_none() {
		return false;
	}
	let inside = cv.focused(&app.ui);
	let hex = cv.mode == Mode::Binary;
	match chord {
		Chord::Apply => inside && !cv.read_only,
		Chord::Discard => inside && cv.modified,
		Chord::CopyHexAscii => inside && hex,
		Chord::SetNull | Chord::Overwrite | Chord::Import => !cv.read_only,
		Chord::ImportReference => WINDOW_PATHS && !cv.read_only,
		Chord::Export => !cv.null,
		Chord::OpenExternal => WINDOW_PATHS && !cv.null,
		Chord::ExportDump => hex && !cv.null,
		Chord::OpenDefault => !cv.null && matches!(cv.mode, Mode::Text | Mode::RtlText),
		Chord::WordWrap | Chord::AutoFormat | Chord::AutoSwitch | Chord::Focus => true,
		Chord::SortKeys => app.session.settings.sqlite.indent_compact,
		Chord::ModeText
		| Chord::ModeRtl
		| Chord::ModeBinary
		| Chord::ModeImage
		| Chord::ModeJson
		| Chord::ModeXml
		| Chord::ModeSvg
		| Chord::ModeEvaluation => mode_of(chord).is_some_and(|m| m != cv.mode),
	}
}

/// The mode a mode chord picks.
const fn mode_of(chord: Chord) -> Option<Mode> {
	Some(match chord {
		Chord::ModeText => Mode::Text,
		Chord::ModeRtl => Mode::RtlText,
		Chord::ModeBinary => Mode::Binary,
		Chord::ModeImage => Mode::Image,
		Chord::ModeJson => Mode::Json,
		Chord::ModeXml => Mode::Xml,
		Chord::ModeSvg => Mode::Svg,
		Chord::ModeEvaluation => Mode::Evaluation,
		_ => return None,
	})
}

/// Runs `chord` in block `id`.
pub fn chord(app: &mut Tern, id: u64, chord: Chord) {
	if let Some(mode) = mode_of(chord) {
		set_mode(app, id, mode);
		return;
	}
	match chord {
		Chord::Apply => apply(app, id),
		Chord::Discard => discard(app, id),
		Chord::SetNull => set_null(app, id),
		Chord::Import => ask_import(app, id, false),
		Chord::ImportReference => ask_import(app, id, true),
		Chord::Export => ask_export(app, id, false),
		Chord::ExportDump => ask_export(app, id, true),
		Chord::OpenExternal => open_external(app, id),
		Chord::OpenDefault => open_default(app, id),
		Chord::CopyHexAscii => copy_hex_ascii(app, id),
		Chord::Overwrite => toggle_overwrite(app, id),
		Chord::WordWrap => toggle(app, id, Toggle::Wrap),
		Chord::AutoFormat => toggle(app, id, Toggle::Format),
		Chord::SortKeys => toggle(app, id, Toggle::SortKeys),
		Chord::AutoSwitch => toggle(app, id, Toggle::AutoSwitch),
		Chord::Focus => focus_editor(app, id),
		_ => {},
	}
}

/// The sheet's `state`.
pub fn state(ui: &Document, view: &SqliteView) -> serde_json::Value {
	let cv = &view.cell;
	let text = cv.text();
	serde_json::json!({
		"cell": cv.cell.as_ref().map(|c| serde_json::json!({
			"source": if c.source == Source::Browse { "browse" } else { "execute" },
			"table": c.table.as_ref().map(|t| t.name.clone()),
			"row": c.row,
			"column": c.name,
			"key": c.key.to_string(),
			"class": format!("{:?}", c.value.class()).to_lowercase(),
		})),
		"mode": cv.mode.code(),
		"read_only": cv.read_only,
		"why": cv.why,
		"modified": cv.modified,
		"null": cv.null,
		"unshown": cv.unshown,
		"info": cv.cell.as_ref().map_or_else(String::new, |_| compute_info(ui, cv)),
		"text": text.chars().take(4000).collect::<String>(),
		"invalid": cv.invalid.as_ref().map(|i| serde_json::json!({ "message": i.message, "line": i.line, "column": i.column, "offset": i.offset })),
		"diagnostics": cv.code.view(ui).map_or(&[][..], |v| v.diagnostics()).iter().map(|d| serde_json::json!({ "start": d.range.start, "end": d.range.end, "message": d.message })).collect::<Vec<_>>(),
		"hex": serde_json::json!({
			"len": cv.hex.bytes().len(),
			"caret": cv.hex.caret().0,
			"selection": [cv.hex.selection().start, cv.hex.selection().end],
		}),
		"overwrite": cv.overwrite,
		"evaluating": cv.jobs.iter().any(|j| matches!(j, Job::Eval(..))),
		"external": cv.external.as_ref().map(|e| serde_json::json!({ "path": e.path, "changed": e.changed })),
		"asking": cv.resolving.is_some(),
	})
}

/// A byte offset in the hex editor: decimal, or hexadecimal after `0x`
/// (`sqlite cell hex-goto 0x13`). Spelled back in decimal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offset(pub usize);

impl FromStr for Offset {
	type Err = ParseIntError;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		s.strip_prefix("0x")
			.map_or_else(|| s.parse(), |hex| usize::from_str_radix(hex, 16))
			.map(Self)
	}
}

impl fmt::Display for Offset {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.0)
	}
}

impl Arg for Offset {}

/// A `sqlite cell …` world command.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Edits a cell of a table's row, as Browse Data hands it over.
	#[op("sqlite cell load {table} {rowid} {column}")]
	Load(String, i64, String),
	/// Switches the editor mode.
	#[op("sqlite cell mode {mode}")]
	Mode(Mode),
	/// Replaces the text editor's content.
	#[op("sqlite cell type {text...}")]
	Type(String),
	/// Moves the hex editor's caret to a byte offset.
	#[op("sqlite cell hex-goto {offset}")]
	HexGoto(Offset),
	/// Types hex digits into the hex editor.
	#[op("sqlite cell hex-type {digits...}")]
	HexType(String),
	/// Writes the edited value to the cell.
	#[op("sqlite cell apply")]
	Apply,
	/// Sets the value to NULL (Apply writes it).
	#[op("sqlite cell null")]
	Null,
	/// Drops the edits and shows the cell again.
	#[op("sqlite cell discard")]
	Discard,
	/// Imports a file's content as the value.
	#[op("sqlite cell import {path}")]
	Import(String),
	/// Sets the value to a file's path.
	#[op("sqlite cell import-ref {path}")]
	ImportReference(String),
	/// Exports the value to a file.
	#[op("sqlite cell export {path}")]
	Export(String),
	/// Exports the value's hex dump to a file.
	#[op("sqlite cell export-dump {path}")]
	ExportDump(String),
	/// Opens the value in an external app and watches its file.
	#[op("sqlite cell external")]
	External,
	/// Reads the externally edited file back and applies it.
	#[op("sqlite cell external-apply")]
	ExternalApply,
	/// Forgets the externally edited file and deletes it.
	#[op("sqlite cell external-cancel")]
	ExternalCancel,
	/// Opens the URL or path the value names in its default app.
	#[op("sqlite cell open-default")]
	OpenDefault,
	/// Copies the hex editor's bytes as hex and ASCII.
	#[op("sqlite cell copy-hex")]
	CopyHex,
	/// Turns the editors' overwrite mode on or off.
	#[op("sqlite cell overwrite {on}")]
	Overwrite(OnOff),
	/// Turns a bar toggle on or off.
	#[op("sqlite cell {toggle} {on}")]
	Toggle(Toggle, OnOff),
}

impl Script {
	/// Runs it on block `id`.
	#[cfg(native)]
	pub fn run(&self, app: &mut Tern, id: u64) -> Result<Settle<Tern>, CommandError> {
		let has_cell = app
			.stage
			.registered::<crate::view::sqlite::SqliteView>(id)
			.is_some_and(|v| v.cell.cell.is_some());
		if !matches!(self, Self::Load(..)) && !has_cell {
			return Err(CommandError::Failed(
				tr!("sqlite.cell.the_edit_cell_sheet_has_no_cell").into_owned(),
			));
		}
		match self {
			Self::Load(table, rowid, column) => {
				super::set_sheet(app, id, Some(Sheet::Cell));
				load_cell(app, id, ObjectId::main(table.clone()), *rowid, column.clone())
					.map_err(CommandError::Failed)?;
			},
			Self::Mode(mode) => set_mode(app, id, *mode),
			Self::Type(text) => {
				let Some((ui, cv, settings)) = parts(app, id) else {
					return Err(CommandError::Failed(tr!("sqlite.cell.no_sheet").into_owned()));
				};
				if cv.read_only {
					return Err(CommandError::Failed(format!("read-only: {}", cv.why)));
				}
				match cv.mode {
					Mode::RtlText => cv.rtl.set_value(ui, text),
					m if m.coded() => {
						cv.unshown = false;
						set_doc(ui, cv, text);
						if m == Mode::Svg {
							let waker = cv.waker.clone();
							cv.image
								.with(ui, |ui, img| img.set_svg_source(ui, text, &waker));
						}
					},
					_ => {
						return Err(CommandError::Failed(
							tr!("sqlite.cell.the_mode_has_no_text_editor").into_owned(),
						));
					},
				}
				cv.modified = true;
				cv.null = false;
				cv.invalid = None;
				show(ui, cv, settings);
			},
			Self::HexGoto(offset) => {
				let Some((ui, cv, _)) = parts(app, id) else {
					return Err(CommandError::Failed(tr!("sqlite.cell.no_sheet").into_owned()));
				};
				cv.hex.goto(ui, offset.0);
				update_info(ui, cv);
			},
			Self::HexType(digits) => {
				let Some((ui, cv, settings)) = parts(app, id) else {
					return Err(CommandError::Failed(tr!("sqlite.cell.no_sheet").into_owned()));
				};
				if cv.mode != Mode::Binary || cv.read_only {
					return Err(CommandError::Failed(
						tr!("sqlite.cell.the_hex_editor_isn_t_editable").into_owned(),
					));
				}
				cv.hex.type_text(ui, digits);
				cv.modified = true;
				cv.null = false;
				show(ui, cv, settings);
			},
			Self::Apply => apply(app, id),
			Self::Null => set_null(app, id),
			Self::Discard => discard(app, id),
			Self::Import(path) => import(app, id, Path::new(path), false),
			Self::ImportReference(path) => import(app, id, Path::new(path), true),
			Self::Export(path) => export(app, id, Path::new(path), false),
			Self::ExportDump(path) => export(app, id, Path::new(path), true),
			Self::External => open_external(app, id),
			Self::ExternalApply => external_apply(app, id),
			Self::ExternalCancel => external_cancel(app, id),
			Self::OpenDefault => open_default(app, id),
			Self::CopyHex => copy_hex_ascii(app, id),
			Self::Toggle(which, on) => {
				let s = &app.session.settings.sqlite;
				let now = match which {
					Toggle::AutoSwitch => s.auto_switch_mode,
					Toggle::Wrap => s.editor_word_wrap,
					Toggle::Format => s.indent_compact,
					Toggle::SortKeys => s.sort_keys,
				};
				if now != on.on() {
					toggle(app, id, *which);
				}
			},
			Self::Overwrite(on) => {
				if app
					.stage
					.registered::<crate::view::sqlite::SqliteView>(id)
					.is_some_and(|v| v.cell.overwrite != on.on())
				{
					toggle_overwrite(app, id);
				}
			},
		}
		app.render();
		Ok(Settle::Until { done: super::settled, then: super::world::SETTLE_MS })
	}
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use stencil_db::sqlite::data::{Image, ImageFormat, Kind};

	use super::{Mode, Offset, Script, Target, target_of};

	#[test]
	fn auto_switch_maps_kinds_like_db4s() {
		assert_eq!(Mode::for_kind(Kind::Null), Mode::Text);
		assert_eq!(Mode::for_kind(Kind::Text), Mode::Text);
		assert_eq!(Mode::for_kind(Kind::RtlText), Mode::RtlText);
		assert_eq!(Mode::for_kind(Kind::Json), Mode::Json);
		assert_eq!(Mode::for_kind(Kind::Xml), Mode::Xml);
		assert_eq!(Mode::for_kind(Kind::Binary), Mode::Binary);
		assert_eq!(Mode::for_kind(Kind::Svg { width: 1.0, height: 1.0 }), Mode::Svg);
		let png = Image { format: ImageFormat::Png, width: 4, height: 4 };
		assert_eq!(Mode::for_kind(Kind::Image(png)), Mode::Image);
	}

	#[test]
	fn values_open_as_urls_or_existing_paths() {
		assert_eq!(
			target_of(" https://example.com/x ", None),
			Some(Target::Url(String::from("https://example.com/x")))
		);
		assert_eq!(target_of("mailto:a@b.c", None), Some(Target::Url(String::from("mailto:a@b.c"))));
		assert_eq!(
			target_of("www.example.com", None),
			Some(Target::Url(String::from("https://www.example.com")))
		);
		let dir = std::env::temp_dir();
		let file = dir.join("tern-cell-target-test.txt");
		std::fs::write(&file, b"x").unwrap();
		assert_eq!(
			target_of("tern-cell-target-test.txt", Some(&dir)),
			Some(Target::Path(file.clone()))
		);
		assert_eq!(target_of(&file.to_string_lossy(), None), Some(Target::Path(file.clone())));
		std::fs::remove_file(&file).unwrap();
		assert_eq!(target_of("missing-file.txt", Some(Path::new("/"))), None);
		assert_eq!(target_of("two\nlines", None), None);
		assert_eq!(target_of("", None), None);
	}

	#[test]
	fn scripts_round_trip() {
		for line in [
			"sqlite cell load \"albums\" 3 \"meta\"",
			"sqlite cell mode json",
			"sqlite cell type \"{\\\"a\\\": 1,\\n  \\\"b\\\": [2 3]\\n}\"",
			"sqlite cell hex-goto 0x13",
			"sqlite cell hex-type 4142",
			"sqlite cell apply",
			"sqlite cell null",
			"sqlite cell export-dump \"/tmp/x y.dat\"",
			"sqlite cell format off",
			"sqlite cell overwrite on",
		] {
			let script: Script = line.parse().unwrap_or_else(|e| panic!("{line}: {e}"));
			assert_eq!(script.to_string().parse::<Script>(), Ok(script), "{line}");
		}
		assert_eq!("sqlite cell hex-goto 0x13".parse::<Script>(), Ok(Script::HexGoto(Offset(19))));
		assert!("sqlite cell mode nope".parse::<Script>().is_err());
		for mode in Mode::ALL {
			assert_eq!(mode.to_string(), mode.code());
		}
	}
}
