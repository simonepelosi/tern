//! The Execute SQL area (DB4S's third tab, `SqlExecutionArea`): SQL
//! editor tabs over the results grid and the message pane, and the SQL
//! Log drawer (DB4S's SQL Log dock).
//!
//! ```text
//! .sq-area.sq-execute
//!   .sq-x-bar      SQL 1 ● | Report.sql × | +      ▶ Execute ⌘⏎  ⇥ Line ⇧F5  ■ Stop  ⋯
//!   .sv            the editor (one code view per tab) │ results / messages
//!     .sq-x-eds    .sq-x-ed per tab (the current one shows)
//!     .sv          .sq-x-res (count, Save results ▾, the grid) / .sq-x-msg
//! ```
//!
//! [`tabs`] keeps the SQL tabs (their documents and code views, files,
//! titles, the project's `sql_tabs`), [`run`] executes them statement by
//! statement on the connection, [`results`] shows what the last
//! row-returning statement returned and the message pane, [`complete`]
//! completes as the user types, [`log`] is the SQL Log drawer and
//! [`script`] the `sqlite execute …` world commands.
//!
//! Editors are code views keyed by synthetic editor ids
//! ([`super::code_id`]: the block and the tab's key), so the editor's host
//! callbacks ([`code`], [`edited`], [`menu`] …) land on the right tab.

mod close;
pub mod complete;
mod log;
pub mod phone;
mod results;
mod run;
mod script;
mod tabs;

use std::borrow::Cow;

use stencil_code::{MenuContext, keys::Chord as CodeChord};
use stencil_db::sqlite::run::Scope;
use stencil_i18n::tr;
use stencil_kit::{Axis, DialogHandle, Kbds, MenuChild, Split, SplitAction, SplitHandle};
use stencil_ui::{
	Document, Event, EventKind, Key, NodeId, RetainedComponent, Tag, VarValue, css::Length, ui,
};
use stencil_window::system::DialogResult;
use tern_icons::Icon;

pub(super) use self::log::find_keys as log_find_keys;
pub use self::{
	close::{
		asks_close, cancel as cancel_close, fileless, guard_close, project_saved, project_unsaved,
	},
	log::{
		LogView, find as find_log, find_bar as log_find_bar, focused as log_focused, mount_log,
		sync_log,
	},
	results::{load_all, plot_feed, select_rows},
	script::Script,
	tabs::{flush, insert_text, open_sql, save_files},
};
use super::SqliteView;
use crate::{
	settings::sqlite::SqliteSettings,
	view::{
		Tern,
		ask::Question,
		keymap::{self, SqliteChord, sqlite::execute::Key as Chord},
		menus,
	},
};

#[derive(Clone, Copy)]
enum ExecAct {
	NewTab,
	Run(Scope),
	Stop,
	MoreMenu(NodeId),
}

#[derive(Default)]
struct ExecuteProps {
	can_run:    bool,
	running:    bool,
	run_keys:   Vec<Cow<'static, str>>,
	stop_title: String,
	chips:      Vec<tabs::Chip>,
}

#[derive(Default)]
struct ExecuteState {
	props: ExecuteProps,
	strip: NodeId,
	frame: NodeId,
}

struct ExecutePane;

impl RetainedComponent for ExecutePane {
	type Action = ExecAct;
	type Props<'a> = ExecuteProps;
	type State = ExecuteState;

	fn mount(doc: &mut Document, parent: NodeId, props: Self::Props<'_>) -> (NodeId, Self::State) {
		let root = doc.create(Tag::Section);
		doc.append(parent, root);
		(root, ExecuteState { props, ..Default::default() })
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut Self::State, props: Self::Props<'_>) {
		state.props = props;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut Self::State) {
		let p = &state.props;
		let fresh = state.frame == NodeId::default();
		let mut bar = NodeId::default();
		let run_dis = (!p.can_run).then_some("");
		let stop_dis = (!p.running).then_some("");
		let (run_title, kbds) =
			super::chord_button(SqliteChord::Execute(Chord::Execute), &p.run_keys);
		ui!(patch doc, root =>
			<section class="sq-area sq-execute" class:running={p.running} aria-label={tr!("sqlite.execute.execute_sql")}>
			<div ref={&mut bar} class="sq-x-bar" aria-label={tr!("sqlite.execute.execute_sql")}>
				<div ref={&mut state.strip} class="sq-x-tabs"/>
				<button class="icon-btn sq-hb sq-x-add" aria-label={tr!("sqlite.execute.new_sql_tab")}
					on:click={ExecAct::NewTab}><i:plus/></button>
				<span class="sq-sp"/>
				<span class="sq-x-acts sq-hbs" on:pointerdown={|_, ev| ev.stop()}>
					<button class="btn sm sq-x-run" class:dis={!p.can_run} class:busy={p.running}
						disabled={run_dis} title={run_title} aria-label={Chord::Execute.label()}
						on:click={ExecAct::Run(Scope::All)}>
						<i:play/><span class="lbl">{tr!("sqlite.execute.execute")}</span><Kbds props={kbds}/>
					</button>
					<button class="icon-btn sq-hb" class:dis={!p.can_run} disabled={run_dis}
						title={super::chord_title(SqliteChord::Execute(Chord::ExecuteLine))} aria-label={Chord::ExecuteLine.label()}
						on:click={ExecAct::Run(Scope::Line)}><i:corner-down-right/></button>
					<button class="icon-btn sq-hb sq-x-stop" class:dis={!p.running} disabled={stop_dis}
						title={p.stop_title.as_str()} aria-label={Chord::Stop.label()}
						on:click={ExecAct::Stop}><i:stop/></button>
					<span class="sq-div"/>
					<button class="icon-btn sq-hb" aria-label={tr!("sqlite.execute.sql_menu")} title="SQL"
						on:click={move |doc, ev| doc.emit(ev.current, ExecAct::MoreMenu(ev.current))}><i:more/></button>
				</span>
			</div>
			<div ref={&mut state.frame} class="sq-x-frame"/>
			</section>
		);
		if fresh {
			stencil_kit::Toolbar::attach(doc, bar);
			stencil_kit::Tabs::<()>::attach(doc, state.strip, "SQL tabs");
		}
		tabs::render_strip(doc, state.strip, &p.chips);
	}
}

