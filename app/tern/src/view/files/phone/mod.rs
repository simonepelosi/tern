//! Files on the phone (`html.tn-phone`; `.fb` in `styles/files.css`): a page
//! you go to, opened where you already are, one folder per page.
//!
//! On the phone the desktop's tree pane never shows. Files is a page over the
//! focused pane ([`open_here`], the drawer's Files row): it opens at the
//! pane's directory with the folders above it already stacked, so Back walks
//! up to the root and then back to the tab ([`phone_crumbs`] and
//! [`phone_pop`], the one back rule of [`crate::view::phone_nav`]: the edge
//! swipe pops, holding Back lists the stack). It covers the shell's top bar
//! with its own:
//!
//! ```text
//! section#tn-files.fb[aria-label=Files]          (in #panel)
//!   header.fb-nav    ‹ Back (labelled) · title (its menu) · ⋯ (the folder's)
//!   div.fb-loc       host chip and path at the root, else crumbs
//!   div.fb-strip     branch pill (Branches) · All | Changed   (in a checkout)
//!   div.fb-chips     search scopes                          (searching)
//!   div.fb-body      the scroller: div.rows (the folder, virtual) or
//!                    div.fb-list (Changed, results, Branches)
//!   div.fb-bar       search pill · + (or Commit N files…, the select bar,
//!                    the search field and Cancel, the refs filter)
//! ```
//!
//! Rows are 56px ([`rows`]): the name, one fact under it (`+18 −6`,
//! items, `5 changed`, `ignored`), a status letter chip; the file open in the
//! tab wears the selection. Swipes and the long press are in [`gesture`], the
//! menus, sheets and file operations in [`acts`], the Changed scope in
//! [`changed`], the Branches page in [`branches`], search in [`search`].

mod acts;
mod branches;
mod changed;
mod gesture;
mod rows;
mod search;

use std::{
	borrow::Cow,
	fmt::Write as _,
	path::{Path, PathBuf},
};

use stencil_files::{
	model::{Load, NodeIx},
	proto::{Prio, rel_of},
};
use stencil_git::repos::{Opening, Place};
use stencil_hash::HashMap;
use stencil_kit::{Segmented, SegmentedAction};
use stencil_ui::{Document, EventKind, Key, NodeId, PointerButton, RetainedComponent, Tag, ui};
use tern_icons::Icon;

type SegmentedBar = Segmented<()>;

use super::Tern;
use crate::{
	filetree::{self, RootKey},
	session::{file::FileRef, hosts},
	view::{phone, phone_nav::Crumb, tabbar},
};

/// A row's height (px): `--tp-row-lg`.
const ROW: f32 = 56.0;
/// Folders on a page whose listings are asked for ahead of a tap.
const PREFETCH: usize = 32;

/// Which files the page lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
	/// The folder's entries.
	#[default]
	All,
	/// Its changed files, grouped by state.
	Changed,
}

/// How the folder's entries sort.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
	/// Folders first, then by name (the tree's order).
	#[default]
	Name,
	/// Folders first, then by extension.
	Kind,
	/// Changed entries first, then by name.
	Changes,
}

/// What lies over the folder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Over {
	/// Nothing: the folder.
	#[default]
	Folder,
	/// The Branches page, or one remote's branches over it.
	Branches(Option<String>),
}

/// The page's state and refs (a field of [`super::TreeView`]).
#[derive(Default)]
pub struct Page {
	/// Shows.
	open:               bool,
	/// The pane it covers.
	pane:               u64,
	/// Where it should open, once the root it lies under is known: the
	/// folder, or a file (its folder, its row marked).
	want:               Option<(hosts::HostId, PathBuf)>,
	/// The root the folder is in.
	key:                Option<RootKey>,
	/// The folder shown, relative to the root (empty: the root).
	dir:                Vec<u8>,
	/// What lies over it.
	over:               Over,
	/// All or Changed.
	scope:              Scope,
	/// The entries' order.
	sort:               Sort,
	/// Each folder's scroll offset, kept as it was left.
	scrolls:            HashMap<Vec<u8>, f32>,
	/// The row to flash once it shows (the folder a pop came back from).
	flash:              Option<Vec<u8>>,
	/// A file opened onto (`reveal`): its row wears the selection.
	mark:               Option<Vec<u8>>,
	/// A file just created: it opens once its row lists.
	pub(super) fresh:   Option<Vec<u8>>,
	/// The New sheet's draft while it is open (cleared as the sheet closes).
	draft:              Option<acts::Draft>,
	/// The folder's entries as last listed.
	list:               Vec<rows::Entry>,
	/// A press, swipe or open swipe.
	pub(super) gesture: gesture::State,
	/// Searching.
	search:             Option<search::Search>,
	/// Select mode: the picked entries (relative to the root), in order.
	picked:             Option<Vec<Vec<u8>>>,
	/// The row being renamed.
	rename:             Option<acts::Rename>,
	/// The open lift (long-press preview and menu).
	lift:               Option<acts::Lift>,
	/// The move or destination picker sheet.
	picker:             Option<acts::Picker>,
	/// The Branches page's filter.
	refs_q:             String,
	/// Mounted `<PhonePage>` root (`section#tn-files`).
	pub(super) root:    NodeId,
}

