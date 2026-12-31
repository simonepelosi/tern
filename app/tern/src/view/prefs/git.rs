//! The Git page: how git blocks fetch, read history and show diffs, the
//! commit identities, SSH, signing, the external editor, notifications, AI
//! and the git executable ([`GitSettings`], `Settings::git`), then the
//! focused repository's LFS and sparse checkout state, read from
//! it when the page shows.
//!
//! Path rows (keys, the GPG program, the git executable) are text fields
//! with the path picker's drop-down ([`pathpick`]). They and the external
//! editor are this machine's, so they show only where git runs here
//! ([`runs_git_here`]); elsewhere the host's git, SSH agent and gpg run.

#[cfg(desktop)]
use std::rc::Rc;

#[cfg(desktop)]
use stencil_git::notes::Level;
use stencil_git::{
	Encoding, Identity,
	ai::DEFAULT_MODEL,
	model::{LfsOp, PullMode, RepoPrefs},
	ops::Op,
	repos::Opening,
	settings::{
		DateFormat, FileListMode, GitSettings, GraphDensity, InspectorDock, MIN_INITIAL_COMMITS,
		Profile,
	},
};
use stencil_icons::IconHandle;
#[cfg(desktop)]
use stencil_kit::prefs::save_soon;
use stencil_kit::{
	focus::{self, Axis},
	prefs::{self as kit, Steps, actions, save_with, section, segmented, stepper, switch, text},
};
use stencil_ui::{Document, Event, EventKind, Key as KeyName, NodeId, Tag, css::Property as P, ui};
use tern_icons::Icon;

use super::{At, Tern, TernPrefsModel};
use crate::{
	session::hosts::{LOCAL, runs_git_here},
	settings::Settings,
	view::{
		defer,
		git::{Origin, focused_root, menus, pathpick},
	},
};

/// Reads a setting.
type Get<T> = kit::Get<Settings, T>;
/// Writes a setting.
type Set<T> = kit::Set<Settings, T>;

/// What the page's structure depends on besides the page: the focused
/// checkout with its repository's LFS and sparse checkout state (`None`
/// until the repository opens, then `Some(None)` until that is read), and
/// the profiles with the selected one.
pub(super) type Key =
	(Option<(stencil_git::repos::Place, Option<Option<RepoPrefs>>)>, (Vec<Profile>, Option<String>));

/// The page's own state.
#[derive(Default)]
pub struct GitPrefs {
	/// Path pickers across Settings ([`pathpick`] finds them by input).
	pub pickers: Vec<pathpick::Picker>,
}

/// The page's structure key ([`Key`]).
pub(super) fn key(app: &Tern) -> Key {
	let settings = &app.session.settings.git;
	let repo = focused_root(app).map(|dir| {
		let prefs = app.session.repos.holding(&dir).map(|r| r.prefs.clone());
		(dir, prefs)
	});
	(repo, (settings.profiles.clone(), settings.profile.clone()))
}

/// The checkout currently displayed by the visible page (including search,
/// which builds all pages). Recomputed from focus so a hidden page or a
/// previously focused checkout never keeps an unrelated repository alive.
pub fn retained_root(app: &Tern) -> Option<stencil_git::repos::Place> {
	let kit = app.prefs.kit;
	if !kit.is_open(&app.ui)
		|| (kit.page::<super::Page>(&app.ui) != Some(super::Page::Git)
			&& kit.query(&app.ui).is_empty())
	{
		return None;
	}
	focused_root(app)
}

#[cfg(test)]
mod retention_tests {
	use std::{
		path::PathBuf,
		process::Command,
		sync::atomic::{AtomicU64, Ordering},
		thread,
		time::{Duration, Instant},
	};

	use super::*;

	/// `retained_root` once the checkout lookup it starts in the background
	/// has answered, applied as a frame's git poll applies it; `None` when
	/// nothing is retained or no answer comes within five seconds.
	fn settled_root(app: &mut Tern) -> Option<PathBuf> {
		let start = Instant::now();
		loop {
			if let Some(place) = retained_root(app) {
				return Some(place.root);
			}
			if start.elapsed() > Duration::from_secs(5) {
				return None;
			}
			thread::sleep(Duration::from_millis(2));
			crate::view::git::poll(app);
		}
	}

	struct Checkouts(PathBuf);

	impl Checkouts {
		fn new() -> Self {
			static NEXT: AtomicU64 = AtomicU64::new(0);
			let path = std::env::temp_dir().join(format!(
				"stencil-git-prefs-{}-{}",
				std::process::id(),
				NEXT.fetch_add(1, Ordering::Relaxed)
			));
			std::fs::create_dir_all(&path).unwrap();
			Self(path)
		}

		fn add(&self, name: &str) -> PathBuf {
			let path = self.0.join(name);
			std::fs::create_dir_all(&path).unwrap();
			assert!(
				Command::new("git")
					.args(["init", "-q"])
					.current_dir(&path)
					.status()
					.unwrap()
					.success()
			);
			dunce::canonicalize(path).unwrap()
		}
	}