/// Whether a SQL completion list is open in [`ExecuteView::eds`] (read
/// synchronously by [`stencil_code::CodePolicy::keeps`]).
#[derive(Clone, Copy, Default)]
pub(super) struct CompletionOpen(pub(super) bool);

/// The Execute SQL area.
pub struct ExecuteView {
	/// `.sq-area.sq-execute`.
	pub root:         NodeId,
	/// Editor │ results.
	split:            SplitHandle,
	/// Results / messages.
	lower:            SplitHandle,
	/// The editors' container.
	eds:              NodeId,
	/// The window's wake for new SQL tab documents.
	waker:            stencil_thread::Wake,
	/// The results pane.
	res:              results::Pane,
	/// The SQL tabs.
	tabs:             Vec<tabs::Tab>,
	/// The shown tab, an index into `tabs`.
	current:          usize,
	/// The next tab's key.
	next_key:         u32,
	/// The number the next new tab's title takes (`SQL n`; DB4S starts
	/// over once the last tab closes).
	counter:          u32,
	/// The tabs were read from the block's project.
	loaded:           bool,
	/// The statements running, if any.
	running:          Option<run::Running>,
	/// The completion list, while open.
	pub completion:   Option<complete::Completion>,
	/// Editor zoom steps over the set font size.
	zoom:             i16,
	/// What the editors last showed of the settings.
	applied:          Option<Applied>,
	/// The tabs' text waits to go into the project.
	persist_due:      bool,
	/// The tab being renamed inline: its key.
	renaming:         Option<u32>,
	/// Close this tab once its save lands (the unsaved-tab question).
	close_after_save: Option<u32>,
	/// A tab chip being dragged.
	chip_drag:        Option<tabs::ChipDrag>,
	/// Document time when a dragged chip released, to suppress its trailing
	/// click.
	drag_ended_at:    Option<f64>,
	/// The Save as view dialog, while open.
	view_dialog:      Option<DialogHandle>,
	/// A close of the database waiting on the area's questions.
	guard:            Option<close::Guard>,
	/// The SQL page's parts on the phone.
	pub phone:        phone::Phone,
}

/// The settings the editors last applied.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Applied {
	/// Font family.
	font:     String,
	/// Font size (px, zoom included).
	size:     u16,
	/// Tab width.
	tab:      u8,
	/// Indent with tabs.
	tabs:     bool,
	/// Wrap.
	wrap:     stencil_code::WrapMode,
	/// Side by side.
	tiling:   bool,
	/// The results' font size.
	res_size: u8,
	/// Error indicators.
	errors:   bool,
}

impl ExecuteView {
	fn parts<'a>(&self, doc: &'a Document) -> &'a ExecuteState {
		doc.component_state::<ExecutePane>(self.root)
			.expect("mounted SQL editor")
	}

	/// Whether it waits for a job of its own (statements, result pages).
	pub fn busy(&self) -> bool {
		self.running.is_some() || self.tabs.iter().any(|t| t.results.borrow().busy())
	}

	/// Whether statements run.
	pub const fn runs(&self) -> bool {
		self.running.is_some()
	}

	/// The current tab.
	fn tab(&self) -> Option<&tabs::Tab> {
		self.tabs.get(self.current)
	}

	/// The current tab, mutably.
	fn tab_mut(&mut self) -> Option<&mut tabs::Tab> {
		self.tabs.get_mut(self.current)
	}

	/// Tab `key`'s index.
	fn index(&self, key: u32) -> Option<usize> {
		self.tabs.iter().position(|t| t.key == key)
	}
}

/// Mounts block `id`'s Execute SQL area into `parent`.
pub fn mount(
	ui: &mut Document,
	parent: NodeId,
	id: u64,
	waker: stencil_thread::Wake,
) -> ExecuteView {
	let root = ui.mount_component::<ExecutePane>(parent, ExecuteProps::default());
	let parts = ui
		.component_state::<ExecutePane>(root)
		.expect("mounted SQL editor");
	let (strip, frame) = (parts.strip, parts.frame);
	ui.on_action(root, move |doc, act: &ExecAct| {
		let act = *act;
		crate::view::defer(doc, move |app| match act {
			ExecAct::NewTab => tabs::new_tab(app, id, None, String::new()),
			ExecAct::Run(scope) => run::execute(app, id, scope),
			ExecAct::Stop => run::stop(app, id),
			ExecAct::MoreMenu(anchor) => more_menu_at(app, id, anchor),
		});
		true
	});
	tabs::wire_strip(ui, strip, id);
	let (split, lower, eds, res) = mount_panes(ui, frame, id, false, 500, 720);
	let phone = phone::mount(ui, root, frame, id);
	ExecuteView {
		root,
		split,
		lower,
		eds,
		waker,
		res,
		tabs: Vec::new(),
		current: 0,
		next_key: 1,
		counter: 1,
		loaded: false,
		running: None,
		completion: None,
		zoom: 0,
		applied: None,
		persist_due: false,
		renaming: None,
		close_after_save: None,
		chip_drag: None,
		drag_ended_at: None,
		view_dialog: None,
		guard: None,
		phone,
	}
}