/// Actions emitted by [`PhonePage`] and its children/timers up to [`Tern`].
#[derive(Clone)]
pub(super) enum PhoneAction {
	Back,
	BackHold(NodeId),
	SelectAll,
	TitleMenu(NodeId),
	FolderMenu(NodeId),
	Done,
	OpenBranches,
	SetScope(Scope),
	PopCrumbs(usize),
	PickChip(search::SearchChipKind),
	StageGroup { place: Place, staged: bool, paths: Vec<String> },
	SearchStart,
	SearchInput(String),
	SearchEnter,
	SearchCancel,
	RefsInput(String),
	NewBranch,
	CommitChanged,
	PlusMenu(NodeId),
	PickAct(acts::PickAct),
	Rename(stencil_kit::InlineEditAction),
	OpenFreshFile(Vec<u8>),
	Rows,
	FlashRow(Vec<u8>),
	Trash { host: hosts::HostId, paths: Vec<PathBuf>, rows: Vec<NodeId> },
	Escape,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LocProps {
	Empty,
	Root { host: Option<String>, path: String },
	Crumbs { long: bool, items: Vec<(String, Option<usize>)> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ListMode {
	Hidden,
	Changed(changed::ChangedView),
	Search(search::SearchView),
	Branches(branches::BranchesView),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BarMode {
	Hidden,
	Select { count: usize },
	Search { query: String },
	Branches { query: String },
	Folder { here: String, staged: Option<usize> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PhoneProps {
	open:          bool,
	back:          String,
	title:         String,
	folder:        bool,
	selecting:     bool,
	renaming:      Option<bool>,
	searching:     bool,
	in_repo:       bool,
	branch_name:   String,
	branch_ab:     String,
	changed_count: usize,
	scope:         Scope,
	loc:           LocProps,
	chips:         Vec<search::SearchChip>,
	show_folder:   bool,
	list:          ListMode,
	bar:           BarMode,
}

#[derive(Default)]
struct PhonePageState {
	loc:          NodeId,
	body:         NodeId,
	items:        NodeId,
	bar:          NodeId,
	search_input: NodeId,
}

struct PhonePage;

impl RetainedComponent for PhonePage {
	type Action = std::convert::Infallible;
	type Props<'a> = PhoneProps;
	type State = PhonePageState;

	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> =
		Some(("tn-files", &super::FILES));

	fn mount(doc: &mut Document, parent: NodeId, props: PhoneProps) -> (NodeId, PhonePageState) {
		let root = doc.create(Tag::Section);
		doc.append(parent, root);
		let mut state = PhonePageState::default();
		Self::patch(doc, root, &mut state, props);
		(root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut PhonePageState, props: PhoneProps) {
		let show_folder = props.show_folder;
		state.search_input = NodeId::default();
		let changed_label = if props.changed_count > 0 {
			stencil_i18n::tr!(
				"files_carly.files_phone_mod.changed_changed",
				changed = stencil_i18n::Arg::display(&props.changed_count)
			)
		} else {
			stencil_i18n::tr!("files_carly.files_phone_mod.changed").into_owned()
		};
		let seg = SegmentedBar::default()
			.option("all", stencil_i18n::tr!("files_carly.files_phone_mod.all"))
			.option("changed", changed_label)
			.value(if props.scope == Scope::Changed {
				"changed"
			} else {
				"all"
			});
		ui!(patch doc, root =>
			<section id="tn-files" class="fb"
				aria-label={stencil_i18n::tr!("files_carly.files_phone_mod.files")}
				hidden={(!props.open).then_some(true)}
				on:keydown={|doc, ev| {
					if ev.key == Some(Key::Escape) {
						ev.prevent();
						doc.emit(ev.current, PhoneAction::Escape);
					}
				}}>
				<header class="fb-nav">
					<span class="fb-lead">
						<button class="fb-back tp-press tp-btn" type="button"
							hidden={props.selecting.then_some(true)}
							aria-label={stencil_i18n::tr!(
								"files_carly.files_phone_mod.back_to_back",
								back = stencil_i18n::Arg::display(&props.back)
							)}
							title={stencil_i18n::tr!(
								"files_carly.files_phone_mod.back_to_back_hold_for_every_level",
								back = stencil_i18n::Arg::display(&props.back)
							)}
							on:click={PhoneAction::Back}
							on:pointerdown={|doc, ev| {
								if ev.button == PointerButton::Secondary {
									ev.prevent();
									ev.stop();
									doc.emit(ev.current, PhoneAction::BackHold(ev.current));
								}
							}}>
							<i:back/><span class="fb-to">{props.back.as_str()}</span>
						</button>
						<button class="fb-tb tp-press tp-btn" type="button"
							hidden={(!props.selecting).then_some(true)}
							on:click={PhoneAction::SelectAll}>
							{stencil_i18n::tr!("files_carly.files_phone_mod.select_all")}
						</button>
					</span>
					<button class="fb-title tp-press tp-btn"
						class:static={!props.folder || props.selecting}
						type="button" aria-haspopup="menu"
						aria-label={stencil_i18n::tr!(
							"files_carly.files_phone_mod.title_view_options",
							title = stencil_i18n::Arg::display(&props.title)
						)}
						on:click={|doc, ev| doc.emit(ev.current, PhoneAction::TitleMenu(ev.current))}>
						<span class="fb-tt">{props.title.as_str()}</span>
						<span class="fb-tc" hidden={(!props.folder || props.selecting).then_some(true)}
							aria-hidden="true"><i:chev/></span>
					</button>
					<span class="fb-trail">
						<button class="fb-ib tp-press tp-btn" type="button"
							hidden={(!props.folder || props.selecting || props.renaming.is_some()).then_some(true)}
							aria-label={stencil_i18n::tr!("files_carly.files_phone_mod.folder_actions")}
							title={stencil_i18n::tr!("files_carly.files_phone_mod.folder_actions")}
							aria-haspopup="menu"
							on:click={|doc, ev| doc.emit(ev.current, PhoneAction::FolderMenu(ev.current))}>
							<i:more/>
						</button>
						<button class="fb-tb pri tp-press tp-btn"
							class:off={props.renaming == Some(false)}
							type="button"
							hidden={(!props.selecting && props.renaming.is_none()).then_some(true)}
							aria-disabled={(props.renaming == Some(false)).then_some("true")}
							on:click={PhoneAction::Done}>
							{stencil_i18n::tr!("files_carly.files_phone_mod.done")}
						</button>
					</span>
				</header>
				<div ref={&mut state.loc} class="fb-loc"
					class:crumbs={matches!(props.loc, LocProps::Crumbs { .. })}
					class:long={matches!(props.loc, LocProps::Crumbs { long: true, .. })}>
					match &props.loc {
						LocProps::Empty => {},
						LocProps::Root { host, path } => {
							if let Some(name) = host {
								<span class="fb-host">{name.as_str()}</span>
							}
							<span class="fb-path">
								<span>
									if !split_path(path).0.is_empty() {
										<span class="dim">{split_path(path).0}</span>
									}
									if !split_path(path).1.is_empty() {
										<span class="leaf">{split_path(path).1}</span>
									}
								</span>
							</span>
						},
						LocProps::Crumbs { items, .. } => {
							<span class="fb-crumbs">
								for (i, (name, up)) in items.iter().enumerate(), key = i {
									<span class="fb-c-part">
										if i > 0 {
											<span class="fb-sep" aria-hidden="true">"/"</span>
										}
										if let Some(n) = up {
											<button class="fb-c tp-press" type="button"
												aria-label={stencil_i18n::tr!("files_carly.files_phone_mod.up_to_name", name = stencil_i18n::Arg::display(name))}
												on:click={PhoneAction::PopCrumbs(*n)}>{name.as_str()}</button>
										} else {
											<span class="fb-c cur" aria-current="page">{name.as_str()}</span>
										}
									</span>
								}
							</span>
						},
					}
				</div>
				<div class="fb-strip"
					hidden={(!(props.in_repo && props.folder) || props.searching).then_some(true)}>
					<button class="fb-bpill tp-press tp-btn" type="button"
						aria-label={stencil_i18n::tr!(
							"files_carly.files_phone_mod.branch_name_branches",
							name = stencil_i18n::Arg::display(&props.branch_name)
						)}
						on:click={PhoneAction::OpenBranches}>
						<i:branch/>
						<span class="fb-br">{props.branch_name.as_str()}</span>
						<span class="fb-ab" hidden={props.branch_ab.is_empty().then_some(true)}>
							{props.branch_ab.as_str()}
						</span>
						<span class="fb-bc" aria-hidden="true"><i:chev-r/></span>
					</button>
					<SegmentedBar class:mode-seg={true} class:fb-seg={true} props={seg}
						on:action={|doc, node, act: &SegmentedAction| {
							let SegmentedAction::Select(value) = act;
							let scope = if value == "changed" {
								Scope::Changed
							} else {
								Scope::All
							};
							doc.emit(node, PhoneAction::SetScope(scope));
							true
						}}/>
				</div>
				<div class="fb-chips" role="radiogroup" data-preserve-focus=""
					aria-label={stencil_i18n::tr!("files_carly.files_phone_mod.search_in")}
					hidden={(!props.searching).then_some(true)}>
					for chip in &props.chips, key = chip.kind as u8 {
						<button class="fb-chip tp-press tp-btn" class:on={chip.on}
							type="button" role="radio"
							aria-checked={if chip.on { "true" } else { "false" }}
							on:click={PhoneAction::PickChip(chip.kind)}>
							{chip.label.as_str()}
						</button>
					}
				</div>
				<div ref={&mut state.body} class="fb-body">
					<div ref={&mut state.items} class="rows fb-rows" role="list"
						style="position:relative;flex:none;width:100%"
						aria-label={stencil_i18n::tr!("files_carly.files_phone_mod.files")}
						hidden={(!show_folder).then_some(true)}/>
					<div class="fb-list" hidden={show_folder.then_some(true)}>
						match &props.list {
							ListMode::Hidden => {},
							ListMode::Changed(changed::ChangedView::Calm(text)) => {
								<div class="fb-calm">{text.as_str()}</div>
							},
							ListMode::Changed(changed::ChangedView::Groups { place, groups }) => {
								for group in groups, key = group.title.clone() {
									<div class="fb-sect-wrap">
										<div class="fb-sect">
											<span class="fb-sect-t">{group.title.as_str()}</span>
											<span class="fb-sect-n">{group.rows.len().to_string()}</span>
											if let Some((label, staged, paths)) = &group.action {
												<button class="fb-sect-a tp-press" type="button"
													on:click={PhoneAction::StageGroup {
														place:  place.clone(),
														staged: *staged,
														paths:  paths.clone(),
													}}>{label.as_str()}</button>
											}
										</div>
										<div class="fb-grp" role="list" aria-label={group.title.as_str()}>
											for row in &group.rows, key = row.target.clone() {
												<rows::PhoneListRow props={row}/>
											}
										</div>
									</div>
								}
								<p class="fb-hint">{stencil_i18n::tr!("files_carly.files_phone_changed.tap_a_file_for_its_diff_hold_it_for_stage_discard_open")}</p>
							},
							ListMode::Search(search::SearchView::Hint(text)) => {
								<p class="fb-hint">{text.as_str()}</p>
							},
							ListMode::Search(search::SearchView::Results { title, count, rows }) => {
								<div class="fb-sect-wrap">
									<div class="fb-sect">
										<span class="fb-sect-t">{title.as_str()}</span>
										<span class="fb-sect-n">{count.to_string()}</span>
									</div>
									<div class="fb-grp" role="list"
										aria-label={stencil_i18n::tr!("files_carly.files_phone_search.results")}>
										for row in rows, key = row.target.clone() {
											<rows::PhoneListRow props={row}/>
										}
									</div>
								</div>
							},
							ListMode::Branches(v) => {
								for sect in &v.sections, key = sect.title.clone() {
									<div class="fb-sect-wrap">
										<div class="fb-sect">
											<span class="fb-sect-t">{sect.title.as_str()}</span>
											<span class="fb-sect-n">{sect.rows.len().to_string()}</span>
										</div>
										<div class="fb-grp" role="list" aria-label={sect.title.as_str()}>
											for row in &sect.rows, key = row.target.clone() {
												<rows::PhoneListRow props={row}/>
											}
										</div>
									</div>
								}
								if !v.tags.is_empty() {
									<div class="fb-sect-wrap">
										<div class="fb-sect">
											<span class="fb-sect-t">{stencil_i18n::tr!("files_carly.files_phone_branches.tags")}</span>
											<span class="fb-sect-n">{v.tags.len().to_string()}</span>
										</div>
										<div class="fb-tags" role="list"
											aria-label={stencil_i18n::tr!("files_carly.files_phone_branches.tags")}>
											for (k, tag) in v.tags.iter().enumerate(), key = tag.clone() {
												<branches::PhoneTag props={branches::TagChipProps { name: tag.clone(), new: k == 0 }}/>
											}
										</div>
									</div>
								}
								if !v.stashes.is_empty() {
									<div class="fb-sect-wrap">
										<div class="fb-sect">
											<span class="fb-sect-t">{stencil_i18n::tr!("files_carly.files_phone_branches.stashes")}</span>
											<span class="fb-sect-n">{v.stashes.len().to_string()}</span>
										</div>
										<div class="fb-grp" role="list"
											aria-label={stencil_i18n::tr!("files_carly.files_phone_branches.stashes")}>
											for row in &v.stashes, key = row.target.clone() {
												<rows::PhoneListRow props={row}/>
											}
										</div>
									</div>
								}
								if let Some(hint) = &v.hint {
									<p class="fb-hint">{hint.as_str()}</p>
								}
							},
						}
					</div>
				</div>
				<div ref={&mut state.bar} class="fb-bar"
					class:sel={matches!(props.bar, BarMode::Select { .. })}
					class:find={matches!(props.bar, BarMode::Search { .. })}
					class:refs={matches!(props.bar, BarMode::Branches { .. })}
					hidden={matches!(props.bar, BarMode::Hidden).then_some(true)}>
					match &props.bar {
						BarMode::Hidden => {},
						BarMode::Select { count } => {
							<div class="fb-selbar" role="toolbar"
								aria-label={stencil_i18n::tr!("files_carly.files_phone_acts.selection")}>
								for (idx, (label, icon, act)) in select_acts().into_iter().enumerate(), key = idx {
									<button class="fb-sa tp-press tp-btn"
										class:bad={matches!(act, acts::PickAct::Delete)}
										type="button"
										disabled={(*count == 0).then_some(true)}
										on:click={PhoneAction::PickAct(act)}>
										<span class="fb-sa-i" aria-hidden="true">
											<Icon props={icon}/>
										</span>
										<span class="fb-sa-l">{label}</span>
									</button>
								}
							</div>
						},
						BarMode::Search { query } => {
							<label class="fb-spill field">
								<i:search/>
								<input ref={&mut state.search_input} class="fb-sin" type="search"
									value:sync={query.as_str()}
									placeholder={stencil_i18n::tr!("files_carly.files_phone_search.search")}
									aria-label={stencil_i18n::tr!("files_carly.files_phone_search.search_files")}
									spellcheck="false" autocapitalize="off" enterkeyhint="open"
									on:input={|doc, ev| {
										let q = doc.input_value(ev.current).to_owned();
										doc.emit(ev.current, PhoneAction::SearchInput(q));
									}}
									on:keydown={|doc, ev| {
										if ev.key == Some(Key::Enter) {
											ev.prevent();
											doc.emit(ev.current, PhoneAction::SearchEnter);
										}
									}}/>
							</label>
							<button class="fb-cancel tp-press tp-btn" type="button"
								on:click={PhoneAction::SearchCancel}>
								{stencil_i18n::tr!("files_carly.files_phone_search.cancel")}
							</button>
						},
						BarMode::Branches { query } => {
							<label class="fb-spill field">
								<i:search/>
								<input class="fb-sin" type="search"
									value:sync={query.as_str()}
									placeholder={stencil_i18n::tr!("files_carly.files_phone_branches.filter_refs")}
									aria-label={stencil_i18n::tr!("files_carly.files_phone_branches.filter_refs")}
									spellcheck="false" autocapitalize="off"
									on:input={|doc, ev| {
										let q = doc.input_value(ev.current).to_owned();
										doc.emit(ev.current, PhoneAction::RefsInput(q));
									}}/>
							</label>
							<button class="fb-fab tp-press tp-btn" type="button"
								aria-label={stencil_i18n::tr!("files_carly.files_phone_branches.new_branch")}
								title={stencil_i18n::tr!("files_carly.files_phone_branches.new_branch")}
								on:click={PhoneAction::NewBranch}>
								<i:plus/>
							</button>
						},
						BarMode::Folder { here, staged } => {
							<button class="fb-spill tp-press" type="button"
								aria-label={stencil_i18n::tr!(
									"files_carly.files_phone_acts.search_here",
									here = stencil_i18n::Arg::display(here)
								)}
								on:click={PhoneAction::SearchStart}>
								<i:search/>
								<span class="fb-sq">{stencil_i18n::tr!(
									"files_carly.files_phone_acts.search_here",
									here = stencil_i18n::Arg::display(here)
								)}</span>
							</button>
							if let Some(n) = staged {
								<button class="fb-fab pri tp-press tp-btn"
									class:off={*n == 0}
									type="button"
									aria-disabled={(*n == 0).then_some("true")}
									on:click={PhoneAction::CommitChanged}>
									if *n > 0 {
										{format!("Commit {}…", rows::count(*n, "file", "files"))}
									} else {
										{stencil_i18n::tr!("files_carly.files_phone_acts.stage_to_commit")}
									}
								</button>
							} else {
								<button class="fb-fab tp-press tp-btn" type="button"
									aria-label={stencil_i18n::tr!("files_carly.files_phone_acts.new")}
									title={stencil_i18n::tr!("files_carly.files_phone_acts.new_file_folder_or_paste")}
									aria-haspopup="menu"
									on:click={|doc, ev| doc.emit(ev.current, PhoneAction::PlusMenu(ev.current))}>
									<i:plus/>
								</button>
							}
						},
					}
				</div>
			</section>
		);
	}
}

fn select_acts() -> [(Cow<'static, str>, Icon, acts::PickAct); 5] {
	[
		(
			stencil_i18n::tr!("files_carly.files_phone_acts.insert"),
			Icon::PathInsert,
			acts::PickAct::Insert,
		),
		(
			stencil_i18n::tr!("files_carly.files_phone_acts.copy_paths"),
			Icon::Copy,
			acts::PickAct::CopyPaths,
		),
		(
			stencil_i18n::tr!("files_carly.files_phone_acts.share_2"),
			Icon::Share,
			acts::PickAct::Share,
		),
		(
			stencil_i18n::tr!("files_carly.files_phone_acts.move_2"),
			Icon::FolderGo,
			acts::PickAct::Move,
		),
		(
			stencil_i18n::tr!("files_carly.files_phone_acts.delete"),
			Icon::Trash,
			acts::PickAct::Delete,
		),
	]
}

fn split_path(path: &str) -> (&str, &str) {
	if path.is_empty() {
		("", "")
	} else {
		match path.rfind('/') {
			Some(i) if i + 1 < path.len() => path.split_at(i + 1),
			_ => ("", path),
		}
	}
}

fn page_state(app: &Tern) -> Option<&PhonePageState> {
	let root = app.tree.phone.root;
	(root != NodeId::default())
		.then(|| app.ui.component_state::<PhonePage>(root))
		.flatten()
}

pub(super) fn body_node(app: &Tern) -> NodeId {
	page_state(app).map_or_default(|s| s.body)
}

pub(super) fn loc_node(app: &Tern) -> NodeId {
	page_state(app).map_or_default(|s| s.loc)
}

pub(super) fn items_node(app: &Tern) -> NodeId {
	page_state(app).map_or_default(|s| s.items)
}

pub(super) fn bar_node(app: &Tern) -> NodeId {
	page_state(app).map_or_default(|s| s.bar)
}

pub(super) fn search_input_node(app: &Tern) -> NodeId {
	page_state(app).map_or_default(|s| s.search_input)
}

/// Whether the page shows.
pub const fn is_open(app: &Tern) -> bool {
	app.tree.phone.open
}

/// Whether the page covers pane `pane`.
pub const fn covers(app: &Tern, pane: u64) -> bool {
	app.tree.phone.open && app.tree.phone.pane == pane
}

/// The drawer's Files row says where Files opens: `studio:/work/stencil`
/// and the git part (`●5 ↑5`); `None` with nothing to follow.
pub fn drawer_meta(app: &Tern) -> Option<String> {
	let (host, dir, _) = filetree::wanted(&app.session)?;
	let root = app
		.session
		.files
		.root()
		.filter(|r| r.key.host == host && dir.starts_with(&r.key.path));
	let path = root.map_or(dir.as_path(), |r| r.key.path.as_path());
	let name = app.session.host(host).map_or_default(|h| h.name.clone());
	let mut text = if name.is_empty() {
		tilde(path)
	} else {
		format!("{name}:{}", tilde(path))
	};
	if let Some(s) = root.and_then(|r| r.summary.as_ref()) {
		let changed = s.modified + s.staged + s.untracked + s.conflicted;
		if changed > 0 {
			let _ = write!(text, " ●{changed}");
		}
		if s.ahead > 0 {
			let _ = write!(text, " ↑{}", s.ahead);
		}
		if s.behind > 0 {
			let _ = write!(text, " ↓{}", s.behind);
		}
	}
	Some(text)
}

/// `path` as the location line spells it.
fn tilde(path: &Path) -> String {
	#[cfg(unix)]
	if crate::daemon::demo::home().is_some_and(|home| path.starts_with(home)) {
		return crate::session::display_path(path);
	}
	path.to_string_lossy().replace('\\', "/")
}

/// Opens the page at the focused pane's directory (the drawer's Files row,
/// the palette's Files); the desktop's pane toggles instead.
pub fn open_here(app: &mut Tern) {
	let Some(pane) = app.session.focused() else {
		return;
	};
	let host = hosts::host_of(pane.id);
	let at = match pane.file() {
		Some(f) => (f.file.host, f.file.path.clone()),
		None => (host, pane.dir.path.clone()),
	};
	open_at(app, at.0, &at.1);
}

/// Opens the page at `path` on `host`: a folder, or a file's folder with
/// its row marked.
pub fn open_at(app: &mut Tern, host: hosts::HostId, path: &Path) {
	if !phone::on(app) {
		super::open_dir(app, &FileRef { host, path: path.to_path_buf() });
		return;
	}
	let Some(pane) = app.session.focus_id() else {
		return;
	};
	super::super::menus::close(app);
	let p = &mut app.tree.phone;
	let fresh = !p.open;
	p.open = true;
	p.pane = pane;
	p.want = Some((host, path.to_path_buf()));
	p.over = Over::Folder;
	p.scope = Scope::All;
	p.mark = None;
	p.search = None;
	p.picked = None;
	if fresh {
		p.scrolls.clear();
	}
	filetree::set_shown(&mut app.session, true);
	app.render();
	if fresh {
		let root = app.tree.phone.root;
		push_in(app, root);
	}
}

/// Shows `file`: the page at its folder, its row marked (files-open's Show
/// in Files).
pub fn reveal(app: &mut Tern, file: &FileRef) {
	open_at(app, file.host, &file.path);
}

/// What brings the files page back at a folder with its scroll.
pub type BackTo = Box<dyn FnOnce(&mut Tern)>;

/// Where a file opened from the page goes back to: the folder's name, and
/// what brings the page back at that folder with its scroll (files-open's
/// page Back).
pub fn back_to(app: &Tern) -> (String, BackTo) {
	let p = &app.tree.phone;
	let label = title(app);
	let back = p
		.key
		.as_ref()
		.map(|key| (key.host, stencil_files::proto::join(&key.path, &p.dir)));
	let scroll = app.ui.node(body_node(app)).scroll[1];
	let dir = p.dir.clone();
	(
		label,
		Box::new(move |app: &mut Tern| {
			if let Some((host, path)) = back {
				open_at(app, host, &path);
				app.tree.phone.scrolls.insert(dir, scroll);
				let body = body_node(app);
				app.ui.set_scroll(body, 0.0, scroll);
			}
		}),
	)
}

/// Closes the page: the pane shows as it was left.
pub fn close(app: &mut Tern) {
	if shut(app) {
		app.render();
	}
}

/// Closes the page without rendering (a sync finding it gone); whether it
/// was open.
fn shut(app: &mut Tern) -> bool {
	if !app.tree.phone.open {
		return false;
	}
	acts::dismiss(app);
	let p = &mut app.tree.phone;
	p.open = false;
	p.want = None;
	p.over = Over::Folder;
	p.picked = None;
	if p.search.take().is_some() {
		filetree::set_filter(&mut app.session, "");
	}
	gesture::reset(app);
	let html = app.ui.root();
	app.ui.remove_class(html, "fb-on");
	let root = app.tree.phone.root;
	if root != NodeId::default() {
		app.ui.set_attr(root, "hidden", true);
	}
	true
}

/// The levels above the page (root first): the tab, then the root's
/// folder and every folder down to the shown one's parent, then the folder
/// under Branches and Branches under a remote's list.
pub fn phone_crumbs(app: &Tern, _pane: u64) -> Vec<Crumb> {
	let p = &app.tree.phone;
	let mut crumbs = vec![Crumb {
		label: tabbar::active_title(app)
			.unwrap_or_else(|| stencil_i18n::tr!("files_carly.files_phone_mod.tab").into_owned()),
	}];
	let parts = parts(&p.dir);
	let root = root_name(app);
	let folders = std::iter::once(root).chain(parts.iter().map(|s| (*s).to_owned()));
	let mut names: Vec<String> = folders.collect();
	// The shown folder is not above itself, unless something lies over it.
	if p.over == Over::Folder {
		names.pop();
	}
	crumbs.extend(names.into_iter().map(|label| Crumb { label }));
	if matches!(p.over, Over::Branches(Some(_))) {
		crumbs.push(Crumb {
			label: stencil_i18n::tr!("files_carly.files_phone_mod.branches").into_owned(),
		});
	}
	crumbs
}

/// Goes up `levels` of [`phone_crumbs`]: a remote's list, Branches, the
/// folders, then out to the tab.
pub fn phone_pop(app: &mut Tern, _pane: u64, levels: usize) {
	let mut left = levels;
	acts::dismiss(app);
	gesture::reset(app);
	end_modes(app);
	let p = &mut app.tree.phone;
	if left > 0 && matches!(p.over, Over::Branches(Some(_))) {
		p.over = Over::Branches(None);
		left -= 1;
	}
	if left > 0 && p.over != Over::Folder {
		p.over = Over::Folder;
		left -= 1;
	}
	while left > 0 && !p.dir.is_empty() {
		let from = std::mem::take(&mut p.dir);
		let up = parent(&from).to_vec();
		p.flash = Some(from);
		p.dir = up;
		left -= 1;
	}
	if left > 0 {
		close(app);
		return;
	}
	restore_scroll(app);
	app.render();
}

/// Drops search, selection and rename (a navigation leaves them).
fn end_modes(app: &mut Tern) {
	let p = &mut app.tree.phone;
	p.picked = None;
	p.rename = None;
	if p.search.take().is_some() {
		filetree::set_filter(&mut app.session, "");
	}
}

/// Opens folder `rel` (relative to the root): its page pushes in from the
/// right.
pub(super) fn push(app: &mut Tern, rel: Vec<u8>) {
	keep_scroll(app);
	end_modes(app);
	gesture::reset(app);
	let p = &mut app.tree.phone;
	p.dir = rel;
	p.over = Over::Folder;
	p.flash = None;
	restore_scroll(app);
	app.render();
	let body = body_node(app);
	push_in(app, body);
	let loc = loc_node(app);
	push_in(app, loc);
}

/// Pushes `over` (Branches) over the folder.
pub(super) fn push_over(app: &mut Tern, over: Over) {
	keep_scroll(app);
	end_modes(app);
	gesture::reset(app);
	app.tree.phone.over = over;
	let body = body_node(app);
	app.ui.set_scroll(body, 0.0, 0.0);
	app.render();
	push_in(app, body);
}

/// Plays a push's arrival on `node` (`fbPushIn`, `files.css`).
fn push_in(app: &mut Tern, node: NodeId) {
	if node == NodeId::default() {
		return;
	}
	app.ui.remove_class(node, "fb-in");
	app.ui.after_layout(node, move |doc| {
		if doc.contains(node) {
			doc.add_class(node, "fb-in");
		}
	});
}

/// Keeps the shown folder's scroll offset.
fn keep_scroll(app: &mut Tern) {
	let p = &app.tree.phone;
	if p.over != Over::Folder || p.scope != Scope::All {
		return;
	}
	let at = app.ui.node(body_node(app)).scroll[1];
	let dir = p.dir.clone();
	app.tree.phone.scrolls.insert(dir, at);
}

/// Puts back the shown folder's scroll offset (the top for a new one).
fn restore_scroll(app: &mut Tern) {
	let p = &app.tree.phone;
	let at = p.scrolls.get(&p.dir).copied().unwrap_or_default();
	let body = body_node(app);
	app.ui.set_scroll(body, 0.0, at);
}

/// `rel`'s parent (empty at the root's children).
fn parent(rel: &[u8]) -> &[u8] {
	rel.iter()
		.rposition(|&c| c == b'/')
		.map_or(&rel[..0], |i| &rel[..i])
}

/// `rel`'s parts.
fn parts(rel: &[u8]) -> Vec<&str> {
	std::str::from_utf8(rel)
		.unwrap_or_default()
		.split('/')
		.filter(|s| !s.is_empty())
		.collect()
}

/// `rel`'s last part, or the root's name.
fn leaf(app: &Tern, rel: &[u8]) -> String {
	parts(rel)
		.last()
		.map_or_else(|| root_name(app), |s| (*s).to_owned())
}

/// The root's folder name.
fn root_name(app: &Tern) -> String {
	app.session
		.files
		.root()
		.and_then(|r| r.key.path.file_name())
		.map_or_else(
			|| stencil_i18n::tr!("files_carly.files_phone_mod.files").into_owned(),
			|n| n.to_string_lossy().into_owned(),
		)
}

/// The title: the folder's name, Branches, a remote, or the selection's
/// count.
fn title(app: &Tern) -> String {
	let p = &app.tree.phone;
	if let Some(picked) = &p.picked {
		return match picked.len() {
			0 => stencil_i18n::tr!("files_carly.files_phone_mod.select_items").into_owned(),
			n => stencil_i18n::tr!("files_carly.files_phone_mod.n_selected", n = n),
		};
	}
	match &p.over {
		Over::Branches(None) => {
			stencil_i18n::tr!("files_carly.files_phone_mod.branches").into_owned()
		},
		Over::Branches(Some(remote)) => remote.clone(),
		Over::Folder => leaf(app, &p.dir),
	}
}

/// The shown root's absolute path of `rel`.
fn abs(app: &Tern, rel: &[u8]) -> Option<(hosts::HostId, PathBuf)> {
	let root = app.session.files.root()?;
	Some((root.key.host, root.abs(rel)))
}

/// The phone's selected files for the web client's Download command.
#[cfg(wasm)]
pub(super) fn download_selection(app: &Tern) -> Option<(&filetree::Root, &[Vec<u8>])> {
	let root = app.session.files.root()?;
	let picked = app.tree.phone.picked.as_deref()?;
	(!picked.is_empty() && picked.iter().all(|rel| is_downloadable(root, rel)))
		.then_some((root, picked))
}

#[cfg(wasm)]
fn is_downloadable(root: &filetree::Root, rel: &[u8]) -> bool {
	root
		.tree
		.resolve(rel)
		.is_some_and(|node| super::ops::web_downloadable(root.tree.kind(node)))
}

/// The repository the page follows ([`crate::view::git::focused_root`]),
/// opened (its root and session) once read.
fn repo(app: &mut Tern) -> Option<Place> {
	let dir = crate::view::git::focused_root(app)?;
	match app.session.repos.open(&dir) {
		Opening::Open(root) => Some(root),
		Opening::Finding | Opening::Failed(_) => None,
	}
}

/// The repository's root as a prefix of root-relative paths: what a
/// root-relative path needs in front to be repository-relative (`None` when
/// the files root isn't inside it).
fn repo_prefix(app: &Tern, repo: &Place) -> Option<String> {
	let root = app.session.files.root()?;
	if root.key.host != repo.host {
		return None;
	}
	let inner = root.key.path.strip_prefix(&repo.root).ok()?;
	let mut s = inner.to_string_lossy().replace('\\', "/");
	if !s.is_empty() {
		s.push('/');
	}
	Some(s)
}

/// Brings the page up to date (from [`super::sync`] on the phone).
pub fn sync(app: &mut Tern) {
	let _span = tracing::trace_span!("files_phone_sync").entered();
	if app.tree.phone.root == NodeId::default() {
		if !app.tree.phone.open {
			return;
		}
		mount(app);
	}
	if app.tree.phone.open
		&& (!phone::on(app) || app.session.focus_id() != Some(app.tree.phone.pane))
	{
		// Another pane took the screen (the drawer, a file opened) or the
		// window grew out of the phone: the page goes with the pane it
		// covered.
		shut(app);
		return;
	}
	let open = app.tree.phone.open;
	let html = app.ui.root();
	app.ui.toggle_class(html, "fb-on", open);
	let root = app.tree.phone.root;
	if !open {
		app.ui.set_attr(root, "hidden", true);
		gesture::reset(app);
		return;
	}
	filetree::set_shown(&mut app.session, true);
	filetree::follow(&mut app.session);
	land(app);
	walk(app);
	let repo = repo(app);
	rows::sync(app, repo.as_ref());
	let props = phone_props(app, repo.as_ref());
	app.ui.patch_component::<PhonePage>(root, props);
	acts::sync(app);
}

/// Settles where the page opens once the root it lies under is known, and
/// follows a new root (the pane went elsewhere).
fn land(app: &mut Tern) {
	let Some(key) = app.session.files.root().map(|r| r.key.clone()) else {
		return;
	};
	let p = &mut app.tree.phone;
	let moved = p.key.as_ref() != Some(&key);
	if !moved && p.want.is_none() {
		return;
	}
	let want = p.want.take();
	p.key = Some(key.clone());
	let Some((host, path)) = want else {
		// Another root: its top.
		p.dir.clear();
		p.scrolls.clear();
		return;
	};
	let Some(rel) = (host == key.host)
		.then(|| rel_of(&key.path, &path))
		.flatten()
	else {
		// Not under this root (yet: it may still be resolving).
		if moved {
			p.want = Some((host, path));
		}
		return;
	};
	p.dir = rel;
	// A file: its folder, the row marked, once listed ([`walk`]).
	p.mark = None;
	walk(app);
}

/// Lists the folders down to the shown one as their parents list; a file
/// in their place shows its folder with its row marked, a name that isn't
/// there its nearest folder.
fn walk(app: &mut Tern) {
	let Some(root) = app.session.files.root() else {
		return;
	};
	let tree = &root.tree;
	let p = &mut app.tree.phone;
	while tree.excludes_path(&p.dir) {
		p.dir.truncate(parent(&p.dir).len());
		p.mark = None;
		p.picked = None;
	}
	if let Some(picked) = &mut p.picked {
		picked.retain(|rel| !tree.excludes_path(rel));
	}
	let dir = p.dir.clone();
	let (node, exact) = tree.nearest(&dir);
	if node == NodeIx::NONE {
		return;
	}
	let load = tree.load(node);
	let is_dir = tree.kind(node).is_dir();
	if exact && !is_dir {
		// A file: its folder, its row marked.
		let up = parent(&dir).to_vec();
		let p = &mut app.tree.phone;
		p.mark = Some(dir);
		p.dir = up;
		return;
	}
	match load {
		Load::Unloaded => app.session.files.list(node, Prio::Reveal),
		Load::Loaded if !exact => {
			// The folder isn't there: its nearest folder.
			let rel = tree.rel(node);
			app.tree.phone.dir = rel;
		},
		_ => {},
	}
}

/// Asks for the listings of the page's folders ahead of a tap.
fn prefetch(app: &mut Tern) {
	let nodes: Vec<NodeIx> = {
		let Some(root) = app.session.files.root() else {
			return;
		};
		app.tree
			.phone
			.list
			.iter()
			.filter(|e| e.dir && !e.ignored && root.tree.is_live(e.node))
			.filter(|e| root.tree.load(e.node) == Load::Unloaded)
			.take(PREFETCH)
			.map(|e| e.node)
			.collect()
	};
	for node in nodes {
		app.session.files.list(node, Prio::Prefetch);
	}
}

/// Mounts the page into `#panel` (hidden until it shows).
fn mount(app: &mut Tern) {
	let panel = app.regions.panel;
	let props = phone_props(app, None);
	let root = app.ui.mount_component::<PhonePage>(panel, props);
	let (loc, body, items) = app
		.ui
		.component_state::<PhonePage>(root)
		.map(|s| (s.loc, s.body, s.items))
		.expect("mounted Files page");
	app.ui
		.set_uniform_items_css(items, stencil_ui::ItemSelection::Widget, 0, ROW);
	app.ui.on_item_demand(items, |doc, items| {
		if doc.items_pending(items) {
			doc.emit(items, PhoneAction::Rows);
		}
	});
	app.tree.phone.root = root;
	app.ui.on_action::<PhoneAction>(root, |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| {
			on_phone_action(app, &action);
		});
		true
	});
	let doc = &mut app.ui;
	for node in [body, loc] {
		doc.on_event(node, EventKind::AnimationEnd, move |doc, ev| {
			if ev.animation.as_deref() == Some("fbPushIn") {
				doc.remove_class(ev.target, "fb-in");
			}
		});
	}
	gesture::attach(app, root, body);
}

/// Dispatches [`PhoneAction`]s emitted from [`PhonePage`] and its children.
fn on_phone_action(app: &mut Tern, action: &PhoneAction) -> bool {
	match action {
		PhoneAction::Back => {
			crate::view::phone_nav::back(app);
		},
		PhoneAction::BackHold(node) => crate::view::phone_nav::hold(app, *node),
		PhoneAction::SelectAll => acts::select_all(app),
		PhoneAction::TitleMenu(node) => acts::title_menu(app, *node),
		PhoneAction::FolderMenu(node) => acts::folder_menu(app, *node),
		PhoneAction::Done => acts::done(app),
		PhoneAction::OpenBranches => push_over(app, Over::Branches(None)),
		PhoneAction::SetScope(scope) => set_scope(app, *scope),
		PhoneAction::PopCrumbs(up) => {
			let pane = app.tree.phone.pane;
			crate::view::phone_nav::pop(app, pane, *up);
			app.render();
		},
		PhoneAction::PickChip(kind) => search::pick_chip(app, *kind),
		PhoneAction::StageGroup { place, staged, paths } => {
			changed::stage_group(app, place, *staged, paths.clone());
		},
		PhoneAction::SearchStart => search::start(app),
		PhoneAction::SearchInput(q) => search::set_query(app, q),
		PhoneAction::SearchEnter => search::open_top(app),
		PhoneAction::SearchCancel => search::cancel(app),
		PhoneAction::RefsInput(q) => {
			q.clone_into(&mut app.tree.phone.refs_q);
			app.render();
		},
		PhoneAction::NewBranch => branches::new_branch(app),
		PhoneAction::CommitChanged => changed::commit(app),
		PhoneAction::PlusMenu(node) => acts::plus_menu(app, *node),
		PhoneAction::PickAct(act) => acts::run_pick_act(app, *act),
		PhoneAction::Rename(act) => acts::on_rename_action(app, act),
		PhoneAction::OpenFreshFile(rel) => {
			if is_open(app) {
				acts::open_file(app, rel);
			}
		},
		PhoneAction::Rows => {
			if app.ui.items_pending(items_node(app)) {
				rows::refill(app);
			}
		},
		PhoneAction::FlashRow(rel) => rows::trigger_flash(app, rel),
		PhoneAction::Trash { host, paths, rows } => {
			acts::finish_trash(app, *host, paths.clone(), rows.clone());
		},
		PhoneAction::Escape => escape_pressed(app),
	}
	true
}

/// The page's Escape key: leaves search, selection or rename, else goes up.
fn escape_pressed(app: &mut Tern) {
	let p = &app.tree.phone;
	if p.lift.is_some() || p.rename.is_some() {
		acts::dismiss(app);
	} else if p.search.is_some() {
		search::cancel(app);
	} else if p.picked.is_some() {
		acts::done(app);
	} else {
		crate::view::phone_nav::back(app);
	}
	app.render();
}

/// Switches All | Changed.
fn set_scope(app: &mut Tern, scope: Scope) {
	if app.tree.phone.scope == scope {
		return;
	}
	keep_scroll(app);
	gesture::reset(app);
	crate::view::touch::haptic(app, crate::view::touch::Haptic::Selection);
	let p = &mut app.tree.phone;
	p.scope = scope;
	p.picked = None;
	let body = body_node(app);
	if scope == Scope::All {
		restore_scroll(app);
	} else {
		app.ui.set_scroll(body, 0.0, 0.0);
	}
	app.render();
	let body = body_node(app);
	app.ui.remove_class(body, "fb-fade");
	app.ui.after_layout(body, move |doc| {
		if doc.contains(body) {
			doc.add_class(body, "fb-fade");
		}
	});
}

/// Builds the full [`PhoneProps`] snapshot for [`PhonePage`].
fn phone_props(app: &Tern, repo: Option<&Place>) -> PhoneProps {
	let crumbs = phone_crumbs(app, 0);
	let p = &app.tree.phone;
	let open = p.open;
	let selecting = p.picked.is_some();
	let renaming = p.rename.as_ref().map(acts::Rename::is_ok);
	let folder = p.over == Over::Folder;
	let searching = p.search.is_some();
	let scope = p.scope;
	let back = crumbs.last().map_or_default(|c| c.label.clone());
	let summary = app.session.files.root().and_then(|r| r.summary.clone());
	let in_repo = repo.is_some() || summary.is_some();
	let (branch_name, branch_ab) = if let Some(s) = &summary {
		let name = s.branch.clone().unwrap_or_else(|| {
			s.commit
				.as_deref()
				.map_or_else(|| String::from("HEAD"), |c| c.chars().take(7).collect())
		});
		let mut ab = String::new();
		if s.ahead > 0 {
			let _ = write!(ab, "↑{}", s.ahead);
		}
		if s.behind > 0 {
			if !ab.is_empty() {
				ab.push(' ');
			}
			let _ = write!(ab, "↓{}", s.behind);
		}
		(name, ab)
	} else {
		(String::new(), String::new())
	};
	let (changed_count, staged) = repo.map_or((0, 0), |r| changed::counts(app, r));
	let loc = loc_props(app);
	let chips = if searching {
		search::chips(app)
	} else {
		Vec::new()
	};
	let show_folder = folder && scope == Scope::All && !searching;
	let list = if searching {
		ListMode::Search(search::view(app))
	} else if matches!(p.over, Over::Branches(_)) {
		ListMode::Branches(branches::view(app, repo))
	} else if folder && scope == Scope::Changed {
		ListMode::Changed(changed::view(app, repo))
	} else {
		ListMode::Hidden
	};
	let bar = if searching {
		BarMode::Search { query: search::query(app) }
	} else if renaming.is_some() {
		BarMode::Hidden
	} else if let Some(picked) = &p.picked {
		BarMode::Select { count: picked.len() }
	} else if matches!(p.over, Over::Branches(_)) {
		BarMode::Branches { query: p.refs_q.clone() }
	} else {
		let here = leaf(app, &p.dir);
		BarMode::Folder { here, staged: (scope == Scope::Changed).then_some(staged) }
	};
	PhoneProps {
		open,
		back,
		title: title(app),
		folder,
		selecting,
		renaming,
		searching,
		in_repo,
		branch_name,
		branch_ab,
		changed_count,
		scope,
		loc,
		chips,
		show_folder,
		list,
		bar,
	}
}

/// Builds the location line's props: host + path at the root, else crumbs.
fn loc_props(app: &Tern) -> LocProps {
	let p = &app.tree.phone;
	let Some((host, path)) = app
		.session
		.files
		.root()
		.map(|r| (r.key.host, r.key.path.clone()))
	else {
		return LocProps::Empty;
	};
	let host_name = app
		.session
		.host(host)
		.map(|h| h.name.clone())
		.filter(|n| !n.is_empty());
	let root = root_name(app);
	if p.dir.is_empty() && p.over == Over::Folder {
		return LocProps::Root { host: host_name, path: tilde(&path) };
	}
	let names: Vec<String> = std::iter::once(root)
		.chain(parts(&p.dir).into_iter().map(str::to_owned))
		.collect();
	let deep = names.len();
	let long = names.iter().map(|n| n.chars().count() + 3).sum::<usize>() > 44;
	let items = names
		.into_iter()
		.enumerate()
		.map(|(k, name)| {
			let up = if k + 1 == deep && p.over == Over::Folder {
				None
			} else {
				Some(deep - 1 - k + usize::from(p.over != Over::Folder))
			};
			(name, up)
		})
		.collect();
	LocProps::Crumbs { long, items }
}

/// The page as `state` reports it (scenarios and tests).
pub fn state(app: &Tern) -> serde_json::Value {
	let p = &app.tree.phone;
	serde_json::json!({
		"open": p.open,
		"dir": String::from_utf8_lossy(&p.dir),
		"scope": format!("{:?}", p.scope),
		"over": format!("{:?}", p.over),
		"rows": p.list.iter().map(|e| e.name.clone()).collect::<Vec<_>>(),
		"mark": p.mark.as_ref().map(|m| String::from_utf8_lossy(m).into_owned()),
		"picked": p.picked.as_ref().map(Vec::len),
		"searching": p.search.is_some(),
		"back": phone_crumbs(app, 0).into_iter().map(|c| c.label).collect::<Vec<_>>(),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_folder_goes_up_one_part() {
		assert_eq!(parent(b"crates/tern/src"), b"crates/tern");
		assert_eq!(parent(b"crates"), b"");
		assert_eq!(parent(b""), b"");
		assert_eq!(parts(b"crates/tern"), vec!["crates", "tern"]);
	}
}