	impl Drop for Checkouts {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	#[test]
	fn preferences_retention_tracks_visible_page_search_and_current_focus() {
		let checkouts = Checkouts::new();
		let a = checkouts.add("a");
		let b = checkouts.add("b");
		let session =
			crate::session::Session::new(crate::settings::Settings::default(), a.clone(), true);
		let mut app = Tern::new(session);
		let pane = app.session.focus_id().unwrap();
		assert_eq!(retained_root(&app), None, "closed preferences retain nothing");
		super::super::open(&mut app, Some(super::super::Page::Git));
		assert_eq!(settled_root(&mut app), Some(a));
		app.session.pane_mut(pane).unwrap().dir.path = b.clone();
		assert_eq!(settled_root(&mut app), Some(b.clone()), "do not pin stale focus");
		super::super::open(&mut app, Some(super::super::Page::General));
		assert_eq!(retained_root(&app), None, "leaving Git releases the checkout");
		kit::set_query(&mut app.ui, app.prefs.kit, "lfs");
		assert_eq!(settled_root(&mut app), Some(b), "search builds the Git controls too");
		kit::set_query(&mut app.ui, app.prefs.kit, "");
		assert_eq!(retained_root(&app), None);
		super::super::open(&mut app, Some(super::super::Page::Git));
		super::super::close(&mut app);
		assert_eq!(retained_root(&app), None);
	}
}

/// The page is about to show: re-reads the focused repository's state.
pub(super) fn showing(app: &mut Tern) {
	if let Some(root) = focused_root(app)
		&& let Some(repo) = app.session.repos.get_mut(&root)
		&& repo.prefs.is_some()
	{
		repo.load_prefs();
	}
}

/// The page's controls are going away: forgets their path pickers.
pub(super) fn clearing(app: &mut Tern) {
	app.prefs.git.pickers.clear();
}

/// `git` without what changes without restructuring the page: the text
/// fields as they are typed, the sizes the git blocks' columns and
/// inspector are dragged to.
pub(super) fn discrete(git: &GitSettings) -> GitSettings {
	let d = GitSettings::default();
	GitSettings {
		default_branch_name: String::new(),
		ssh_private_key: String::new(),
		ssh_public_key: String::new(),
		external_editor: String::new(),
		external_diff_tool: String::new(),
		external_merge_tool: String::new(),
		gpg_program: String::new(),
		gpg_key_id: String::new(),
		git_executable: String::new(),
		date_format_custom: String::new(),
		ai_model: String::new(),
		ai_prompt_commit: String::new(),
		ai_prompt_explain: String::new(),
		ai_prompt_stash: String::new(),
		ref_column_width: d.ref_column_width,
		graph_column_width: d.graph_column_width,
		message_column_width: d.message_column_width,
		author_column_width: d.author_column_width,
		changes_column_width: d.changes_column_width,
		date_column_width: d.date_column_width,
		sha_column_width: d.sha_column_width,
		graph_columns_order: d.graph_columns_order,
		inspector_width: d.inspector_width,
		inspector_height: d.inspector_height,
		..git.clone()
	}
}

/// A `u16` setting as a stepper value.
fn wide(v: u16) -> i64 {
	i64::from(v)
}

/// A stepper value back into a `u16` setting (steppers clamp first).
fn narrow(v: i64) -> u16 {
	u16::try_from(v).unwrap_or(u16::MAX)
}

/// Builds the page's sections.
pub(super) fn build(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	fetching(doc, prefs, model);
	views(doc, prefs, model);
	profiles(doc, prefs, model);
	ssh(doc, prefs, model);
	signing(doc, prefs, model);
	tools(doc, prefs, model);
	ai(doc, prefs, model);
	repository(doc, prefs, model);
}

// ---------------------------------------------------------------- general

/// Fetching, history and new repositories.
fn fetching(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.fetching"));
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.auto_fetch"),
		&stencil_i18n::tr!("prefs.git.fetch_every_remote_of_the_repositories_git"),
		|s| wide(s.git.auto_fetch_minutes),
		|s, v| s.git.auto_fetch_minutes = narrow(v),
		Steps::new(0, 120, 1)
			.unit(stencil_i18n::tr!("prefs.units.min"))
			.zero(stencil_i18n::tr!("prefs.zero.off")),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.prune_on_fetch"),
		&stencil_i18n::tr!("prefs.git.remove_remote_tracking_branches_deleted_on_the"),
		|s| s.git.auto_prune,
		|s, v| s.git.auto_prune = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.fast_forward_the_default_branch"),
		&stencil_i18n::tr!("prefs.git.after_each_auto_fetch_move_the_default"),
		|s| s.git.fast_forward_default,
		|s, v| s.git.fast_forward_default = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.pull_button"),
		&stencil_i18n::tr!("prefs.git.how_the_git_block_toolbar_s_pull"),
		&[
			(PullMode::FetchAll, &stencil_i18n::tr!("prefs.git.fetch_only")),
			(PullMode::FastForward, &stencil_i18n::tr!("prefs.git.fast_forward")),
			(PullMode::FastForwardOnly, &stencil_i18n::tr!("prefs.git.ff_only")),
			(PullMode::Merge, &stencil_i18n::tr!("prefs.git.merge")),
			(PullMode::Rebase, &stencil_i18n::tr!("prefs.git.rebase")),
		],
		|s| s.git.pull_mode,
		|s, v| s.git.pull_mode = v,
	);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.working_tree"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.auto_stash"),
		&stencil_i18n::tr!("prefs.git.auto_stash_hint"),
		|s| s.git.auto_stash,
		|s, v| s.git.auto_stash = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.auto_stash_on_rebase"),
		&stencil_i18n::tr!("prefs.git.auto_stash_on_rebase_hint"),
		|s| s.git.auto_stash_on_rebase,
		|s, v| s.git.auto_stash_on_rebase = v,
	);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.history"));
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.commits_loaded_first"),
		&stencil_i18n::tr!("prefs.git.history_depth_read_when_a_repository_opens"),
		|s| i64::try_from(s.git.initial_commits).unwrap_or(i64::MAX),
		|s, v| s.git.initial_commits = usize::try_from(v).unwrap_or(MIN_INITIAL_COMMITS),
		Steps::new(i64::try_from(MIN_INITIAL_COMMITS).unwrap_or(200), 50_000, 100)
			.unit(stencil_i18n::tr!("prefs.units.commits")),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.load_more_while_scrolling"),
		&stencil_i18n::tr!("prefs.git.read_older_history_as_you_near_the"),
		|s| s.git.lazy_load_commits,
		|s, v| s.git.lazy_load_commits = v,
	);
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.default_branch"),
		&stencil_i18n::tr!("prefs.git.the_first_branch_of_repositories_you_create"),
		"main",
		|s| s.git.default_branch_name.clone(),
		|s, v| s.git.default_branch_name = v,
	);
}