fn mount_split(
	ui: &mut Document,
	parent: NodeId,
	axis: Axis,
	fraction: f32,
	default_fraction: f32,
	min: (f32, f32),
	label: String,
	editor: bool,
) -> SplitHandle {
	let split = ui.mount_component::<Split<()>>(
		parent,
		Split::<()>::default()
			.axis(axis)
			.fraction(fraction)
			.default_fraction(default_fraction)
			.min(min.0, min.1)
			.label(label),
	);
	ui.on_action::<SplitAction>(split, move |doc, action| {
		let SplitAction::Resize(f) = *action;
		crate::view::defer(doc, move |app| save_split(app, f, editor));
		true
	});
	Split::<()>::handle(&ui, split).expect("the split mounted")
}

/// Mounts the editor/results split (side by side with `tiling`) into
/// `frame` with the fractions (per mille) the settings keep: the split,
/// the lower split, the editors' container and the results pane.
fn mount_panes(
	ui: &mut Document,
	frame: NodeId,
	id: u64,
	tiling: bool,
	editor: u16,
	results: u16,
) -> (SplitHandle, SplitHandle, NodeId, results::Pane) {
	let split = mount_split(
		ui,
		frame,
		if tiling { Axis::Row } else { Axis::Column },
		f32::from(editor) / 1000.0,
		0.5,
		(80.0, 96.0),
		tr!("sqlite.execute.resize_the_editor_and_the_results").into_owned(),
		true,
	);
	let eds = ui.create(Tag::Div);
	ui.add_class(eds, "sq-x-eds");
	ui.set_state(eds, CompletionOpen(false));
	ui.append(split.first, eds);
	ui.on(eds, EventKind::KeyDown, move |doc, ev| editor_keys_at(doc, eds, id, ev));
	ui.on(eds, EventKind::DragOver, |_, ev| {
		if ev.data.as_ref().is_some_and(|d| d.files.len() == 1) {
			ev.set_drop_operation(Some(stencil_ui::DropOp::Copy));
			ev.prevent();
			ev.stop();
		}
	});
	ui.on(eds, EventKind::Drop, move |doc, ev| {
		let file = ev
			.data
			.as_ref()
			.filter(|d| d.files.len() == 1)
			.map(|d| d.files[0].clone());
		if let Some(path) = file {
			ev.prevent();
			ev.stop();
			crate::view::defer(doc, move |app| tabs::drop_file(app, id, &path));
		}
	});
	let lower = mount_split(
		ui,
		split.second,
		Axis::Column,
		f32::from(results) / 1000.0,
		0.72,
		(64.0, 44.0),
		tr!("sqlite.execute.resize_the_results_and_the_messages").into_owned(),
		false,
	);
	let res = results::mount(ui, lower.first, lower.second, id);
	super::attach_execution(ui, eds);
	super::attach_execution(ui, res.root);
	super::attach_execution(ui, res.msg_root);
	(split, lower, eds, res)
}

/// Keeps a split's new fraction in the settings (`editor`: the editor's
/// split, else the results').
fn save_split(app: &mut Tern, fraction: f32, editor: bool) {
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "a clamped per-mille fraction"
	)]
	let mille = (fraction.clamp(0.05, 0.95) * 1000.0).round() as u16;
	let s = &mut app.session.settings.sqlite;
	if editor {
		s.editor_split = mille;
	} else {
		s.results_split = mille;
	}
	app.session.save_settings();
}

/// The toolbar and read-only notice share the binding that can stop the run.
pub(super) fn stop_title(app: &Tern, id: u64) -> String {
	let chord = SqliteChord::Execute(Chord::Stop);
	let keys = super::shortcut_caps(app, id, chord);
	super::title_with_keys(chord.label(), &keymap::label(&keys))
}

/// A chord's keycaps for a menu row.
fn chord_sub(chord: Chord) -> MenuChild {
	crate::view::menus::chord(&super::super::keymap::shown_caps(
		&super::super::keymap::Action::Sqlite(super::super::keymap::SqliteChord::Execute(chord)),
	))
}

/// Reads every open block's SQL tabs from its project the first time its
/// database is open (documents need the window's waker, so this runs
/// with the app, before the views sync).
pub fn prepare(app: &mut Tern) {
	let ids: Vec<u64> = app
		.stage
		.registered_views::<crate::view::sqlite::SqliteView>()
		.filter(|v| v.is_open() && !v.execute.loaded)
		.map(|v| v.id)
		.collect();
	for id in ids {
		tabs::load(app, id);
	}
	log::prepare(app);
}