/// Graph columns, diffs, encoding and panel sizes.
fn views(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	use stencil_git::graph::GraphColumn;

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.graph_columns"));
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.graph_density"),
		&stencil_i18n::tr!("prefs.git.graph_density_desc"),
		&[
			(GraphDensity::Rich, &stencil_i18n::tr!("prefs.git.graph_density_rich")),
			(GraphDensity::Compact, &stencil_i18n::tr!("prefs.git.graph_density_compact")),
		],
		|s| s.git.graph_density,
		|s, v| s.git.graph_density = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("git.graph.branch_tag"),
		&stencil_i18n::tr!("git.graph.branch_tag_desc"),
		|s| s.git.column_visible(GraphColumn::Ref),
		|s, v| s.git.set_column_visible(GraphColumn::Ref, v),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("git.graph.graph"),
		&stencil_i18n::tr!("git.graph.graph_desc"),
		|s| s.git.column_visible(GraphColumn::Graph),
		|s, v| s.git.set_column_visible(GraphColumn::Graph, v),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("git.graph.commit_message"),
		&stencil_i18n::tr!("git.graph.commit_message_desc"),
		|s| s.git.column_visible(GraphColumn::Message),
		|s, v| s.git.set_column_visible(GraphColumn::Message, v),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.author"),
		&stencil_i18n::tr!("prefs.git.avatar_and_name_of_each_commit_s"),
		|s| s.git.column_visible(GraphColumn::Author),
		|s, v| s.git.set_column_visible(GraphColumn::Author, v),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.author_avatar_only"),
		&stencil_i18n::tr!("prefs.git.author_avatar_only_desc"),
		|s| s.git.author_avatar_only,
		|s, v| {
			s.git.author_avatar_only = v;
			if !v && s.git.author_column_width <= 36.0 {
				s.git.author_column_width = GitSettings::default().author_column_width;
			}
		},
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("git.graph.changes"),
		&stencil_i18n::tr!("git.graph.changes_desc"),
		|s| s.git.column_visible(GraphColumn::Changes),
		|s, v| s.git.set_column_visible(GraphColumn::Changes, v),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.date"),
		&stencil_i18n::tr!("prefs.git.when_each_commit_was_made"),
		|s| s.git.column_visible(GraphColumn::Datetime),
		|s, v| s.git.set_column_visible(GraphColumn::Datetime, v),
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.date_format"),
		&stencil_i18n::tr!("prefs.git.how_commit_dates_display_in_the_graph"),
		&[
			(DateFormat::Relative, &stencil_i18n::tr!("prefs.git.date_format_relative")),
			(DateFormat::Short, &stencil_i18n::tr!("prefs.git.date_format_short")),
			(DateFormat::Iso, &stencil_i18n::tr!("prefs.git.date_format_iso")),
			(DateFormat::Custom, &stencil_i18n::tr!("prefs.git.date_format_custom")),
		],
		|s| s.git.date_format,
		|s, v| s.git.date_format = v,
	);
	if model.settings.git.date_format == DateFormat::Custom {
		text(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.git.custom_date_format"),
			&stencil_i18n::tr!("prefs.git.custom_date_format_hint"),
			"YYYY-MM-DD HH:mm",
			|s| s.git.date_format_custom.clone(),
			|s, v| s.git.date_format_custom = v,
		);
	}
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.sha"),
		&stencil_i18n::tr!("prefs.git.the_abbreviated_commit_id"),
		|s| s.git.column_visible(GraphColumn::Sha),
		|s, v| s.git.set_column_visible(GraphColumn::Sha, v),
	);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.diffs"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.side_by_side"),
		&stencil_i18n::tr!("prefs.git.old_and_new_in_two_columns_else"),
		|s| s.git.diff_split,
		|s, v| s.git.diff_split = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.open_as_whole_file"),
		&stencil_i18n::tr!("prefs.git.show_the_full_file_instead_of_the"),
		|s| s.git.diff_file_view,
		|s, v| s.git.diff_file_view = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.file_list_mode"),
		&stencil_i18n::tr!("prefs.git.file_list_mode_hint"),
		&[
			(FileListMode::Path, &stencil_i18n::tr!("git.changes_files.path")),
			(FileListMode::FullPath, &stencil_i18n::tr!("git.changes_files.full_path")),
			(FileListMode::Tree, &stencil_i18n::tr!("git.changes_files.tree")),
		],
		|s| s.git.file_list_mode(),
		|s, v| s.git.set_file_list_mode(v),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.sort_by_name"),
		&stencil_i18n::tr!("prefs.git.sort_by_name_hint"),
		|s| s.git.file_sort_by_name,
		|s, v| s.git.file_sort_by_name = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.detail_panel_dock"),
		&stencil_i18n::tr!("prefs.git.detail_panel_dock_hint"),
		&[
			(InspectorDock::Right, &stencil_i18n::tr!("prefs.git.dock_right")),
			(InspectorDock::Bottom, &stencil_i18n::tr!("prefs.git.dock_bottom")),
		],
		|s| s.git.inspector_dock,
		|s, v| s.git.inspector_dock = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.toolbar_labels"),
		&stencil_i18n::tr!("prefs.git.toolbar_labels_hint"),
		|s| s.git.show_toolbar_labels,
		|s, v| s.git.show_toolbar_labels = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.text_encoding"),
		&stencil_i18n::tr!("prefs.git.how_blob_bytes_decode_to_text_in"),
		&[
			(Encoding::Utf8, &stencil_i18n::tr!("prefs.git.utf_8")),
			(Encoding::Latin1, &stencil_i18n::tr!("prefs.git.latin_1_iso_8859_1")),
			(Encoding::Windows1252, &stencil_i18n::tr!("prefs.git.windows_1252")),
			(Encoding::Utf16Le, &stencil_i18n::tr!("prefs.git.utf_16_le")),
			(Encoding::Utf16Be, &stencil_i18n::tr!("prefs.git.utf_16_be")),
		],
		|s| s.git.encoding,
		|s, v| s.git.encoding = v,
	);
	let ctl = actions(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!("prefs.git.panel_sizes"),
		&stencil_i18n::tr!("prefs.git.the_graph_s_column_widths_and_the"),
	);
	let btn = doc.create(Tag::Button);
	doc.append(ctl, btn);
	ui!(patch doc, btn =>
		<button class="btn sm" on:click={move |doc: &mut Document, _| {
			super::with_model(doc, prefs, |m| {
				let d = GitSettings::default();
				let s = &mut m.settings.git;
				s.reset_column_order_and_widths();
				s.author_avatar_only = d.author_avatar_only;
				s.inspector_width = d.inspector_width;
				s.inspector_height = d.inspector_height;
			});
			save_with::<TernPrefsModel>(doc, prefs, At::Client);
		}}><i:rewind/>{stencil_i18n::tr!("prefs.git.reset_sizes")}</button>
	);
}

// --------------------------------------------------------------- profiles

/// Profiles: the identity radio list and the add form.
fn profiles(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.commit_identity"));
	let settings = &model.settings.git;
	let (list, picked) = (settings.profiles.clone(), settings.profile.clone());
	let group = doc.create(Tag::Div);
	doc.append(sec, group);
	ui!(patch doc, group => <div class="gp-profiles" role="radiogroup"/>);
	let list_slot = kit::EditableList::in_slot(group);
	let first = doc.create(Tag::Button);
	doc.append(list_slot.root, first);
	ui!(patch doc, first =>
		<button class="gp-prof" class:on={picked.is_none()} role="radio"
			aria-checked={picked.is_none().to_string()}
			on:click={move |doc: &mut Document, _| {
				super::with_model(doc, prefs, |m| m.settings.git.profile = None);
				save_with::<TernPrefsModel>(doc, prefs, At::Client);
			}}>
			<span class="radio"/>
			<span class="gp-prof-ic"><i:branch/></span>
			<span class="who"><span class="t">{stencil_i18n::tr!("prefs.git.git_configuration")}</span><span class="s">{stencil_i18n::tr!("prefs.git.user_name_and_user_email_from_git")}</span></span>
		</button>
	);
	for profile in list {
		let on = picked.as_deref() == Some(profile.name.as_str());
		let (name, del, key) = (profile.name.clone(), profile.name.clone(), profile.name.clone());
		let btn = doc.create(Tag::Button);
		doc.append(list_slot.root, btn);
		let mut av = NodeId::default();
		ui!(patch doc, btn =>
			<button class="gp-prof" class:on={on} role="radio" aria-checked={on.to_string()}
				aria-keyshortcuts="Delete Backspace"
				on:click={move |doc: &mut Document, _| {
					super::with_model(doc, prefs, |m| m.settings.git.profile = Some(name.clone()));
					save_with::<TernPrefsModel>(doc, prefs, At::Client);
				}}
				on:keydown={move |doc: &mut Document, ev: &mut Event| {
					let m = ev.mods;
					let plain = !(m.primary || m.secondary || m.alt || m.shift);
					if plain && matches!(ev.key, Some(KeyName::Delete | KeyName::Backspace)) {
						ev.prevent();
						ev.stop();
						delete_profile(doc, prefs, &key);
					}
				}}>
				<span class="radio"/>
				<span ref={&mut av} class="gp-prof-ic av">{stencil_kit::initials(&profile.identity.name)}</span>
				<span class="who">
					<span class="t">{profile.name.clone()}</span>
					<span class="s">{format!("{} <{}>", profile.identity.name, profile.identity.email)}</span>
				</span>
				<span class="icon-btn del" title={stencil_i18n::tr!("prefs.git.delete_profile", shortcut = crate::view::keymap::chord_label("backspace"))} aria-hidden="true"
					on:click={move |doc: &mut Document, ev: &mut Event| {
						ev.stop();
						delete_profile(doc, prefs, &del);
					}}><i:trash/></span>
			</button>
		);
		doc.style(av)
			.set(P::BackgroundImage, stencil_kit::avatar_background(&profile.identity.email));
	}
	// One Tab stop: ↑↓ choose another identity.
	focus::roving(doc, group, Axis::Column);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.add_a_profile"));
	let add_box = doc.create(Tag::Div);
	doc.append(sec, add_box);
	let mut name = NodeId::default();
	let mut author = NodeId::default();
	let mut email = NodeId::default();
	let mut foot = NodeId::default();
	let mut error = NodeId::default();
	ui!(patch doc, add_box =>
		<div class="gp-add">
			<div class="gp-add-grid">
				<label class="gp-fld"><span>{stencil_i18n::tr!("prefs.git.profile")}</span><input ref={&mut name} class="pf-in" placeholder={stencil_i18n::tr!("prefs.git.work")} autocomplete="off" spellcheck="false"/></label>
				<label class="gp-fld"><span>{stencil_i18n::tr!("prefs.git.author_name")}</span><input ref={&mut author} class="pf-in" placeholder={stencil_i18n::tr!("prefs.git.ada_lovelace")} autocomplete="off" spellcheck="false"/></label>
				<label class="gp-fld"><span>{stencil_i18n::tr!("prefs.git.email")}</span><input ref={&mut email} class="pf-in" placeholder={stencil_i18n::tr!("prefs.git.ada_example_com")} autocomplete="off" spellcheck="false"/></label>
			</div>
			<div ref={&mut foot} class="gp-add-foot">
				<span ref={&mut error} class="gp-err"/>
			</div>
		</div>
	);
	let add = move |doc: &mut Document| {
		let value = |doc: &Document, node| doc.input_value(node).trim().to_owned();
		let (n, a, e) = (value(doc, name), value(doc, author), value(doc, email));
		let problem =
			super::with_model(doc, prefs, |m| profile_problem(&m.settings.git.profiles, &n, &a, &e));
		if let Some(problem) = problem {
			doc.set_text(error, &problem);
			return;
		}
		super::with_model(doc, prefs, |m| {
			let s = &mut m.settings.git;
			if s.profiles.is_empty() {
				s.profile = Some(n.clone());
			}
			s.profiles
				.push(Profile { name: n, identity: Identity { name: a, email: e } });
		});
		save_with::<TernPrefsModel>(doc, prefs, At::Client);
	};
	let button = kit::EditableList::add(
		doc,
		foot,
		Icon::Plus,
		&stencil_i18n::tr!("prefs.git.add_profile"),
		add,
	);
	doc.add_class(button, "accent");
	for input in [name, author, email] {
		doc.on_event(input, EventKind::KeyDown, move |doc, ev| {
			if ev.key == Some(KeyName::Enter) {
				ev.prevent();
				add(doc);
			}
		});
	}
}