/// Brings the area up to date with the view, its block and the settings.
pub fn sync(
	ui: &mut Document,
	view: &mut SqliteView,
	run_keys: Vec<Cow<'static, str>>,
	stop_title: String,
	settings: &SqliteSettings,
) {
	apply_settings(ui, view, settings);
	// The completion list goes with the editor's focus.
	let eds = view.execute.eds;
	let in_editor = ui
		.focused()
		.is_some_and(|f| f == eds || ui.ancestors(f).any(|a| a == eds));
	if !in_editor {
		complete::remove(ui, &mut view.execute);
	}
	let running = view.execute.running.is_some();
	ui.patch_component::<ExecutePane>(view.execute.root, ExecuteProps {
		can_run: view.is_open() && !running,
		running,
		run_keys,
		stop_title,
		chips: tabs::chips(&view.execute, settings),
	});
	results::sync(ui, view, settings);
	if super::phone_query::on(ui) {
		phone::sync(ui, view, in_editor);
	} else {
		phone::unsync(ui, &mut view.execute);
	}
}

/// The editor's wrap mode for DB4S's `editor/wrap_lines` setting.
const fn wrap_mode(wrap: crate::settings::sqlite::Wrap) -> stencil_code::WrapMode {
	use stencil_code::WrapMode;

	use crate::settings::sqlite::Wrap;
	match wrap {
		Wrap::Never => WrapMode::Never,
		Wrap::Word => WrapMode::Word,
		Wrap::Character => WrapMode::Character,
		Wrap::Whitespace => WrapMode::Whitespace,
	}
}

/// The SQL editor and the log share a face, falling back to the theme's
/// monospace family.
fn apply_editor_font(ui: &mut Document, root: NodeId, family: &str) {
	ui.patch_property(
		root,
		"--sq-ed-font",
		(!family.is_empty()).then_some(VarValue::Quoted(family)),
	);
}

/// Applies the editor settings (font, size, zoom, tabs, wrap) to every
/// tab and the tiling to the split.
fn apply_settings(ui: &mut Document, view: &mut SqliteView, settings: &SqliteSettings) {
	let x = &mut view.execute;
	let base = i32::from(super::code_font_px(settings.editor_font_size.max(6)));
	let size = u16::try_from((base + i32::from(x.zoom)).clamp(6, 40)).unwrap_or(13);
	let want = Applied {
		font: settings.editor_font.clone(),
		size,
		tab: settings.tab_size,
		tabs: settings.indent_tabs,
		// A phone wraps: a 390pt editor can't scroll a statement sideways.
		wrap: if super::phone_query::on(ui) {
			stencil_code::WrapMode::Word
		} else {
			wrap_mode(settings.wrap)
		},
		tiling: settings.horizontal_tiling,
		res_size: settings.results_font_size,
		errors: settings.error_indicators,
	};
	if x.applied.as_ref() == Some(&want) {
		return;
	}
	// The split was mounted stacked at the default fractions: the first
	// apply puts the settings' in.
	let first = x.applied.is_none();
	if first {
		x.split
			.set_fraction(ui, f32::from(settings.editor_split) / 1000.0);
		x.lower
			.set_fraction(ui, f32::from(settings.results_split) / 1000.0);
	}
	let tiling_changed = x
		.applied
		.as_ref()
		.map_or(want.tiling, |a| a.tiling != want.tiling);
	if tiling_changed {
		retile(ui, view.id, x, &want, settings);
	}
	apply_editor_font(ui, x.eds, &want.font);
	ui.style(x.root)
		.var("--sq-res-fs", Length::Px(super::font_px(want.res_size.max(6))));
	ui.toggle_class(x.root, "tiled", want.tiling);
	ui.toggle_class(x.root, "plain-errors", !want.errors);
	for tab in &mut x.tabs {
		tabs::apply_to(ui, tab, &want);
	}
	x.applied = Some(want);
}

/// Mounts the split again for the other tiling, moving the editors and
/// the results into it.
fn retile(
	ui: &mut Document,
	_id: u64,
	x: &mut ExecuteView,
	want: &Applied,
	settings: &SqliteSettings,
) {
	let old = (x.split.root, x.eds, x.res.root, x.res.msg_root);
	let frame = x.parts(ui).frame;
	let split = mount_split(
		ui,
		frame,
		if want.tiling { Axis::Row } else { Axis::Column },
		f32::from(settings.editor_split) / 1000.0,
		0.5,
		(80.0, 96.0),
		tr!("sqlite.execute.resize_the_editor_and_the_results").into_owned(),
		true,
	);
	let lower = mount_split(
		ui,
		split.second,
		Axis::Column,
		f32::from(settings.results_split) / 1000.0,
		0.72,
		(64.0, 44.0),
		tr!("sqlite.execute.resize_the_results_and_the_messages").into_owned(),
		false,
	);
	ui.append(split.first, old.1);
	ui.append(lower.first, old.2);
	ui.append(lower.second, old.3);
	ui.remove(old.0);
	x.split = split;
	x.lower = lower;
}

/// Takes the area's job results (statements, result pages) and its SQL
/// tabs' file documents (loads, saves, changes on disk) for block `id`;
/// whether any landed.
pub fn poll(app: &mut Tern, id: u64) -> bool {
	// Pages first: a run waiting for its statement's first page goes on in
	// the same poll.
	let mut landed = results::poll(app, id);
	landed |= run::poll(app, id);
	landed |= tabs::poll(app, id);
	landed
}