/// Deletes profile `name` (the git configuration's identity is used when it
/// was the chosen one).
fn delete_profile(doc: &mut Document, prefs: kit::Prefs, name: &str) {
	super::with_model(doc, prefs, |m| {
		let s = &mut m.settings.git;
		s.profiles.retain(|p| p.name != name);
		if s.profile.as_deref() == Some(name) {
			s.profile = None;
		}
	});
	save_with::<TernPrefsModel>(doc, prefs, At::Client);
}

/// Why a new profile cannot be added, or `None`.
fn profile_problem(
	profiles: &[Profile],
	name: &str,
	author: &str,
	email: &str,
) -> Option<std::borrow::Cow<'static, str>> {
	if name.is_empty() || author.is_empty() || email.is_empty() {
		return Some(stencil_i18n::tr!("prefs.git.fill_in_all_three_fields"));
	}
	if profiles.iter().any(|p| p.name == name) {
		return Some(stencil_i18n::tr!("prefs.git.a_profile_with_that_name_exists"));
	}
	if !email.contains('@') || email.contains(char::is_whitespace) {
		return Some(stencil_i18n::tr!("prefs.git.that_email_looks_wrong"));
	}
	None
}

// -------------------------------------------------------------- ssh, gpg

/// A path field row with the (drop-down) path picker.
#[cfg(desktop)]
fn path(
	doc: &mut Document,
	prefs: kit::Prefs,
	model: &TernPrefsModel,
	sec: NodeId,
	label: &str,
	hint: &str,
	placeholder: &str,
	get: Get<String>,
	set: Set<String>,
) {
	let v = get(&model.settings);
	let ctl = super::path_row(doc, prefs, sec, label, hint);
	let placeholder = placeholder.to_owned();
	defer(doc, move |app| {
		if !app.ui.contains(ctl) {
			return;
		}
		let opts = pathpick::Opts {
			value:       &v,
			placeholder: &placeholder,
			kind:        pathpick::Kind::File,
			inline:      false,
			// This machine's programs and keys.
			source:      crate::browse::Source::Local,
			on_change:   Rc::new(move |app: &mut Tern, text: &str| {
				let text = text.to_owned();
				super::with_model(&app.ui, prefs, |m| {
					set(&mut m.settings, text);
				});
				save_soon::<TernPrefsModel>(&mut app.ui, prefs, At::Client);
			}),
		};
		super::mount_path(app, ctl, &opts);
	});
}

/// SSH: the agent switch, then this machine's key paths and copying the
/// public key where git runs here, else that the host's git, SSH agent
/// and gpg run there.
fn ssh(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.ssh"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.use_the_ssh_agent"),
		&stencil_i18n::tr!("prefs.git.authenticate_to_ssh_remotes_through_the_system"),
		|s| s.git.use_local_ssh_agent,
		|s, v| s.git.use_local_ssh_agent = v,
	);
	if runs_git_here(LOCAL) {
		#[cfg(desktop)]
		ssh_keys(doc, prefs, model, sec);
	} else {
		let status = doc.create(Tag::Div);
		doc.append(sec, status);
		ui!(patch doc, status =>
			<div class="pf-status"><i:info/><span>{stencil_i18n::tr!("prefs.git.git_the_ssh_agent_and_gpg_run")}</span></div>
		);
	}
}

/// This machine's SSH key paths and copying the public key.
#[cfg(desktop)]
fn ssh_keys(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	path(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.private_key"),
		&stencil_i18n::tr!("prefs.git.used_when_the_agent_is_off"),
		"~/.ssh/id_ed25519",
		|s| s.git.ssh_private_key.clone(),
		|s, v| s.git.ssh_private_key = v,
	);
	path(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.public_key"),
		&stencil_i18n::tr!("prefs.git.add_it_to_your_git_host"),
		"~/.ssh/id_ed25519.pub",
		|s| s.git.ssh_public_key.clone(),
		|s, v| s.git.ssh_public_key = v,
	);
	let ctl = actions(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!("prefs.git.copy_public_key"),
		&stencil_i18n::tr!("prefs.git.puts_the_public_key_on_the_clipboard"),
	);
	let btn = doc.create(Tag::Button);
	doc.append(ctl, btn);
	ui!(patch doc, btn =>
		<button class="btn sm" on:click={move |doc: &mut Document, _| {
			let text = super::with_model(doc, prefs, |m| m.settings.git.ssh_public_key.clone());
			defer(doc, move |app| {
				let file = pathpick::expand(&text, stencil_os::user::home().as_deref());
				match std::fs::read_to_string(&file) {
					Ok(key) if !text.trim().is_empty() => menus::copy(app, key.trim()),
					result => {
						if !text.trim().is_empty() && let Err(error) = result {
							tracing::warn!(path = %file.display(), error = %error, "cannot read the public key");
						}
						app.session.repos.notes.push(Level::Error, stencil_i18n::tr!("prefs.git.no_public_key_to_copy"), stencil_i18n::tr!("prefs.git.choose_the_pub_file_first"));
						app.render();
					},
				}
			});
		}}><i:copy/>{stencil_i18n::tr!("prefs.git.copy")}</button>
	);
}

/// Signing: the GPG program (where git runs here) and key, and what signs
/// by default.
fn signing(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.signing"));
	#[cfg(desktop)]
	if runs_git_here(LOCAL) {
		path(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.git.gpg_program"),
			&stencil_i18n::tr!("prefs.git.gpg_or_the_full_path_to_it"),
			"gpg",
			|s| s.git.gpg_program.clone(),
			|s, v| s.git.gpg_program = v,
		);
	}
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.signing_key"),
		&stencil_i18n::tr!("prefs.git.key_id_empty_uses_git_s_user"),
		&stencil_i18n::tr!("prefs.git.default_key"),
		|s| s.git.gpg_key_id.clone(),
		|s, v| s.git.gpg_key_id = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.sign_commits"),
		&stencil_i18n::tr!("prefs.git.add_s_to_every_commit"),
		|s| s.git.sign_commits_by_default,
		|s, v| s.git.sign_commits_by_default = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.sign_tags"),
		&stencil_i18n::tr!("prefs.git.create_signed_s_tags"),
		|s| s.git.sign_tags_by_default,
		|s, v| s.git.sign_tags_by_default = v,
	);
}

// ---------------------------------------------------------- tools, notes

/// The external editor and the git executable (where git runs here), and
/// which results toast.
fn tools(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	#[cfg(desktop)]
	if runs_git_here(LOCAL) {
		programs(doc, prefs, model);
	}
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.git_notifications"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.operation_succeeded"),
		&stencil_i18n::tr!("prefs.git.checkouts_commits_pushes"),
		|s| s.git.notify_operation_success,
		|s, v| s.git.notify_operation_success = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.operation_failed"),
		&stencil_i18n::tr!("prefs.git.with_git_s_error_message"),
		|s| s.git.notify_operation_failure,
		|s, v| s.git.notify_operation_failure = v,
	);
}

/// This machine's git executable (the external editor is on the Files & Editor
/// page).
#[cfg(desktop)]
fn programs(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.git_executable"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.custom_git_executable"),
		&stencil_i18n::tr!("prefs.git.run_the_program_below_instead_of_git"),
		|s| s.git.use_git_executable,
		|s, v| s.git.use_git_executable = v,
	);
	path(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.git_executable"),
		&stencil_i18n::tr!("prefs.git.path_or_command_name"),
		"git",
		|s| s.git.git_executable.clone(),
		|s, v| s.git.git_executable = v,
	);
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.external_tools"));
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.diff_tool"),
		&stencil_i18n::tr!("prefs.git.diff_tool_hint"),
		"meld",
		|s| s.git.external_diff_tool.clone(),
		|s, v| s.git.external_diff_tool = v,
	);
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.merge_tool_command"),
		&stencil_i18n::tr!("prefs.git.merge_tool_command_hint"),
		"meld $LOCAL $BASE $REMOTE -o $MERGED",
		|s| s.git.external_merge_tool.clone(),
		|s, v| s.git.external_merge_tool = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.delete_orig_after_merge"),
		&stencil_i18n::tr!("prefs.git.delete_orig_after_merge_hint"),
		|s| s.git.delete_orig_after_merge,
		|s, v| s.git.delete_orig_after_merge = v,
	);
}