/// Every frame: the editors' code views (highlighting, blink, wrap) of
/// every shown Execute area; whether frames are still needed.
pub fn tick(app: &mut Tern, visible: &[u64], window: bool) -> bool {
	let now = app.ui.now;
	let shown: Vec<u64> = app
		.stage
		.registered_views::<crate::view::sqlite::SqliteView>()
		.filter(|v| {
			visible.contains(&v.id)
				&& app
					.session
					.pane(v.id)
					.and_then(crate::session::Pane::sqlite)
					.is_some_and(|b| b.area == crate::session::sqlite::Area::Execute)
		})
		.map(|v| v.id)
		.collect();
	let Tern { ui, stage, .. } = app;
	let mut frames = false;
	for id in shown {
		let Some(view) = stage.registered_mut::<crate::view::sqlite::SqliteView>(id) else {
			continue;
		};
		let x = &mut view.execute;
		let current = x.current;
		if let Some(tab) = x.tabs.get_mut(current) {
			frames |= tab.code.tick(ui, now, window);
		}
	}
	let ids: Vec<u64> = app
		.stage
		.registered_views::<crate::view::sqlite::SqliteView>()
		.filter(|v| visible.contains(&v.id))
		.map(|v| v.id)
		.collect();
	for id in ids {
		frames |= log::tick(app, id, window);
	}
	frames
}

/// Whether `chord` can run in `view` now (never while focus is in the
/// right sheet, whose own chords share keys).
pub fn applies(app: &Tern, view: &SqliteView, chord: Chord) -> bool {
	if view.in_sheet(&app.ui) {
		return false;
	}
	let x = &view.execute;
	let open = view.is_open();
	let running = x.running.is_some();
	let has_rows = x.tab().is_some_and(|t| t.results.borrow().has_rows());
	let editor = editor_focused(app, view);
	match chord {
		Chord::Execute | Chord::ExecuteLine => open && !running,
		Chord::Stop => running,
		Chord::NewTab
		| Chord::OpenFile
		| Chord::Tiling
		| Chord::FocusEditor
		| Chord::FocusResults => open,
		Chord::SaveFile
		| Chord::SaveFileAs
		| Chord::CloseTab
		| Chord::RenameTab
		| Chord::DuplicateTab => open && x.tab().is_some(),
		Chord::NextTab | Chord::PreviousTab => open && x.tabs.len() > 1,
		Chord::Complete => editor && app.session.settings.sqlite.completion,
		Chord::ZoomIn | Chord::ZoomOut | Chord::ZoomReset => editor,
		Chord::CopyHeaders | Chord::CopySql => results::focused(app, view) && has_rows,
		// A query exports through its SQL, `… RETURNING` rows as captured.
		Chord::ExportCsv | Chord::ExportJson => has_rows,
		Chord::SaveView => {
			view.writable()
				&& x
					.tab()
					.is_some_and(|t| t.results.borrow().query().is_some())
		},
	}
}

/// Runs `chord` in block `id`.
pub fn chord(app: &mut Tern, id: u64, chord: Chord) {
	match chord {
		Chord::Execute => run::execute(app, id, Scope::All),
		Chord::ExecuteLine => run::execute(app, id, Scope::Line),
		Chord::Stop => run::stop(app, id),
		Chord::NewTab => tabs::new_tab(app, id, None, String::new()),
		Chord::OpenFile => tabs::open_dialog(app, id),
		Chord::SaveFile => tabs::save(app, id, None, false),
		Chord::SaveFileAs => tabs::save(app, id, None, true),
		Chord::CloseTab => tabs::ask_close(app, id, None),
		Chord::RenameTab => tabs::start_rename(app, id, None),
		Chord::DuplicateTab => tabs::duplicate(app, id, None),
		Chord::NextTab => tabs::cycle(app, id, 1),
		Chord::PreviousTab => tabs::cycle(app, id, -1),
		Chord::FocusEditor => focus_editor(app, id),
		Chord::FocusResults => results::focus(app, id),
		Chord::Complete => tabs::complete(app, id, true),
		Chord::ZoomIn => zoom(app, id, 1),
		Chord::ZoomOut => zoom(app, id, -1),
		Chord::ZoomReset => zoom(app, id, 0),
		Chord::CopyHeaders => {
			results::copy(app, id, results::CopyMode::Headers);
		},
		Chord::CopySql => {
			results::copy(app, id, results::CopyMode::Sql);
		},
		Chord::ExportCsv => results::export(app, id, false),
		Chord::ExportJson => results::export(app, id, true),
		Chord::SaveView => results::ask_view_name(app, id),
		Chord::Tiling => {
			let s = &mut app.session.settings.sqlite;
			s.horizontal_tiling = !s.horizontal_tiling;
			app.session.save_settings();
			app.render();
		},
	}
}

/// Zooms block `id`'s editors a step in (`1`), out (`-1`) or back (`0`).
fn zoom(app: &mut Tern, id: u64, by: i16) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		let x = &mut view.execute;
		x.zoom = if by == 0 {
			0
		} else {
			(x.zoom + by).clamp(-6, 24)
		};
	}
	app.render();
}