// --------------------------------------------------------------------- ai

/// AI: the omp model that explains commits, writes messages and stages.
fn ai(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.ai_assistant"));
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.model"),
		&stencil_i18n::tr!("prefs.git.runs_through_omp_with_its_sign_ins"),
		DEFAULT_MODEL,
		|s| s.git.ai_model.clone(),
		|s, v| s.git.ai_model = v,
	);
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.ai_prompt_commit"),
		&stencil_i18n::tr!("prefs.git.ai_prompt_commit_hint"),
		&stencil_i18n::tr!("prefs.git.ai_prompt_default"),
		|s| s.git.ai_prompt_commit.clone(),
		|s, v| s.git.ai_prompt_commit = v,
	);
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.ai_prompt_explain"),
		&stencil_i18n::tr!("prefs.git.ai_prompt_explain_hint"),
		&stencil_i18n::tr!("prefs.git.ai_prompt_default"),
		|s| s.git.ai_prompt_explain.clone(),
		|s, v| s.git.ai_prompt_explain = v,
	);
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.ai_prompt_stash"),
		&stencil_i18n::tr!("prefs.git.ai_prompt_stash_hint"),
		&stencil_i18n::tr!("prefs.git.ai_prompt_default"),
		|s| s.git.ai_prompt_stash.clone(),
		|s, v| s.git.ai_prompt_stash = v,
	);
}

// ------------------------------------------------------------- repository

/// Runs `op` in the focused repository.
fn run(doc: &mut Document, op: Op) {
	defer(doc, move |app| {
		if let Some(root) = focused_root(app) {
			crate::view::git::run(app, &Origin::repo(root), op);
		}
		app.render();
	});
}

/// The focused repository's state for its sections: its name and
/// LFS and sparse checkout state (`None` while the repository is found or
/// that is read, which this starts); `None` without a repository. The page
/// follows it, so it stays open until that state arrives.
pub(super) fn repo_state(app: &mut Tern) -> Option<(String, Option<RepoPrefs>)> {
	let dir = focused_root(app)?;
	let root = match app.session.repos.open(&dir) {
		Opening::Open(root) => root,
		Opening::Finding => {
			let name = dir
				.root
				.file_name()
				.map(|n| n.to_string_lossy().into_owned());
			return Some((name.unwrap_or_else(|| dir.root.display().to_string()), None));
		},
		Opening::Failed(_) => return None,
	};
	let repo = app.session.repos.get_mut(&root)?;
	repo.ensure_prefs();
	Some((repo.snap.name.clone(), repo.prefs.clone()))
}

/// The focused repository's LFS and sparse checkout settings.
fn repository(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.repository"));
	let status = doc.create(Tag::Div);
	doc.append(sec, status);
	match &model.git_repo {
		None => {
			ui!(patch doc, status =>
				<div class="pf-status"><i:info/><span>{stencil_i18n::tr!("prefs.git.no_repository_focus_a_git_block_or")}</span></div>
			);
		},
		Some((name, None)) => {
			ui!(patch doc, status =>
				<div class="pf-status loading"><i class="gp-spin"/><span>{stencil_i18n::tr!("prefs.git.reading_repository_settings")}</span>
					<span class="dim">{name.clone()}</span></div>
			);
		},
		Some((name, Some(repo_prefs))) => {
			ui!(patch doc, status =>
				<div class="pf-status ok"><i:check/><span>{stencil_i18n::tr!("prefs.git.the_focused_repository")}</span>
					<span class="dim">{name.clone()}</span></div>
			);
			lfs(doc, prefs, repo_prefs);
			sparse(doc, prefs, repo_prefs.sparse.as_deref());
		},
	}
}

/// Tracks the pattern typed into `input` through Git LFS.
fn track(doc: &mut Document, input: NodeId) {
	let pattern = doc.input_value(input).trim().to_owned();
	if !pattern.is_empty() {
		doc.set_input_value(input, "");
		run(doc, Op::LfsTrack(pattern));
	}
}