/// Whether keyboard focus is in one of `view`'s SQL editors.
pub fn editor_focused(app: &Tern, view: &SqliteView) -> bool {
	app.ui
		.focused()
		.is_some_and(|f| f == view.execute.eds || app.ui.ancestors(f).any(|a| a == view.execute.eds))
}

/// Whether keyboard focus is in an SQL editor of the focused block, the
/// SQL Log's among them (the editor chords apply there).
pub fn any_editor_focused(app: &Tern) -> bool {
	super::focused(app)
		.and_then(|id| app.stage.registered::<crate::view::sqlite::SqliteView>(id))
		.is_some_and(|v| editor_focused(app, v) || log::editor_focused(app, v))
}

/// Gives block `id`'s current SQL editor keyboard focus.
pub fn focus_editor(app: &mut Tern, id: u64) {
	let Tern { ui, stage, .. } = app;
	if let Some(tab) = stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.tab_mut())
	{
		tab.code.focus(ui);
	}
}

/// Copies the area's selection: the results' selected cells; whether it
/// did (the editor copies its own text).
pub fn copy(app: &mut Tern, id: u64) -> bool {
	let in_results = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| results::focused(app, v));
	in_results && results::copy(app, id, results::CopyMode::Plain)
}

/// The shown editor's find bar while it is open.
pub fn find_bar(app: &Tern, view: &SqliteView) -> Option<stencil_ui::NodeId> {
	view.execute.tab()?.code.view(&app.ui)?.find_bar()
}

/// ⌘F in the area: the editor's find bar; whether it took the key.
pub fn find(app: &mut Tern, id: u64) -> bool {
	let Tern { ui, stage, .. } = app;
	let Some(tab) = stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.tab_mut())
	else {
		return false;
	};
	tab.code
		.with(ui, |ui, cv, doc| cv.open_find(ui, doc, stencil_code::find::Mode::Find, false))
		.is_some()
}

/// Reads the active SQL tab without serializing the area's other editors.
pub(super) fn read(view: &SqliteView, caps: &super::super::read::Caps) -> serde_json::Value {
	use serde_json::json;
	let Some(tab) = view.execute.tab() else {
		return serde_json::Value::Null;
	};
	let doc = tab.doc.borrow();
	let end = if caps.lines >= doc.text.len_lines() {
		doc.text.len()
	} else {
		doc.text.line_to_byte(caps.lines)
	};
	let char_end: usize = doc
		.text
		.chars_at(0)
		.take(caps.chars.min(doc.text.byte_to_char(end)))
		.map(char::len_utf8)
		.sum();
	let sql = doc.text.text(0..end.min(char_end));
	let mut value = json!({
		"sql": sql, "sql_more": doc.text.len_lines().saturating_sub(caps.lines),
		"sql_chars_clipped": char_end < end,
	});
	drop(doc);
	match &*tab.results.borrow() {
		results::Results::None => {},
		results::Results::Query { model, .. } => {
			if let serde_json::Value::Object(fields) = super::read_query(model, caps) {
				for (key, field) in fields {
					value[&key] = field;
				}
			}
		},
		results::Results::Rows(rows) => {
			let from = caps
				.from
				.unwrap_or(1)
				.saturating_sub(1)
				.min(rows.rows.len());
			let mut chars_clipped = 0;
			let cells: Vec<_> = rows
				.rows
				.iter()
				.skip(from)
				.take(caps.rows)
				.map(|row| {
					let (cells, clipped) = super::read_row(row, 0, caps);
					chars_clipped += clipped;
					cells
				})
				.collect();
			value["chars_clipped"] = json!(chars_clipped);
			value["columns"] = json!(
				rows
					.columns
					.iter()
					.map(|s| super::super::read::prefix(s, caps.chars))
					.collect::<Vec<_>>()
			);
			value["first"] = json!(from + 1);
			value["more"] = json!(rows.rows.len().saturating_sub(from + cells.len()));
			value["rows"] = json!(cells);
		},
	}
	if tab.message.error {
		value["error"] = json!(super::super::read::prefix(&tab.message.text, caps.chars));
	}
	value
}

/// The area's `state`: tabs, the running state, the last message, the
/// results, diagnostics, completion and the log.
pub fn state(view: &SqliteView, doc: &stencil_ui::Document) -> serde_json::Value {
	let x = &view.execute;
	let tabs: Vec<serde_json::Value> = x
		.tabs
		.iter()
		.map(|t| {
			let code_doc = t.doc.borrow();
			let view = t.code.view(doc);
			serde_json::json!({
				"key": t.key,
				"title": t.title,
				"file": t.file,
				"modified": t.modified,
				"text": code_doc.text.to_string(),
				"caret": view.map_or(0, |cv| cv.selections().primary().head),
				"read_only": code_doc.read_only(),
				"message": t.message.text,
				"error": t.message.error,
				"results": t.results.borrow().state(),
				"diagnostics": view.map_or_else(Vec::new, |cv| {
					cv.diagnostics()
						.iter()
						.map(|d| serde_json::json!({
							"from": d.range.start, "to": d.range.end, "message": d.message,
						}))
						.collect::<Vec<_>>()
				}),
				"note": view.and_then(|cv| cv.diagnostic_note()),
			})
		})
		.collect();
	let completion = x.completion.as_ref().map(|c| {
		serde_json::json!({
			"prefix": c.word.prefix,
			"qualifier": c.word.qualifier,
			"selected": c.chosen(doc).map(|h| h.label.clone()),
			"items": c.hits.iter().take(20).map(|h| serde_json::json!({ "label": h.label, "kind": h.kind.code() })).collect::<Vec<_>>(),
			"count": c.hits.len(),
		})
	});
	serde_json::json!({
		"tabs": tabs,
		"current": x.current,
		"running": x.running.as_ref().map(run::Running::state),
		"zoom": x.zoom,
		"completion": completion,
		"log": log::state(view),
	})
}

/// Keys inside the editors while the completion list is open: ↑ ↓ move,
/// ⏎ ⇥ insert, Esc closes (the editor keeps them through
/// [`stencil_code::CodePolicy::keeps`]).
fn editor_keys_at(doc: &mut Document, eds: NodeId, id: u64, ev: &mut Event) {
	if !doc.state::<CompletionOpen>(eds).is_some_and(|c| c.0) {
		return;
	}
	let Some(key) = ev.key else {
		return;
	};
	if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
		return;
	}
	match key {
		Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::Enter | Key::Tab | Key::Escape => {},
		_ => return,
	}
	ev.prevent();
	ev.stop();
	crate::view::defer(doc, move |app| match key {
		Key::Up => complete::step(app, id, -1),
		Key::Down => complete::step(app, id, 1),
		Key::PageUp => complete::step(app, id, -8),
		Key::PageDown => complete::step(app, id, 8),
		Key::Enter | Key::Tab => complete::accept(app, id, None),
		Key::Escape => complete::close(app, id),
		_ => {},
	});
}

/// The user tried to type into SQL tab `slot` while it is read-only
/// (statements run in it); the SQL Log is read-only for good.
fn refused(app: &mut Tern, block: u64, _slot: u32) {
	if app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(block)
		.is_some_and(|v| v.execute.running.is_some())
	{
		let stop = stop_title(app, block);
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Info,
			&tr!("sqlite.execute.the_editor_is_read_only_while_statements"),
			&stop,
		);
	}
}

/// The editor's text size keys and pinch in SQL tab `slot`: the area's
/// zoom (DB4S's editor zoom), not Tern's font size.
fn set_font_size(app: &mut Tern, block: u64, px: u16) {
	let base = i32::from(super::code_font_px(app.session.settings.sqlite.editor_font_size.max(6)));
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(block)
	{
		view.execute.zoom = i16::try_from(i32::from(px) - base)
			.unwrap_or(0)
			.clamp(-6, 24);
	}
	app.render();
}

/// The SQL editor's context menu: undo and redo, the text commands,
/// comment, find and replace and zoom, then execution (Stop while it
/// runs). What doesn't apply now (no selection, read-only) is left out.
fn menu(app: &mut Tern, block: u64, slot: u32, x: f32, y: f32, at: &MenuContext) {
	let MenuContext::Text { selection, read_only, .. } = *at else {
		return;
	};
	let Some(view) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(block)
	else {
		return;
	};
	let Some(code) = view.execute.index(slot).map(|i| view.execute.tabs[i].code) else {
		return;
	};
	let item = |label: &str, keys: &str, cmd: stencil_ui::EditCommand| {
		stencil_kit::MenuItem::new(label)
			.sub(menus::spelled(keys))
			.on_click(move |doc: &mut Document| code.command(doc, cmd))
	};
	let chord_item = |label: &str, c: CodeChord| {
		stencil_kit::MenuItem::new(label)
			.sub(menus::action(&keymap::Action::Code(c)))
			.on_click(move |doc: &mut Document| code.run_chord(doc, c))
	};
	let area = |key: Chord| {
		let caps = super::shortcut_caps(app, block, SqliteChord::Execute(key));
		stencil_kit::MenuItem::new(key.label())
			.sub(menus::chord(&caps))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| chord(app, block, key))
			})
	};
	let running = view.execute.running.is_some();
	let edit = !read_only;
	let cut = selection && edit;
	let groups = [
		vec![
			edit.then(|| chord_item(&tr!("sqlite.execute.undo"), CodeChord::Undo)),
			edit.then(|| chord_item(&tr!("sqlite.execute.redo"), CodeChord::Redo)),
		],
		vec![
			cut.then(|| item(&tr!("sqlite.execute.cut"), "cmd+x", stencil_ui::EditCommand::Cut)),
			selection
				.then(|| item(&tr!("sqlite.execute.copy"), "cmd+c", stencil_ui::EditCommand::Copy)),
			edit.then(|| {
				stencil_kit::MenuItem::new(tr!("sqlite.execute.paste"))
					.sub(menus::spelled("cmd+v"))
					.on_click(move |doc: &mut Document| {
						crate::view::defer(doc, move |app| {
							focus_editor(app, block);
							app.input.paste = Some(super::super::Paste::Text);
						});
					})
			}),
			cut.then(|| {
				item(
					&tr!("sqlite.execute.delete"),
					"backspace",
					stencil_ui::EditCommand::DeleteBackward,
				)
			}),
			Some(item(&tr!("sqlite.execute.select_all"), "cmd+a", stencil_ui::EditCommand::SelectAll)),
		],
		vec![
			edit.then(|| chord_item(&tr!("sqlite.execute.toggle_comment"), CodeChord::Comment)),
			Some(chord_item(&tr!("sqlite.execute.find"), CodeChord::Find(false))),
			edit.then(|| chord_item(&tr!("sqlite.execute.find_and_replace"), CodeChord::Find(true))),
			Some(stencil_kit::MenuItem::submenu(tr!("sqlite.execute.zoom"), vec![
				area(Chord::ZoomIn),
				area(Chord::ZoomOut),
				area(Chord::ZoomReset),
			])),
		],
		vec![
			(!running).then(|| area(Chord::Execute)),
			(!running).then(|| area(Chord::ExecuteLine)),
			running.then(|| area(Chord::Stop)),
		],
	];
	let mut items = Vec::new();
	for group in groups {
		let mut rows = group.into_iter().flatten().peekable();
		if rows.peek().is_none() {
			continue;
		}
		if !items.is_empty() {
			items.push(stencil_kit::MenuItem::separator());
		}
		items.extend(rows);
	}
	super::super::menus::open_at(app, x, y, items);
}