/// LFS: install state, tracked patterns, transfers.
fn lfs(doc: &mut Document, prefs: kit::Prefs, repo_prefs: &RepoPrefs) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.large_file_storage"));
	let status = doc.create(Tag::Div);
	doc.append(sec, status);
	if repo_prefs.lfs_installed {
		ui!(patch doc, status => <div class="pf-status ok"><i:check/><span>{stencil_i18n::tr!("prefs.git.git_lfs_is_set_up_for_this")}</span></div>);
	} else {
		ui!(patch doc, status =>
			<div class="pf-status warn"><i:warn/><span>{stencil_i18n::tr!("prefs.git.git_lfs_isn_t_set_up_install")}</span>
				<code class="mono">{stencil_i18n::tr!("prefs.git.git_lfs_install")}</code>
				<button class="icon-btn" title={stencil_i18n::tr!("prefs.git.copy")} aria-label={stencil_i18n::tr!("prefs.git.copy_git_lfs_install")}
					on:click={|doc: &mut Document, _| defer(doc, |app| menus::copy(app, "git lfs install"))}><i:copy/></button>
			</div>
		);
	}
	let list = kit::EditableList::mount(
		doc,
		sec,
		repo_prefs.lfs_patterns.len(),
		&stencil_i18n::tr!("prefs.git.no_patterns_yet_files_are_stored_in"),
	);
	for pattern in &repo_prefs.lfs_patterns {
		let p = pattern.clone();
		let label = stencil_i18n::tr!(
			"prefs.git.stop_tracking_pattern",
			pattern = stencil_i18n::Arg::display(&(pattern)),
		);
		let row = list.row(doc, "");
		IconHandle::mount(Icon::Database, doc, row);
		let span = doc.create(Tag::Span);
		doc.set_text(span, pattern);
		doc.append(row, span);
		kit::EditableList::action(
			doc,
			row,
			Icon::X,
			&stencil_i18n::tr!("prefs.git.stop_tracking"),
			&label,
			move |doc: &mut Document| run(doc, Op::LfsUntrack(p.clone())),
		);
	}
	let inline = doc.create(Tag::Div);
	doc.append(sec, inline);
	let mut input = NodeId::default();
	ui!(patch doc, inline =>
		<div class="pf-inline">
			<input ref={&mut input} class="pf-in" placeholder={stencil_i18n::tr!("prefs.git.psd")} autocomplete="off" spellcheck="false"/>
		</div>
	);
	kit::EditableList::add(doc, inline, Icon::Plus, "Track", move |doc: &mut Document| {
		track(doc, input);
	});
	doc.on_event(input, EventKind::KeyDown, move |doc, ev| {
		if ev.key == Some(KeyName::Enter) {
			ev.prevent();
			track(doc, input);
		}
	});
	let ctl = actions(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!("prefs.git.objects"),
		&stencil_i18n::tr!("prefs.git.download_upload_or_clean_up_lfs_content"),
	);
	let group = doc.create(Tag::Div);
	doc.add_class(group, "pf-btns");
	doc.append(ctl, group);
	for op in LfsOp::ALL {
		let (label, icon) = match op {
			LfsOp::Checkout => ("Checkout", Icon::Download),
			LfsOp::Pull => ("Pull", Icon::Pull),
			LfsOp::Push => ("Push", Icon::Push),
			LfsOp::Prune => ("Prune", Icon::Trash),
		};
		let btn = doc.create(Tag::Button);
		doc.append(group, btn);
		ui!(patch doc, btn => <button class="btn sm" on:click={move |doc: &mut Document, _| run(doc, Op::Lfs(op))}><i:{icon}/>{label}</button>);
	}
}

/// Sparse checkout: its paths (`None`: off), apply, disable.
fn sparse(doc: &mut Document, prefs: kit::Prefs, sparse: Option<&str>) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.sparse_checkout"));
	let status = doc.create(Tag::Div);
	doc.append(sec, status);
	if sparse.is_some() {
		ui!(patch doc, status => <div class="pf-status ok"><i:check/><span>{stencil_i18n::tr!("prefs.git.sparse_checkout_is_on")}</span></div>);
	} else {
		ui!(patch doc, status => <div class="pf-status"><i:info/><span>{stencil_i18n::tr!("prefs.git.every_file_is_checked_out")}</span></div>);
	}
	let box_el = doc.create(Tag::Div);
	doc.append(sec, box_el);
	let mut slot = NodeId::default();
	let mut apply = NodeId::default();
	let mut off = NodeId::default();
	ui!(patch doc, box_el =>
		<div class="gp-sparse">
			<div ref={&mut slot}/>
			<div class="pf-hint">{stencil_i18n::tr!("prefs.git.one_directory_per_line_files_at_the")}</div>
			<div class="pf-btns">
				<button ref={&mut apply} class="btn sm accent"><i:check/>{stencil_i18n::tr!("prefs.git.apply")}</button>
				<button ref={&mut off} class="btn sm"><i:x/>{stencil_i18n::tr!("prefs.git.disable")}</button>
			</div>
		</div>
	);
	let area_root = doc.mount_component::<stencil_kit::TextArea>(
		slot,
		stencil_kit::TextArea::default()
			.value(sparse.unwrap_or_default())
			.placeholder("src/app\ndocs")
			.label(stencil_i18n::tr!("prefs.git.sparse_checkout_paths"))
			.spellcheck(false)
			.min_rows(7)
			.submit_policy(stencil_kit::SubmitPolicy::Never),
	);
	doc.set_attr(off, "disabled", sparse.is_none());
	let area = doc
		.component_state::<stencil_kit::TextArea>(area_root)
		.expect("TextArea mounted")
		.area()
		.input;
	doc.on_event(apply, EventKind::Click, move |doc, _| {
		let paths = doc.input_value(area).trim().to_owned();
		run(doc, Op::SparseSet(paths));
	});
	doc.on_event(off, EventKind::Click, |doc, _| run(doc, Op::SparseDisable));
}

#[cfg(test)]
mod tests {
	use stencil_git::{Identity, settings::Profile};

	use super::profile_problem;

	#[test]
	fn profiles_need_unique_names_and_an_email() {
		let existing = [Profile {
			name:     String::from("Work"),
			identity: Identity { name: String::from("Ada"), email: String::from("ada@corp.example") },
		}];
		assert_eq!(profile_problem(&existing, "Home", "Ada", "ada@home.example"), None);
		assert!(profile_problem(&existing, "Work", "Ada", "a@b").is_some(), "duplicate name");
		assert!(profile_problem(&existing, "Home", "", "a@b").is_some(), "missing author");
		assert!(profile_problem(&existing, "Home", "Ada", "not-an-email").is_some());
	}
}