pub(super) fn more_menu_at(app: &mut Tern, id: u64, anchor: NodeId) {
	app.session.focus(id);
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let ready = |k: Chord| applies(app, view, k);
	let row = |k: Chord, icon: Option<tern_icons::Icon>| {
		let mut item = stencil_kit::MenuItem::new(k.label())
			.sub(chord_sub(k))
			.disabled(!ready(k))
			.on_click(move |doc: &mut Document| crate::view::defer(doc, move |app| chord(app, id, k)));
		if let Some(icon) = icon {
			item = item.lead(icon);
		}
		item
	};
	let tiling = app.session.settings.sqlite.horizontal_tiling;
	let saves =
		vec![row(Chord::ExportCsv, None), row(Chord::ExportJson, None), row(Chord::SaveView, None)];
	let items = vec![
		row(Chord::NewTab, Some(tern_icons::Icon::Plus)),
		row(Chord::OpenFile, Some(tern_icons::Icon::Open)),
		row(Chord::SaveFile, Some(tern_icons::Icon::Save)),
		row(Chord::SaveFileAs, None),
		stencil_kit::MenuItem::separator(),
		row(Chord::RenameTab, None),
		row(Chord::DuplicateTab, None),
		row(Chord::CloseTab, None),
		stencil_kit::MenuItem::separator(),
		stencil_kit::MenuItem::submenu(tr!("sqlite.execute.save_results"), saves),
		stencil_kit::MenuItem::separator(),
		stencil_kit::MenuItem::new(Chord::Tiling.label())
			.checked(tiling)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| chord(app, id, Chord::Tiling));
			}),
		stencil_kit::MenuItem::submenu(tr!("sqlite.execute.zoom"), vec![
			row(Chord::ZoomIn, None),
			row(Chord::ZoomOut, None),
			row(Chord::ZoomReset, None),
		]),
	];
	super::super::menus::toggle_below(app, anchor, items);
}

/// A native dialog an Execute area opened.
pub enum Asked {
	/// Close tab `key` with unsaved changes: Save / Discard / Cancel.
	CloseUnsaved(u32),
	/// Close tab `key` while its statements run: Close / Cancel.
	CloseRunning(u32),
	/// Run `scope` while other statements run: stop them first?
	Replace(Scope),
	/// A statement would commit: allow it?
	Commit,
	/// Tab `key`'s file changed on disk: reload?
	Reload(u32),
	/// Closing the database: save tab `key`'s changed file?
	GuardFile(u32),
	/// Closing the database: save the tabs without a file in the project?
	GuardBuffers,
	/// Closing the database: stop the running statements?
	GuardRunning,
}

/// Answers a native dialog the area of block `id` opened.
fn answer(app: &mut Tern, id: u64, asked: Asked, result: DialogResult) {
	match (asked, result) {
		(Asked::CloseUnsaved(key), DialogResult::Message { button, .. }) => {
			tabs::answer_unsaved(app, id, key, button);
		},
		(Asked::CloseRunning(key), DialogResult::Message { button: 0, .. }) => {
			run::stop(app, id);
			tabs::close_after_stop(app, id, key);
		},
		(Asked::Replace(scope), DialogResult::Message { button: 0, .. }) => {
			run::replace(app, id, scope);
		},
		(Asked::Commit, DialogResult::Message { button, .. }) => {
			run::commit_answer(app, id, button == 0);
		},
		(Asked::Commit, _) => run::commit_answer(app, id, false),
		(Asked::Reload(key), DialogResult::Message { button, .. }) => {
			tabs::reload_answer(app, id, key, button);
		},
		(Asked::GuardFile(key), DialogResult::Message { button, .. }) => {
			close::answer_file(app, id, key, button);
		},
		(Asked::GuardBuffers, DialogResult::Message { button, .. }) => {
			close::answer_buffers(app, id, button);
		},
		(Asked::GuardRunning, DialogResult::Message { button, .. }) => {
			close::answer_running(app, id, button);
		},
		(Asked::GuardFile(_) | Asked::GuardBuffers | Asked::GuardRunning, _) => {
			close::cancel(app, id);
		},
		_ => {},
	}
}

/// Asks the native `message` for block `id`'s area; its answer comes back
/// through [`answer`] as `asked`.
fn ask(app: &mut Tern, id: u64, question: impl Into<Question>, asked: Asked) {
	super::message_box_then(app, question, move |app, result| answer(app, id, asked, result));
}
