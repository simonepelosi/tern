//! Every app command: its label, icon, keymap name and shortcut, and what
//! it does.
//!
//! The keyboard (`keys`), the palette and the menus all run commands
//! through [`Command::run`].
//!
//! The shortcut shown is the command's first chord in the keymap
//! (`keymap`): the user's where `settings.json` binds one, else the
//! preset's, else Tern's default (a ⌘ chord on Apple keyboards, kitty's
//! Ctrl+Shift one on PCs).

use std::{borrow::Cow, path::Path, sync::Arc};

use stencil_i18n::Locale;
use stencil_macros::keymap;
use stencil_term::PromptBar;
use stencil_termview::CommandPart;
use stencil_ui::Shortcut;
use tern_icons::Icon;
use tern_surface::Chat;

use super::{Tern, find, hosts, keymap, menus, palette, picker, prefs, theme_picker, vtabs};
use crate::{
	layout::{Axis, Corner, Dir, Share},
	session::{Pane, Scroll},
	settings::{
		self, BlockKind, FocusEdge, Headings, Layout, MarkdownColors, PaneHeaders, TabGrouping,
		TabOrientation, TabSorting, ThemePref, prompt::Part as PromptPart,
	},
	widgets::Look,
};

/// Tern's documentation site (`docs/book.toml` publishes it there).
pub const DOCS_URL: &str = "https://docs.stencil.so/tern/";

/// The Custom Syntax Highlighting guide: how to give Tern a language.
pub const SYNTAXES_GUIDE_URL: &str = "https://docs.stencil.so/tern/guides/syntaxes.html";

/// The tracked path on the pane's host, not the label drawn in the prompt.
fn working_directory(pane: &Pane) -> Option<&Path> {
	let path = pane.dir.path.as_path();
	(!path.is_empty()).then_some(path)
}

/// Copies tab `id`'s id in its daemon and confirms it in the window.
pub(super) fn copy_tab_id(app: &mut Tern, id: u64) {
	copy_id(app, id, &stencil_i18n::tr!("core.command_feedback.copied_tab_id"));
}

/// Copies pane or tab `id` as its daemon knows it, a toast titled `title`
/// showing it.
fn copy_id(app: &mut Tern, id: u64, title: &str) {
	let native = crate::session::hosts::native(id).to_string();
	stencil_kit::toast(&mut app.ui, title, &native);
	app.ui.copy(native);
}

/// Copies the named pane's working directory and confirms it in the window.
pub(super) fn copy_working_directory(app: &mut Tern, id: u64) {
	let Some(path) = app.session.pane(id).and_then(working_directory) else {
		return;
	};
	let path = path.to_string_lossy().into_owned();
	stencil_kit::toast(
		&mut app.ui,
		&stencil_i18n::tr!("core.command_feedback.copied_working_directory"),
		&path,
	);
	app.ui.copy(path);
}

/// An app command.
#[keymap(
	no_keys,
	/// Its palette icon.
	icon: Icon,
	/// The i18n key of the words the palette also finds it by, `|`-separated
	/// ([`Command::aliases`]); empty for none.
	keywords: &'static str = "",
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
	/// Open a tab in the focused pane's directory.
	#[key(label = "core.commands.new_tab", icon = Icon::Plus)]
	NewTab,
	/// Open another window with sessions of its own, kept apart from this
	/// window's by the session daemon ([`super::windows`]).
	#[key(label = "core.commands.new_window", icon = Icon::Plus)]
	NewWindow,
	/// The quick terminal: keep its focused terminal as a tab of the main
	/// window, its program running on ([`super::quick::keep`]).
	#[key(label = "core.commands.keep_quick", icon = Icon::Expand)]
	KeepQuick,
	/// Show Carly, the assistant, with the keys in her field; hide her when
	/// she shows ([`super::carly`]).
	#[key(label = "core.commands.carly", icon = Icon::Sparkle)]
	Carly,
	/// Start a new conversation with Carly (she saves what matters from the
	/// last one first).
	#[key(label = "core.commands.carly_new_conversation", icon = Icon::Sparkle)]
	CarlyNewConversation,
	/// Open Carly's scheduled tasks in Settings.
	#[key(label = "core.commands.carly_tasks", icon = Icon::Sparkle)]
	CarlyTasks,
	/// Open a Carly block beside the focused one: the conversation with
	/// Carly as a chat ([`super::carly::block`]).
	#[key(
		label = "core.commands.new_carly_block",
		icon = Icon::Message,
		keywords = "core.command_keywords.new_carly_block",
	)]
	NewCarlyBlock,
	/// Open the palette's session switcher.
	#[key(label = "core.commands.switch_session", icon = Icon::Layers)]
	SwitchSession,
	/// Open the palette's Panes scope: every session's panes, ↵ switching
	/// to the pane's session.
	#[key(
		label = "core.commands.find_pane",
		icon = Icon::Search,
		keywords = "core.command_keywords.find_pane",
	)]
	FindPane,
	/// Open the palette's Running scope: the panes of every session where a
	/// command or an agent works, or a program waits on you.
	#[key(
		label = "core.commands.show_running",
		icon = Icon::Activity,
		keywords = "core.command_keywords.show_running",
	)]
	ShowRunning,
	/// Create a session with a random name and switch to it.
	#[key(label = "core.commands.new_session", icon = Icon::Plus)]
	NewSession,
	/// Rename the current session.
	#[key(label = "core.commands.rename_session", icon = Icon::Pen)]
	RenameSession,
	/// Set or clear the current session's start folder.
	#[key(label = "core.commands.set_session_start_folder", icon = Icon::FolderOpen)]
	SetSessionStartFolder,
	/// Lock (or unlock) the current session against closing
	/// ([`super::guard`]).
	#[key(label = "core.commands.lock_session", icon = Icon::Lock)]
	LockSession,
	/// Close the current session and end its programs.
	#[key(label = "core.commands.close_session", icon = Icon::X)]
	CloseSession,
	/// Move the current session up in the switcher (and the vertical tab
	/// list), among its host's sessions.
	#[key(label = "core.commands.move_session_up", icon = Icon::ChevUp)]
	MoveSessionUp,
	/// Move the current session down in the switcher (and the vertical tab
	/// list), among its host's sessions.
	#[key(label = "core.commands.move_session_down", icon = Icon::Chev)]
	MoveSessionDown,
	/// Fold every session's group in the vertical tab list.
	#[key(label = "core.commands.collapse_all_sessions", icon = Icon::ChevUp)]
	CollapseAllSessions,
	/// Unfold every session's group in the vertical tab list.
	#[key(label = "core.commands.expand_all_sessions", icon = Icon::Chev)]
	ExpandAllSessions,
	/// Open the palette's host switcher (the Hosts scope).
	#[key(label = "core.commands.switch_host", icon = Icon::Server)]
	SwitchHost,
	/// Pick which of the current remote host's windows this window shows.
	#[key(label = "core.commands.switch_host_window", icon = Icon::Monitor)]
	SwitchHostWindow,
	/// Connect to a remote host (address or a tailnet peer).
	#[key(label = "core.commands.add_remote_host", icon = Icon::Plus)]
	AddRemoteHost,
	/// Open the demo computer, which runs inside the app, and start its tour.
	#[key(label = "core.commands.try_demo", icon = Icon::Play)]
	TryDemo,
	/// Show a QR code the phone's camera scans to connect to this machine.
	#[key(label = "core.commands.connect_mobile", icon = Icon::Smartphone)]
	ConnectMobile,
	/// Pick a host to open a new session on.
	#[key(label = "core.commands.new_session_on_host", icon = Icon::Plus)]
	NewSessionOnHost,
	/// Pick a remote host to disconnect from.
	#[key(label = "core.commands.disconnect_host", icon = Icon::X)]
	DisconnectHost,
	/// Pick a saved host that is not connected to forget.
	#[key(
		label = "core.commands.forget_host",
		icon = Icon::Trash,
		keywords = "core.command_keywords.forget_host",
	)]
	ForgetHost,
	/// Pick a remote host running an older Tern to update.
	#[key(label = "core.commands.update_remote_host", icon = Icon::Download)]
	UpdateRemoteHost,
	/// Send the active tab — its checkouts, panes and omp conversations — to a
	/// cloud machine and open it there.
	#[key(label = "core.commands.send_to_cloud", icon = Icon::Rocket)]
	SendToCloud,
	/// Return the cloud tab and its conversations to this computer.
	#[key(label = "core.commands.bring_back_from_cloud", icon = Icon::Download)]
	BringBackFromCloud,
	/// Edit the focused checkout's cloud environment: the setup its machines
	/// start ready from ([`super::cloud_env`]).
	#[key(label = "core.commands.cloud_environment", icon = Icon::Box)]
	CloudEnvironment,
	/// Have omp draft the focused checkout's cloud environment on a fresh
	/// machine while you watch ([`crate::cloud::discover`]).
	#[key(label = "core.commands.set_up_cloud_environment", icon = Icon::Sparkle)]
	SetUpCloudEnvironment,
	/// Open a shell block beside the focused one.
	#[key(label = "core.commands.new_shell_block", icon = Icon::Terminal)]
	NewShellBlock,
	/// Show or hide the active tab's shell Glimpse without ending it.
	#[key(label = "core.commands.toggle_terminal_glimpse", icon = Icon::Terminal)]
	ToggleTerminalGlimpse,
	/// Open an agent block beside the focused one.
	#[key(label = "core.commands.new_agent_block", icon = Icon::Sparkle)]
	NewAgentBlock,
	/// Open a blank browser block beside the focused one, its address field
	/// focused.
	#[key(label = "core.commands.new_browser_block", icon = Icon::Globe)]
	NewBrowserBlock,
	/// Open the focused pane's selected address (else a blank page) in a
	/// browser block beside it.
	#[key(label = "core.commands.open_url_in_split", icon = Icon::Link)]
	OpenUrlInSplit,
	/// Open a blank browser block floating over the focused one.
	#[key(label = "core.commands.new_browser_pip", icon = Icon::Pip)]
	NewBrowserPip,
	/// Open the focused pane's selected address in a picture in picture.
	#[key(label = "core.commands.open_url_in_pip", icon = Icon::Link)]
	OpenUrlInPip,
	/// Open a task-manager block (the machine's processes, Activity Monitor
	/// style) beside the focused one.
	#[key(label = "core.commands.new_task_manager_block", icon = Icon::Activity)]
	NewTaskManagerBlock,
	/// Profile the process selected in the focused task-manager block: a
	/// profile block beside it samples its call stacks into a flame graph
	/// ([`super::profiler`]).
	#[key(label = "core.commands.profile_process", icon = Icon::Flame)]
	ProfileProcess,
	/// Open a screen block beside the focused one: the display of the
	/// machine the current session runs on, live, with control
	/// ([`super::screen`]).
	#[key(label = "core.commands.new_screen_block", icon = Icon::Monitor)]
	NewScreenBlock,
	/// Stop the focused screen block controlling its host (view only): the
	/// way out when that host is this machine, whose input comes back to the
	/// block ([`super::screen::release_control`]).
	#[key(
		label = "core.commands.release_screen",
		icon = Icon::Eye,
		keywords = "core.command_keywords.release_screen",
	)]
	ReleaseScreen,
	/// Show the focused screen block over the whole window, the window full
	/// screen, or put it back ([`super::screen::set_full`]).
	#[key(
		label = "core.commands.screen_full_screen",
		icon = Icon::FullScreen,
		keywords = "core.command_keywords.screen_full_screen",
	)]
	ScreenFullScreen,
	/// Grab the focused screen block's pointer (its motion drives the
	/// host's pointer, every key but the release chord goes to the host) or
	/// let it go ([`super::screen::grab`]).
	#[key(
		label = "core.commands.screen_grab",
		icon = Icon::Lock,
		keywords = "core.command_keywords.screen_grab",
	)]
	ScreenGrab,
	/// Open a git block on the focused pane's checkout beside it
	/// ([`super::git`]).
	#[key(label = "core.commands.new_git_block", icon = Icon::Branch)]
	NewGitBlock,
	/// Open a Files (Explorer/Finder) block in the focused pane's directory
	/// ([`super::explorer`]).
	#[key(label = "core.commands.new_files_block", icon = Icon::Folder)]
	NewFilesBlock,
	/// List the pull requests of the focused pane's GitHub repository in a
	/// GitHub block ([`super::github`]).
	#[key(
		label = "core.commands.list_pull_requests",
		icon = Icon::PullRequest,
		keywords = "core.command_keywords.list_pull_requests",
	)]
	ListPullRequests,
	/// List the issues of the focused pane's GitHub repository in a GitHub
	/// block.
	#[key(
		label = "core.commands.list_issues",
		icon = Icon::Issue,
		keywords = "core.command_keywords.list_issues",
	)]
	ListIssues,
	/// List the GitHub Actions runs of the focused pane's GitHub repository
	/// in a GitHub block.
	#[key(
		label = "core.commands.list_actions_runs",
		icon = Icon::Workflow,
		keywords = "core.command_keywords.list_actions_runs",
	)]
	ListActionsRuns,
	/// Review the focused pane's checkout's changes over the tab, or close
	/// the review showing (the Branch widget's click,
	/// [`super::git::review`]).
	#[key(label = "core.commands.review_changes", icon = Icon::Diff)]
	ReviewChanges,
	/// Create a SQLite database (a save dialog) and open it in a SQLite
	/// block.
	#[key(label = "core.commands.new_database", icon = Icon::Database)]
	NewDatabase,
	/// Open an in-memory SQLite database in a SQLite block.
	#[key(label = "core.commands.new_memory_database", icon = Icon::Database)]
	NewMemoryDatabase,
	/// Open a SQLite database (or DB4S project) file in a SQLite block.
	#[key(label = "core.commands.open_database", icon = Icon::Database)]
	OpenDatabase,
	/// Open a SQLite database file read-only.
	#[key(label = "core.commands.open_database_read_only", icon = Icon::Database)]
	OpenDatabaseReadOnly,
	/// The recently opened databases, to open one.
	#[key(label = "core.commands.open_recent_database", icon = Icon::Database)]
	OpenRecentDatabase,
	/// Open a new, unsaved Jupyter notebook (`Untitled.ipynb`, … in the
	/// focused pane's folder) in a notebook block; Save asks where to write it.
	#[key(label = "core.commands.new_notebook", icon = Icon::AppPython)]
	NewNotebook,
	/// Open a Jupyter notebook (`.ipynb`) in a notebook block.
	#[key(label = "core.commands.open_notebook", icon = Icon::AppPython)]
	OpenNotebook,
	/// Open the focused pane's project's task file (`TODO.md`, …; created
	/// with the first change) in a board block beside it ([`super::board`]).
	#[key(label = "core.commands.new_board_block", icon = Icon::Kanban)]
	NewBoardBlock,
	/// Open a Markdown file in a board block.
	#[key(label = "core.commands.open_board", icon = Icon::Kanban)]
	OpenBoard,
	/// Open the focused Markdown file block's file in a board block beside
	/// it.
	#[key(label = "core.commands.open_as_board", icon = Icon::Kanban)]
	OpenAsBoard,
	/// Open a new, empty canvas in a block beside the focused pane, on its
	/// host ([`super::canvas`]).
	#[key(label = "core.commands.new_canvas_block", icon = Icon::Sketch)]
	NewCanvasBlock,
	/// Open a Workplane, a plane of agents, in a tab of its own
	/// ([`super::workplane`]).
	#[key(
		label = "core.commands.new_workplane",
		icon = Icon::Diagram,
		keywords = "core.command_keywords.new_workplane",
	)]
	NewWorkplane,
	/// Open a canvas file (`.stx`) in a new canvas block.
	#[key(label = "core.commands.open_canvas", icon = Icon::Sketch)]
	OpenCanvas,
	/// Focus the focused browser block's address field.
	#[key(label = "core.commands.focus_address", icon = Icon::Globe)]
	FocusAddress,
	/// Open the focused browser block's Web Inspector (Edge's `DevTools` on
	/// Windows).
	#[key(label = "core.commands.inspect_page", icon = Icon::Code)]
	InspectPage,
	/// Split the focused pane side by side.
	#[key(label = "core.commands.split_right", icon = Icon::Split)]
	SplitRight,
	/// Split the focused pane stacked.
	#[key(label = "core.commands.split_down", icon = Icon::SplitDown)]
	SplitDown,
	/// Zoom the focused pane or restore it.
	#[key(label = "core.commands.zoom", icon = Icon::Expand)]
	Zoom,
	/// Send what is typed or pasted into the focused terminal to the shown
	/// tab's other terminals too, or stop ([`super::broadcast`]).
	#[key(label = "core.commands.broadcast_input", icon = Icon::Broadcast)]
	BroadcastInput,
	/// Even out the active tab's splits.
	#[key(label = "core.commands.equalize", icon = Icon::Split)]
	Equalize,
	/// Grow the focused pane within the split holding it.
	#[key(
		label = "core.commands.grow_pane",
		icon = Icon::Split,
		keywords = "core.command_keywords.grow_pane",
	)]
	GrowPane,
	/// Shrink the focused pane within the split holding it.
	#[key(
		label = "core.commands.shrink_pane",
		icon = Icon::Split,
		keywords = "core.command_keywords.shrink_pane",
	)]
	ShrinkPane,
	/// Give the focused pane a preset share of the split holding it.
	#[key(
		of = Share::Third,
		id = "size_pane:third",
		label = "core.commands.size_pane_third",
		icon = Icon::Split,
	)]
	#[key(
		of = Share::Half,
		id = "size_pane:half",
		label = "core.commands.size_pane_half",
		icon = Icon::Split,
	)]
	#[key(
		of = Share::TwoThirds,
		id = "size_pane:two_thirds",
		label = "core.commands.size_pane_two_thirds",
		icon = Icon::Split,
	)]
	SizePane(Share),
	/// Focus the next pane.
	#[key(label = "core.commands.next_pane", icon = Icon::Chev)]
	NextPane,
	/// Focus the previous pane.
	#[key(id = "previous_pane", label = "core.commands.previous_pane", icon = Icon::ChevUp)]
	PrevPane,
	/// Activate the next tab.
	#[key(label = "core.commands.next_tab", icon = Icon::Chev)]
	NextTab,
	/// Activate the previous tab.
	#[key(id = "previous_tab", label = "core.commands.previous_tab", icon = Icon::ChevUp)]
	PrevTab,
	/// Activate the next tab across sessions: past a session's last tab,
	/// the next session's first.
	#[key(
		id = "next_tab_across_sessions",
		label = "core.commands.next_tab_across_sessions",
		icon = Icon::Chev,
		keywords = "core.command_keywords.next_tab_across_sessions",
	)]
	NextTabAcross,
	/// Activate the previous tab across sessions.
	#[key(
		id = "previous_tab_across_sessions",
		label = "core.commands.previous_tab_across_sessions",
		icon = Icon::ChevUp,
		keywords = "core.command_keywords.previous_tab_across_sessions",
	)]
	PrevTabAcross,
	/// Move the active tab right.
	#[key(
		label = "core.commands.move_tab_right",
		icon = Icon::ChevR,
		keywords = "core.command_keywords.move_tab_right",
	)]
	MoveTabRight,
	/// Move the active tab left.
	#[key(
		label = "core.commands.move_tab_left",
		icon = Icon::Back,
		keywords = "core.command_keywords.move_tab_left",
	)]
	MoveTabLeft,
	/// Peek at the current session's tabs (or back).
	#[key(label = "core.commands.peek", icon = Icon::Peek)]
	Peek,
	/// Mission Control: every block of every tab of every session (or back).
	#[key(label = "core.commands.mission_control", icon = Icon::Grid)]
	MissionControl,
	/// Park the focused pane in the session's deck (`super::park`).
	#[key(
		label = "core.commands.park_pane",
		icon = Icon::Cards,
		keywords = "core.command_keywords.park_pane",
	)]
	ParkPane,
	/// Open the parked panes’ hand on the first card at the left; open,
	/// deal the selected card into the current tab.
	#[key(
		label = "core.commands.parked_panes",
		icon = Icon::Cards,
		keywords = "core.command_keywords.parked_panes",
	)]
	ParkedPanes,
	/// Find in the focused pane's scrollback.
	#[key(label = "core.commands.find", icon = Icon::Search)]
	Find,
	/// Copy the focused pane's selection.
	#[key(label = "core.commands.copy", icon = Icon::Copy)]
	Copy,
	/// Select all of the focused terminal's text: its composer's, else its
	/// scrollback and screen.
	#[key(label = "core.commands.select_all", icon = Icon::Selection)]
	SelectAll,
	/// Paste the clipboard into the focused pane.
	#[key(label = "core.commands.paste", icon = Icon::Doc)]
	Paste,
	/// Paste the focused pane's selection into it.
	#[key(label = "core.commands.paste_selection", icon = Icon::Doc)]
	PasteSelection,
	/// Scroll to the previous prompt.
	#[key(id = "previous_prompt", label = "core.commands.previous_prompt", icon = Icon::ChevUp)]
	PromptUp,
	/// Scroll to the next prompt.
	#[key(id = "next_prompt", label = "core.commands.next_prompt", icon = Icon::Chev)]
	PromptDown,
	/// Scroll a chat (omp's) to the start of the reply above the view: a
	/// long one read from its end goes back to its start.
	#[key(label = "core.commands.reply_start", icon = Icon::ChevUp)]
	ReplyStart,
	/// Quote the focused chat's selected transcript text into its docked
	/// composer ([`super::composer::reply_quote`]), as the pane menu's Reply
	/// with Selection does.
	#[key(label = "core.commands.reply_with_selection", icon = Icon::TextQuote)]
	ReplyWithSelection,
	/// Edit the focused chat's draft in the editor ([`super::draft`]); in
	/// the editor, put it back in the composer.
	#[key(
		label = "core.commands.edit_draft",
		icon = Icon::Expand,
		keywords = "core.command_keywords.edit_draft",
	)]
	EditDraft,
	/// Move the keyboard into the focused chat's glance, its tray of agents
	/// and jobs ([`super::surface::focus_glance`]).
	#[key(
		label = "core.commands.focus_glance",
		icon = Icon::Activity,
		keywords = "core.command_keywords.focus_glance",
	)]
	FocusGlance,
	/// Scroll one line up.
	#[key(id = "scroll_line_up", label = "core.commands.scroll_line_up", icon = Icon::ChevUp)]
	LineUp,
	/// Scroll one line down.
	#[key(id = "scroll_line_down", label = "core.commands.scroll_line_down", icon = Icon::Chev)]
	LineDown,
	/// Scroll a page up.
	#[key(id = "scroll_page_up", label = "core.commands.scroll_page_up", icon = Icon::ChevUp)]
	PageUp,
	/// Scroll a page down.
	#[key(id = "scroll_page_down", label = "core.commands.scroll_page_down", icon = Icon::Chev)]
	PageDown,
	/// Scroll to the oldest line.
	#[key(label = "core.commands.scroll_top", icon = Icon::Push)]
	ScrollTop,
	/// Scroll back to the live screen.
	#[key(label = "core.commands.scroll_bottom", icon = Icon::Pull)]
	ScrollBottom,
	/// Write the focused pane's scrollback to a file and open it.
	#[key(label = "core.commands.open_scrollback", icon = Icon::File)]
	OpenScrollback,
	/// Copy the command line of the focused pane's command block in view
	/// ([`stencil_termview::Grid::copy_command`]).
	#[key(label = "core.commands.copy_command", icon = Icon::Terminal)]
	CopyCommand,
	/// Copy what the focused pane's command block in view printed.
	#[key(label = "core.commands.copy_command_output", icon = Icon::Copy)]
	CopyCommandOutput,
	/// Copy that command line and, under it, what it printed, if anything.
	#[key(label = "core.commands.copy_command_and_output", icon = Icon::Copy)]
	CopyCommandAndOutput,
	/// Fold or unfold the output of the focused pane's command block in
	/// view, else the long output nearest its view.
	#[key(
		id = "toggle_output_fold",
		label = "core.commands.toggle_output_fold",
		icon = Icon::Expand,
	)]
	FoldOutput,
	/// Clear the focused pane's screen and scrollback.
	#[key(label = "core.commands.clear", icon = Icon::Trash)]
	Clear,
	/// Restart the focused pane's shell.
	#[key(label = "core.commands.restart", icon = Icon::Rewind)]
	Restart,
	/// Rename the active tab.
	#[key(id = "rename_tab", label = "core.commands.rename_tab", icon = Icon::Pen)]
	Rename,
	/// Larger text.
	#[key(
		id = "increase_font_size",
		label = "core.commands.increase_font_size",
		icon = Icon::ZoomIn,
	)]
	FontUp,
	/// Smaller text.
	#[key(
		id = "decrease_font_size",
		label = "core.commands.decrease_font_size",
		icon = Icon::ZoomOut,
	)]
	FontDown,
	/// Default text size.
	#[key(id = "reset_font_size", label = "core.commands.reset_font_size", icon = Icon::Type)]
	FontReset,
	/// Open the theme picker (live preview).
	#[key(label = "core.commands.theme", icon = Icon::Sun)]
	Theme,
	/// Adjust the window's colors live.
	#[key(
		label = "core.commands.adjust_colors",
		icon = Icon::Palette,
		keywords = "core.command_keywords.adjust_colors",
	)]
	AdjustColors,
	/// Restore the unfiltered theme without changing the theme selection.
	#[key(label = "core.commands.reset_colors", icon = Icon::Undo)]
	ResetColors,
	/// Open the HUD on the glass's opacity slider (live).
	#[key(label = "core.commands.opacity", icon = Icon::Eye)]
	Opacity,
	/// Open the HUD on the glass's blur slider (live).
	#[key(label = "core.commands.blur", icon = Icon::Blur)]
	Blur,
	/// Open the HUD on the pane cards' gaps (live).
	#[key(label = "core.commands.gaps", icon = Icon::Split, keywords = "core.command_keywords.gaps")]
	Gaps,
	/// Flip the window between light and dark (System stays in Settings).
	#[key(
		label = "core.commands.toggle_appearance",
		icon = Icon::Moon,
		keywords = "core.command_keywords.toggle_appearance",
	)]
	ToggleAppearance,
	/// Copy selections as soon as they are made, or not.
	#[key(label = "core.commands.copy_on_select", icon = Icon::Copy)]
	CopyOnSelect,
	/// Let programs (omp) draw native surfaces, or keep them to cells.
	#[key(label = "core.commands.native_surfaces", icon = Icon::AppOmp)]
	NativeSurfaces,
	/// Surface Markdown headings: annotated, sized, or (`None`) the chat
	/// style's.
	#[key(
		of = None,
		id = "surface_headings:auto",
		label = "core.commands.surface_headings_auto",
		icon = Icon::Type,
	)]
	#[key(
		of = Some(Headings::Annotated),
		id = "surface_headings:annotated",
		label = "core.commands.surface_headings_annotated",
		icon = Icon::Type,
	)]
	#[key(
		of = Some(Headings::Sized),
		id = "surface_headings:sized",
		label = "core.commands.surface_headings_sized",
		icon = Icon::Type,
	)]
	SurfaceHeadings(Option<Headings>),
	/// Surface Markdown colors: plain, the theme's, or (`None`) the chat
	/// style's.
	#[key(
		of = None,
		id = "surface_md_colors:auto",
		label = "core.commands.surface_md_colors_auto",
		icon = Icon::Palette,
	)]
	#[key(
		of = Some(MarkdownColors::Plain),
		id = "surface_md_colors:plain",
		label = "core.commands.surface_md_colors_plain",
		icon = Icon::Palette,
	)]
	#[key(
		of = Some(MarkdownColors::Theme),
		id = "surface_md_colors:theme",
		label = "core.commands.surface_md_colors_theme",
		icon = Icon::Palette,
	)]
	SurfaceMdColors(Option<MarkdownColors>),
	/// Surface edits: inline or split.
	#[key(label = "core.commands.surface_diffs", icon = Icon::Diff)]
	SurfaceDiffs,
	/// Fold agent work in chat transcripts under one head, or show each call.
	#[key(
		label = "core.commands.fold_work",
		icon = Icon::Wrench,
		keywords = "core.command_keywords.fold_work",
	)]
	FoldWork,
	/// Fold thoughts in chat transcripts to their heads, or show them in full.
	#[key(
		label = "core.commands.fold_thinking",
		icon = Icon::Brain,
		keywords = "core.command_keywords.fold_thinking",
	)]
	FoldThinking,
	/// omp's composer: plain text or Markdown.
	#[key(label = "core.commands.composer_text", icon = Icon::Type)]
	ComposerText,
	/// Draw chat transcripts in this style.
	#[key(
		of = Chat::Reader,
		id = "chat:reader",
		label = "core.commands.chat_reader",
		icon = Icon::Message,
	)]
	#[key(
		of = Chat::Spine,
		id = "chat:spine",
		label = "core.commands.chat_spine",
		icon = Icon::Message,
	)]
	#[key(
		of = Chat::Console,
		id = "chat:console",
		label = "core.commands.chat_console",
		icon = Icon::Message,
	)]
	Chat(Chat),
	/// Draw shells' prompts natively in shells started from now on, or leave
	/// them to the shells.
	#[key(label = "core.commands.native_prompt", icon = Icon::Terminal)]
	NativePrompt,
	/// Open Settings at the Prompt section to pick the native prompt's style.
	#[key(label = "core.commands.prompt_style", icon = Icon::Ink)]
	PromptStyle,
	/// Move this part of the native prompt's design to its next option.
	#[key(
		of = PromptPart::Palette,
		id = "prompt_part:palette",
		label = "core.commands.prompt_part_palette",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Fill,
		id = "prompt_part:fill",
		label = "core.commands.prompt_part_fill",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Shape,
		id = "prompt_part:shape",
		label = "core.commands.prompt_part_shape",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Frame,
		id = "prompt_part:frame",
		label = "core.commands.prompt_part_frame",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::LineEnd,
		id = "prompt_part:line_end",
		label = "core.commands.prompt_part_line_end",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Gap,
		id = "prompt_part:gap",
		label = "core.commands.prompt_part_gap",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Char,
		id = "prompt_part:char",
		label = "core.commands.prompt_part_char",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Separator,
		id = "prompt_part:separator",
		label = "core.commands.prompt_part_separator",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Git,
		id = "prompt_part:git",
		label = "core.commands.prompt_part_git",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Dir,
		id = "prompt_part:dir",
		label = "core.commands.prompt_part_dir",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Icons,
		id = "prompt_part:icons",
		label = "core.commands.prompt_part_icons",
		icon = Icon::Ink,
	)]
	#[key(
		of = PromptPart::Clock,
		id = "prompt_part:clock",
		label = "core.commands.prompt_part_clock",
		icon = Icon::Ink,
	)]
	PromptPart(PromptPart),
	/// Open Settings at the native prompt's segment designer.
	#[key(label = "core.commands.prompt_segments", icon = Icon::ListOrdered)]
	PromptSegments,
	/// Collapse past native prompts to their prompt character, or keep a dim
	/// copy of each bar.
	#[key(label = "core.commands.prompt_collapse", icon = Icon::Terminal)]
	PromptCollapse,
	/// Switch to the next layout.
	#[key(label = "core.commands.next_layout", icon = Icon::Layers)]
	NextLayout,
	/// Switch to this layout.
	#[key(
		of = Layout::Rail,
		id = "layout:rail",
		label = "core.commands.layout_rail",
		icon = Icon::Layers,
	)]
	#[key(
		of = Layout::Float,
		id = "layout:float",
		label = "core.commands.layout_float",
		icon = Icon::Layers,
	)]
	#[key(
		of = Layout::Tiles,
		id = "layout:tiles",
		label = "core.commands.layout_tiles",
		icon = Icon::Layers,
	)]
	#[key(
		of = Layout::Studio,
		id = "layout:studio",
		label = "core.commands.layout_studio",
		icon = Icon::Layers,
	)]
	#[key(
		of = Layout::Dock,
		id = "layout:dock",
		label = "core.commands.layout_dock",
		icon = Icon::Layers,
	)]
	Layout(Layout),
	/// Open the preferences page (Settings…).
	#[key(label = "core.commands.preferences", icon = Icon::Sliders)]
	Preferences,
	/// Open the keyboard shortcuts cheatsheet (`view::shortcuts`).
	#[key(
		label = "core.commands.keyboard_shortcuts",
		icon = Icon::Keyboard,
		keywords = "core.command_keywords.keyboard_shortcuts",
	)]
	KeyboardShortcuts,
	/// Put Clawdi, the desktop pet, on the desktop or take it away
	/// (`view::clawdi`).
	#[key(label = "core.commands.clawdi", icon = Icon::AppClaude)]
	Clawdi,
	/// Open `settings.json`.
	#[key(label = "core.commands.open_config", icon = Icon::Sliders)]
	OpenConfig,
	/// Re-read `settings.json`.
	#[key(label = "core.commands.reload_config", icon = Icon::Sliders)]
	ReloadConfig,
	/// Reload every host's plugins and the window's.
	#[key(label = "core.commands.reload_plugins", icon = Icon::Puzzle)]
	ReloadPlugins,
	/// Write a snapshot of Tern's live state into the log folder, then open
	/// the folder in Files and the snapshot in a block; on a device that runs
	/// no shells, share the log ([`super::share_logs`]).
	#[key(label = "core.commands.open_logs", icon = Icon::Bug)]
	OpenLogs,
	/// Open Tern's state folder (session daemon state, hot-exit journals,
	/// crash log) in Files.
	#[key(label = "core.commands.open_app_data", icon = Icon::Database)]
	OpenAppData,
	/// Open Tern's syntax folder ([`crate::syntaxes::folder`]) in Files,
	/// made first when missing (native: a browser tab has none).
	#[key(
		label = "core.commands.open_syntaxes_folder",
		icon = Icon::FileCode,
		keywords = "core.command_keywords.open_syntaxes_folder",
	)]
	OpenSyntaxesFolder,
	/// Close the focused pane, taking the desktop window with its final tab.
	#[key(label = "core.commands.close_pane", icon = Icon::X)]
	ClosePane,
	/// Close the active tab (with the tabs picked with it,
	/// [`super::tabbar::picked`]), or the window when no tab is open.
	#[key(label = "core.commands.close_tab", icon = Icon::X)]
	CloseTab,
	/// Reopen the tab closed last, where it was
	/// ([`crate::session::Session::reopen_closed_tab`]).
	#[key(label = "core.commands.reopen_closed_tab", icon = Icon::Rewind)]
	ReopenClosedTab,
	/// Quit Tern.
	#[key(label = "core.commands.quit", icon = Icon::X)]
	Quit,
	/// Quit and start Tern again; panes keep running in the session daemon.
	#[key(label = "core.commands.restart_tern", icon = Icon::Repeat)]
	RestartTern,
	/// Open (or close) the Notification Center (the needs-attention inbox).
	#[key(label = "core.commands.inbox", icon = Icon::Bell)]
	Inbox,
	/// Peek at the pane that has waited on you longest out of sight; again:
	/// the next one.
	#[key(label = "phone.inbox.peek_next_waiting", icon = Icon::Peek)]
	PeekNextWaiting,
	/// Clear every needs-attention entry.
	#[key(label = "core.commands.clear_inbox", icon = Icon::Check)]
	ClearInbox,
	/// Show the tab shown before this one (again: back).
	#[key(label = "core.commands.show_previous_tab", icon = Icon::History)]
	ShowPreviousTab,
	/// Name the active tab after its panes' programs.
	#[key(label = "core.commands.tidy_tab_title", icon = Icon::Wand)]
	TidyTabTitle,
	/// Copy a link that comes back to the active tab's omp chat later
	/// (`session_link`). Its id predates the label, which says chat so it
	/// never reads as one of Tern's sessions.
	#[key(label = "core.commands.copy_chat_link", icon = Icon::Link)]
	CopySessionLink,
	/// Copy the focused pane's id as its daemon knows it (`$TERN_PANE`,
	/// what `tern capture`, `tern process` and `tern wait` take on its host).
	#[key(label = "core.commands.copy_pane_id", icon = Icon::Copy)]
	CopyPaneId,
	/// Copy the active tab's id as its daemon knows it (what `tern ls`
	/// lists), to find the tab again by ([`super::jump`]).
	#[key(label = "core.commands.copy_tab_id", icon = Icon::Copy)]
	CopyTabId,
	/// Copy the focused pane's full working directory path.
	#[key(label = "core.commands.copy_working_directory", icon = Icon::Copy)]
	CopyWorkingDirectory,
	/// Record the focused pane's output and upload it to live.omp.sh, or
	/// stop recording it (`record`).
	#[key(
		label = "core.commands.record_pane",
		icon = Icon::Record,
		keywords = "core.command_keywords.record_pane",
	)]
	RecordPane,
	/// Put the focused pane's program to sleep: its daemon freezes the
	/// screen and stops the process until something wakes it (`hibernate`).
	#[key(
		label = "core.commands.hibernate_pane",
		icon = Icon::Moon,
		keywords = "core.command_keywords.hibernate_pane",
	)]
	HibernatePane,
	/// Bring the focused hibernated pane's program back.
	#[key(
		label = "core.commands.wake_pane",
		icon = Icon::Sun,
		keywords = "core.command_keywords.wake_pane",
	)]
	WakePane,
	/// Keep the focused pane's program from hibernating on its own, or let
	/// it again.
	#[key(
		label = "core.commands.toggle_keep_awake",
		icon = Icon::Pin,
		keywords = "core.command_keywords.toggle_keep_awake",
	)]
	ToggleKeepAwake,
	/// Move keyboard focus to the tab list (its active tab).
	#[key(label = "core.commands.focus_tabs", icon = Icon::TabsH)]
	FocusTabs,
	/// Open a tab in a directory browsed from the focused pane's.
	#[key(label = "core.commands.goto_directory", icon = Icon::FolderGo)]
	GotoDirectory,
	/// Type a path picked from the focused pane's directory at its cursor.
	#[key(label = "core.commands.insert_path", icon = Icon::PathInsert)]
	InsertPath,
	/// Show or hide the Files pane.
	#[key(label = "core.commands.files", icon = Icon::Files)]
	Files,
	/// Show or hide the Agent Inspector beside omp's chat
	/// ([`super::inspector_dock`]).
	#[key(
		label = "core.commands.agent_inspector",
		icon = Icon::DockRight,
		keywords = "core.command_keywords.agent_inspector",
	)]
	AgentInspector,
	/// Focus the Files pane (showing it), or back to the focused block.
	#[key(label = "core.commands.focus_files", icon = Icon::Files)]
	FocusFiles,
	/// Show Files on its file tree tab and focus it.
	#[key(label = "core.commands.focus_file_tree", icon = Icon::Files)]
	FocusFileTree,
	/// Show Files on its Changes tab and focus it.
	#[key(label = "core.commands.focus_changes", icon = Icon::Diff)]
	FocusChanges,
	/// Show Files on its Branches & Tags tab and focus it.
	#[key(label = "core.commands.focus_branches", icon = Icon::Branch)]
	FocusBranches,
	/// Reveal the active editor block's file in Files.
	#[key(label = "core.commands.reveal_active_file", icon = Icon::Eye)]
	RevealActiveFile,
	/// Reveal the focused block's directory in Files.
	#[key(label = "core.commands.reveal_cwd", icon = Icon::Terminal)]
	RevealCwd,
	/// Pin the Files root to this tab, or follow the focused block again.
	#[key(label = "core.commands.files_pin", icon = Icon::Pin)]
	FilesPin,
	/// Pick a folder and pin it as the Files root.
	#[key(label = "core.commands.open_folder", icon = Icon::FolderGo)]
	OpenFolder,
	/// Upload files of this machine into the remote Files tree's folder.
	#[key(label = "core.commands.files_upload", icon = Icon::ArrowUp)]
	FilesUpload,
	/// Download the remote Files tree's selection to this machine.
	#[key(label = "core.commands.files_download", icon = Icon::Download)]
	FilesDownload,
	/// Filter Files by path.
	#[key(label = "core.commands.files_filter", icon = Icon::Funnel)]
	FilesFilter,
	/// Collapse every folder in Files.
	#[key(label = "core.commands.files_collapse_all", icon = Icon::FolderMinus)]
	FilesCollapseAll,
	/// Show or hide dotfiles in Files.
	#[key(label = "core.commands.files_toggle_hidden", icon = Icon::EyeOff)]
	FilesToggleHidden,
	/// Move the focused pane past its neighbor that way.
	#[key(
		of = Dir::Left,
		id = "move_pane:left",
		label = "core.commands.move_pane_left",
		icon = Icon::Back,
	)]
	#[key(
		of = Dir::Right,
		id = "move_pane:right",
		label = "core.commands.move_pane_right",
		icon = Icon::ChevR,
	)]
	#[key(
		of = Dir::Up,
		id = "move_pane:up",
		label = "core.commands.move_pane_up",
		icon = Icon::ChevUp,
	)]
	#[key(
		of = Dir::Down,
		id = "move_pane:down",
		label = "core.commands.move_pane_down",
		icon = Icon::Chev,
	)]
	MovePane(Dir),
	/// Move the focused pane into another tab.
	#[key(label = "core.commands.move_pane_to_tab", icon = Icon::Split)]
	MovePaneToTab,
	/// Move the focused pane into a new tab of another session.
	#[key(label = "core.commands.move_pane_to_session", icon = Icon::Layers)]
	MovePaneToSession,
	/// Move the focused pane into a new tab of another window (or a new
	/// one).
	#[key(label = "core.commands.move_pane_to_window", icon = Icon::Monitor)]
	MovePaneToWindow,
	/// Move the active tab, whole, to another window (or a new one).
	#[key(label = "core.commands.move_tab_to_window", icon = Icon::Monitor)]
	MoveTabToWindow,
	/// Pop the focused split pane out as a picture in picture, or return
	/// the focused picture in picture to a split.
	#[key(label = "core.commands.pip", icon = Icon::Pip)]
	Pip,
	/// Float the focused block over another block.
	#[key(label = "core.commands.pip_over", icon = Icon::Pip)]
	PipOver,
	/// Hide every picture in picture of the tab against its edge, or show
	/// them again.
	#[key(label = "core.commands.pip_stash_all", icon = Icon::EyeOff)]
	PipStashAll,
	/// Dock the focused picture in picture beside its owner that way.
	#[key(
		of = Dir::Left,
		id = "pip_dock:left",
		label = "core.commands.pip_dock_left",
		icon = Icon::DockLeft,
	)]
	#[key(
		of = Dir::Right,
		id = "pip_dock:right",
		label = "core.commands.pip_dock_right",
		icon = Icon::DockRight,
	)]
	#[key(
		of = Dir::Up,
		id = "pip_dock:up",
		label = "core.commands.pip_dock_up",
		icon = Icon::DockUp,
	)]
	#[key(
		of = Dir::Down,
		id = "pip_dock:down",
		label = "core.commands.pip_dock_down",
		icon = Icon::DockDown,
	)]
	PipDock(Dir),
	/// Move the focused picture in picture to a corner of its owner.
	#[key(
		of = Corner::TopLeft,
		id = "pip_corner:top_left",
		label = "core.commands.pip_corner_top_left",
		icon = Icon::PipTl,
	)]
	#[key(
		of = Corner::TopRight,
		id = "pip_corner:top_right",
		label = "core.commands.pip_corner_top_right",
		icon = Icon::PipTr,
	)]
	#[key(
		of = Corner::BottomLeft,
		id = "pip_corner:bottom_left",
		label = "core.commands.pip_corner_bottom_left",
		icon = Icon::PipBl,
	)]
	#[key(
		of = Corner::BottomRight,
		id = "pip_corner:bottom_right",
		label = "core.commands.pip_corner_bottom_right",
		icon = Icon::Pip,
	)]
	PipCorner(Corner),
	/// Switch the tab list between the top and the side.
	#[key(label = "core.commands.toggle_tab_orientation", icon = Icon::TabsV)]
	ToggleTabOrientation,
	/// Put the tab list along the top or down the side.
	#[key(
		of = TabOrientation::Horizontal,
		id = "tabs:horizontal",
		label = "core.commands.tabs_horizontal",
		icon = Icon::TabsH,
	)]
	#[key(
		of = TabOrientation::Vertical,
		id = "tabs:vertical",
		label = "core.commands.tabs_vertical",
		icon = Icon::TabsV,
	)]
	Tabs(TabOrientation),
	/// Group the vertical tab list ([`vtabs::group_by`]).
	#[key(
		of = TabGrouping::Session,
		id = "group_tabs:session",
		label = "core.commands.group_tabs_session",
		icon = Icon::ListTree,
	)]
	#[key(
		of = TabGrouping::Remote,
		id = "group_tabs:remote",
		label = "core.commands.group_tabs_remote",
		icon = Icon::ListTree,
	)]
	#[key(
		of = TabGrouping::Directory,
		id = "group_tabs:directory",
		label = "core.commands.group_tabs_directory",
		icon = Icon::ListTree,
	)]
	#[key(
		of = TabGrouping::Status,
		id = "group_tabs:status",
		label = "core.commands.group_tabs_status",
		icon = Icon::ListTree,
	)]
	GroupTabs(TabGrouping),
	/// Sort each group of the vertical tab list ([`vtabs::sort_by`]).
	#[key(
		of = TabSorting::Manual,
		id = "sort_tabs:manual",
		label = "core.commands.sort_tabs_manual",
		icon = Icon::ListOrdered,
	)]
	#[key(
		of = TabSorting::Status,
		id = "sort_tabs:status",
		label = "core.commands.sort_tabs_status",
		icon = Icon::ListOrdered,
	)]
	#[key(
		of = TabSorting::Name,
		id = "sort_tabs:name",
		label = "core.commands.sort_tabs_name",
		icon = Icon::ListOrdered,
	)]
	SortTabs(TabSorting),
	/// Hide the vertical tab column to a strip at the window's edge, or show
	/// it again ([`super::sidebar::toggle`]).
	#[key(id = "toggle_sidebar", label = "core.commands.toggle_sidebar", icon = Icon::TabsV)]
	Sidebar,
	/// When panes wear their headers.
	#[key(
		of = PaneHeaders::Never,
		id = "pane_headers:never",
		label = "core.commands.pane_headers_never",
		icon = Icon::Layers,
	)]
	#[key(
		of = PaneHeaders::Split,
		id = "pane_headers:split",
		label = "core.commands.pane_headers_split",
		icon = Icon::Layers,
	)]
	#[key(
		of = PaneHeaders::Always,
		id = "pane_headers:always",
		label = "core.commands.pane_headers_always",
		icon = Icon::Layers,
	)]
	PaneHeaders(PaneHeaders),
	/// Put the widget bar away, keeping its widgets, or show it again
	/// ([`super::widgets::toggle`]).
	#[key(id = "toggle_widget_bar", label = "core.commands.toggle_widget_bar", icon = Icon::EyeOff)]
	WidgetBar,
	/// Arrange, restyle, add and remove the widget bar's widgets.
	#[key(label = "core.commands.edit_widgets", icon = Icon::Sliders)]
	EditWidgets,
	/// How the widget bar sets its widgets apart.
	#[key(
		of = Look::Plain,
		id = "widget_look:plain",
		label = "core.commands.widget_look_plain",
		icon = Icon::Sliders,
	)]
	#[key(
		of = Look::Pills,
		id = "widget_look:pills",
		label = "core.commands.widget_look_pills",
		icon = Icon::Sliders,
	)]
	#[key(
		of = Look::Outline,
		id = "widget_look:outline",
		label = "core.commands.widget_look_outline",
		icon = Icon::Sliders,
	)]
	#[key(
		of = Look::Divided,
		id = "widget_look:divided",
		label = "core.commands.widget_look_divided",
		icon = Icon::Sliders,
	)]
	WidgetLook(Look),
	/// Pick the layout, material and density with a live preview.
	#[key(label = "core.commands.interface_style", icon = Icon::Layers)]
	InterfaceStyle,
	/// Choose the interface language.
	#[key(
		label = "language.command",
		icon = Icon::Globe,
		keywords = "core.command_keywords.change_language",
	)]
	ChangeLanguage,
	/// Copy (and save) the window rendered offscreen on a backdrop of the
	/// theme's colors.
	#[key(label = "core.commands.screenshot", icon = Icon::Image)]
	Screenshot,
	/// Show or hide the frames-per-second meter.
	#[key(label = "core.commands.fps", icon = Icon::Gauge)]
	Fps,
	/// Open or close the developer tools on this window (the runtime's
	/// devtools, `stencil_devtools`, bound here so the keys can be rebound or
	/// unbound).
	#[key(label = "core.commands.devtools", icon = Icon::Code)]
	Devtools,
	/// List the commands alone (the palette's Commands scope, VS Code's
	/// Show All Commands).
	#[key(label = "core.commands.show_commands", icon = Icon::Slash)]
	ShowCommands,
	/// Open a file (the palette's Files scope).
	#[key(label = "core.commands.open_file", icon = Icon::File)]
	OpenFile,
	/// Find text in the focused pane's project: the search bar that drops
	/// from the top of the window (also Find pressed twice).
	#[key(
		label = "core.commands.search_project",
		icon = Icon::Search,
		keywords = "core.command_keywords.search_project",
	)]
	SearchProject,
	/// Search and replace across the focused pane's project.
	#[key(label = "core.commands.replace_in_project", icon = Icon::Diff)]
	ReplaceInProject,
	/// The project search pinned to the focused pane's folder (a file's
	/// own folder), searched alone rather than its whole project.
	#[key(
		label = "core.commands.search_folder",
		icon = Icon::Search,
		keywords = "core.command_keywords.search_folder",
	)]
	SearchFolder,
	/// Format the focused text document using the configured or detected
	/// external formatter.
	#[key(label = "core.commands.format_document", icon = Icon::Code)]
	FormatDocument,
	/// Format the primary selection in the focused text document.
	#[key(label = "core.commands.format_selection", icon = Icon::Code)]
	FormatSelection,
	/// Toggle automatic formatting on save (`files.format_on_save`).
	#[key(label = "core.commands.toggle_format_on_save", icon = Icon::Check)]
	ToggleFormatOnSave,
	/// Jump to a symbol in the focused file (`⇧⌘O`).
	#[key(label = "core.commands.document_symbols", icon = Icon::Hash)]
	DocumentSymbols,
	/// Jump to a symbol across the project workspace (`⌘T`).
	#[key(label = "core.commands.workspace_symbols", icon = Icon::FileCode)]
	WorkspaceSymbols,
	/// Open a new note (Markdown kept with the session) beside the
	/// focused block.
	#[key(label = "core.commands.new_note", icon = Icon::Pen)]
	NewNote,
	/// Show the current session's note (created the first time) beside
	/// the focused block; every tab of the session reaches it.
	#[key(label = "core.commands.session_note", icon = Icon::Pen)]
	SessionNote,
	/// Show the focused block's note (created the first time) beside it.
	#[key(label = "core.commands.pane_note", icon = Icon::Pen)]
	PaneNote,
	/// Bring back the note closed last, while its Undo toast is up.
	#[key(label = "core.commands.reopen_note", icon = Icon::Rewind)]
	ReopenNote,
	/// Save the focused file block.
	#[key(label = "core.commands.save", icon = Icon::Save)]
	Save,
	/// Save the focused file block under another name.
	#[key(label = "core.commands.save_as", icon = Icon::Save)]
	SaveAs,
	/// Drop the focused file block's unsaved changes.
	#[key(label = "core.commands.revert", icon = Icon::Rewind)]
	Revert,
	/// Markdown: switch between rendered and source.
	#[key(label = "core.commands.toggle_source", icon = Icon::Markdown)]
	ToggleSource,
	/// Go to a line of the focused file block.
	#[key(label = "core.commands.go_to_line", icon = Icon::Hash)]
	GoToLine,
	/// Wrap long lines in files of this kind, or not.
	#[key(label = "core.commands.toggle_wrap", icon = Icon::CornerDownRight)]
	ToggleWrap,
	/// Pin enclosing scope headers at the top of code editors while scrolling.
	#[key(label = "core.commands.toggle_sticky_scroll", icon = Icon::AlignLeft)]
	ToggleStickyScroll,
	/// Download the focused file's on-demand Tree-sitter WebAssembly grammar.
	#[key(label = "core.commands.download_grammar", icon = Icon::Download)]
	DownloadGrammar,
	/// Enable or disable Vim modal editing in file editors.
	#[key(label = "core.commands.toggle_vim_mode", icon = Icon::Terminal)]
	ToggleVimMode,
	/// Insert a TextMate/LSP snippet into the focused file editor.
	#[key(label = "core.commands.insert_snippet", icon = Icon::FileCode)]
	InsertSnippet,
	/// Jump backward in the workspace navigation jump list.
	#[key(label = "core.commands.navigate_back", icon = Icon::Back)]
	NavigateBack,
	/// Jump forward in the workspace navigation jump list.
	#[key(label = "core.commands.navigate_forward", icon = Icon::ChevR)]
	NavigateForward,
	/// Switch file editors between full git changes and the quieter view last
	/// used (gutter only or off).
	#[key(label = "core.commands.toggle_git_changes", icon = Icon::Diff)]
	ToggleGitChanges,
	/// Toggle inline git blame annotations in code views.
	#[key(label = "core.commands.toggle_git_blame", icon = Icon::Commit)]
	ToggleGitBlame,
	/// Toggle the age-tinted git blame gutter lane in code views.
	#[key(label = "core.commands.toggle_git_blame_gutter", icon = Icon::Commit)]
	ToggleGitBlameGutter,
	/// Toggle the GPU-painted code minimap beside the scrollbar rail.
	#[key(label = "core.commands.toggle_minimap", icon = Icon::FileCode)]
	ToggleMinimap,
	/// Toggle programming font ligatures in code views.
	#[key(label = "core.commands.toggle_font_ligatures", icon = Icon::Type)]
	ToggleFontLigatures,
	/// Cycle gutter line number mode (Absolute → Relative → Hybrid → Off).
	#[key(label = "core.commands.cycle_line_number_mode", icon = Icon::Hash)]
	CycleLineNumberMode,
	/// Cycle whitespace rendering mode (None → Selection → Boundary → Trailing →
	/// All).
	#[key(label = "core.commands.cycle_whitespace_mode", icon = Icon::Type)]
	CycleWhitespaceMode,
	/// Go to the focused file's next git change (wrapping).
	#[key(label = "core.commands.next_change", icon = Icon::Diff)]
	NextChange,
	/// Go to the focused file's previous git change (wrapping).
	#[key(id = "previous_change", label = "core.commands.previous_change", icon = Icon::Diff)]
	PrevChange,
	/// Enable or disable daemon-side Language Servers (LSP).
	#[key(
		label = "core.commands.toggle_lsp",
		icon = Icon::Code,
		keywords = "core.command_keywords.toggle_lsp",
	)]
	ToggleLsp,
	/// Restart the active language server for the focused file (or all servers).
	#[key(
		label = "core.commands.restart_lsp",
		icon = Icon::Refresh,
		keywords = "core.command_keywords.restart_lsp",
	)]
	RestartLsp,
	/// Jump to the symbol definition under the caret via LSP.
	#[key(
		label = "core.commands.lsp_go_to_definition",
		icon = Icon::ArrowRight,
		keywords = "core.command_keywords.lsp_go_to_definition",
	)]
	LspGoToDefinition,
	/// Jump to the symbol type definition under the caret via LSP.
	#[key(
		label = "core.commands.lsp_go_to_type_definition",
		icon = Icon::ArrowRight,
		keywords = "core.command_keywords.lsp_go_to_type_definition",
	)]
	LspGoToTypeDefinition,
	/// Jump to the symbol implementation under the caret via LSP.
	#[key(
		label = "core.commands.lsp_go_to_implementation",
		icon = Icon::ArrowRight,
		keywords = "core.command_keywords.lsp_go_to_implementation",
	)]
	LspGoToImplementation,
	/// Find all references to the symbol under the caret via LSP.
	#[key(
		label = "core.commands.lsp_find_references",
		icon = Icon::Search,
		keywords = "core.command_keywords.lsp_find_references",
	)]
	LspFindReferences,
	/// Rename the symbol under the caret across workspace files via LSP.
	#[key(
		label = "core.commands.lsp_rename_symbol",
		icon = Icon::Pen,
		keywords = "core.command_keywords.lsp_rename_symbol",
	)]
	LspRenameSymbol,
	/// Show available LSP quick-fixes and refactorings at the caret.
	#[key(
		label = "core.commands.lsp_code_actions",
		icon = Icon::Sparkle,
		keywords = "core.command_keywords.lsp_code_actions",
	)]
	LspCodeActions,
	/// Show LSP hover documentation at the caret.
	#[key(label = "core.commands.lsp_hover", icon = Icon::Info, keywords = "core.command_keywords.lsp_hover")]
	LspHover,
	/// Jump to the next diagnostic in the focused file (wrapping).
	#[key(
		label = "core.commands.lsp_next_diagnostic",
		icon = Icon::Warn,
		keywords = "core.command_keywords.lsp_next_diagnostic",
	)]
	LspNextDiagnostic,
	/// Jump to the previous diagnostic in the focused file (wrapping).
	#[key(
		label = "core.commands.lsp_prev_diagnostic",
		icon = Icon::Warn,
		keywords = "core.command_keywords.lsp_prev_diagnostic",
	)]
	LspPrevDiagnostic,
	/// Trigger LSP autocomplete popup at the caret.
	#[key(
		label = "core.commands.lsp_trigger_completion",
		icon = Icon::Code,
		keywords = "core.command_keywords.lsp_trigger_completion",
	)]
	LspTriggerCompletion,
	/// Fold every foldable range of the focused file block.
	#[key(label = "core.commands.fold_all", icon = Icon::ChevUp)]
	FoldAll,
	/// Unfold everything in the focused file block.
	#[key(label = "core.commands.unfold_all", icon = Icon::Chev)]
	UnfoldAll,
	/// Reopen the focused file in another encoding.
	#[key(label = "core.commands.reopen_with_encoding", icon = Icon::FileCode)]
	ReopenWithEncoding,
	/// Convert the focused file's line endings.
	#[key(label = "core.commands.line_endings", icon = Icon::FileCode)]
	LineEndings,
	/// Browse the focused file's folder from its location's crumbs, as a
	/// click on its name does.
	#[key(label = "core.commands.browse_folder", icon = Icon::FolderOpen)]
	BrowseFolder,
	/// Show the focused file in Finder (the platform's file manager).
	#[key(
		label = stencil_platform::in_file_manager_label(&stencil_i18n::tr!("core.commands.reveal_file")),
		icon = Icon::FolderGo,
	)]
	RevealFile,
	/// Open the focused file in its default app.
	#[key(label = "core.commands.open_file_outside", icon = Icon::Open)]
	OpenFileOutside,
	/// Copy the focused file's path.
	#[key(label = "core.commands.copy_file_path", icon = Icon::Copy)]
	CopyFilePath,
	/// Copy the focused file's path relative to its project root.
	#[key(label = "core.commands.copy_relative_path", icon = Icon::Copy)]
	CopyRelativePath,
	/// Paste the focused file block's selection, with its path and lines,
	/// into an agent block's prompt without sending it
	/// ([`super::file::send`]).
	#[key(label = "core.commands.send_selection_to_agent", icon = Icon::Send)]
	SendSelectionToAgent,
	/// Comment on the passage picked in the focused rendered document
	/// ([`super::file::comments`]).
	#[key(label = "core.commands.comment_on_selection", icon = Icon::Message)]
	CommentOnSelection,
	/// Send every comment on the focused rendered document to an agent as one
	/// message ([`super::file::comments`]).
	#[key(label = "core.commands.send_comments_to_agent", icon = Icon::Send)]
	SendCommentsToAgent,
	/// Open the Inline AI Edit prompt bar anchored to the current selection or
	/// caret in the focused code view ([`super::file::inline_ai`]).
	#[key(label = "core.commands.inline_ai_edit", icon = Icon::Sparkle)]
	InlineAiEdit,
	/// Toggle automatic ghost-text AI edit predictions after typing pauses
	/// ([`super::file::predict`]).
	#[key(label = "core.commands.toggle_edit_predictions", icon = Icon::Sparkle)]
	ToggleEditPredictions,
	/// Trigger an edit prediction immediately at the primary caret
	/// ([`super::file::predict`]).
	#[key(label = "core.commands.trigger_edit_prediction", icon = Icon::Wand)]
	TriggerEditPrediction,
	/// Sign in to a Stencil account: the browser opens and the sign-in card
	/// waits for it.
	#[key(label = "core.commands.sign_in", icon = Icon::LogIn)]
	SignIn,
	/// Sign out of the Stencil account.
	#[key(label = "core.commands.sign_out", icon = Icon::LogOut)]
	SignOut,
	/// Ask the build service for a newer Tern now (desktop windows that
	/// update: `super::update`).
	#[key(label = "core.commands.check_for_updates", icon = Icon::Fetch)]
	CheckForUpdates,
	/// Open the release notes of every version up to this one, newest first,
	/// as a note (the What's new an update opens once, in full).
	#[key(
		label = "core.commands.release_notes",
		icon = Icon::History,
		keywords = "core.command_keywords.release_notes",
	)]
	ReleaseNotes,
	/// Open the macOS permissions guide: what Tern, and so the programs it
	/// runs, may do in Privacy & Security ([`super::permissions`]).
	#[key(
		label = "core.commands.macos_permissions",
		icon = Icon::Shield,
		keywords = "core.command_keywords.macos_permissions",
	)]
	MacosPermissions,
	/// Open Tern's documentation site ([`DOCS_URL`]) in the browser.
	#[key(label = "core.commands.help", icon = Icon::Help, keywords = "core.command_keywords.help")]
	Help,
	/// Open Tern's manual, built in, in a file block: its contents page,
	/// whose links lead through the book ([`super::manual`]).
	#[key(
		label = "core.commands.open_manual",
		icon = Icon::Help,
		keywords = "core.command_keywords.open_manual",
	)]
	OpenManual,
	/// Search Tern's manual in the palette ([`palette::Scope::Manual`]).
	#[key(
		label = "core.commands.search_manual",
		icon = Icon::Search,
		keywords = "core.command_keywords.search_manual",
	)]
	SearchManual,
	/// Profile Tern while the user shows what is slow, then send the
	/// profile to the Tern team (save it, in a development build); while
	/// profiling, finish it ([`super::report`]).
	#[key(
		label = "core.commands.report_performance",
		icon = Icon::Activity,
		keywords = "core.command_keywords.report_performance",
	)]
	ReportPerformance,
	/// Write the Tern team about a problem or a wish, optionally with a
	/// screenshot of the window ([`super::report`]).
	#[key(
		label = "core.commands.report_issue",
		icon = Icon::Message,
		keywords = "core.command_keywords.report_issue",
	)]
	ReportIssue,
	/// Install the downloaded build and start it (offered while one is
	/// pending).
	#[key(label = "core.commands.restart_to_update", icon = Icon::Download)]
	RestartToUpdate,
	/// Reinstall the build the installed one replaced and start it, skipping
	/// the one it leaves until a newer one ships (offered while an update
	/// keeps one: `super::update::go_back`).
	#[key(
		label = "core.commands.go_back_to_previous_version",
		icon = Icon::Undo,
		keywords = "core.command_keywords.go_back_to_previous_version",
	)]
	GoBackToPreviousVersion,
	/// Restart this machine's session daemon as this build's (whenever this
	/// window is attached to one it can restart: `super::daemon`).
	#[key(label = "core.commands.restart_session_daemon", icon = Icon::Server)]
	RestartSessionDaemon,
	/// Have Tern install omp, keep it up to date and put it on `PATH`
	/// (`super::managed`; offered until Tern manages it).
	#[key(
		label = "core.commands.install_omp",
		icon = Icon::Download,
		keywords = "core.command_keywords.install_omp",
	)]
	InstallOmp,
	/// Ask build.stencil.so for a newer omp now (while Tern manages it).
	#[key(
		label = "core.commands.check_omp_updates",
		icon = Icon::Fetch,
		keywords = "core.command_keywords.check_omp_updates",
	)]
	CheckOmpUpdates,
	/// Stop managing omp: remove Tern's omp, its link or `Path` entry.
	#[key(
		label = "core.commands.stop_managing_omp",
		icon = Icon::X,
		keywords = "core.command_keywords.stop_managing_omp",
	)]
	StopManagingOmp,
	/// Have Tern install ovnfs, keep it up to date and put it on `PATH`
	/// (`super::managed`; offered until Tern manages it).
	#[key(
		label = "core.commands.install_ovnfs",
		icon = Icon::Download,
		keywords = "core.command_keywords.install_ovnfs",
	)]
	InstallOvnfs,
	/// Ask build.stencil.so for a newer ovnfs now (while Tern manages it).
	#[key(
		label = "core.commands.check_ovnfs_updates",
		icon = Icon::Fetch,
		keywords = "core.command_keywords.check_ovnfs_updates",
	)]
	CheckOvnfsUpdates,
	/// Stop managing ovnfs: remove Tern's ovnfs, its link or `Path` entry.
	#[key(
		label = "core.commands.stop_managing_ovnfs",
		icon = Icon::X,
		keywords = "core.command_keywords.stop_managing_ovnfs",
	)]
	StopManagingOvnfs,
	/// Have Tern install ABKit, keep it up to date and link it at
	/// `~/.o2/lib/abkit` (`super::managed`; offered until Tern manages it).
	#[key(
		label = "core.commands.install_abkit",
		icon = Icon::Download,
		keywords = "core.command_keywords.install_abkit",
	)]
	InstallAbkit,
	/// Ask build.stencil.so for a newer ABKit now (while Tern manages it).
	#[key(
		label = "core.commands.check_abkit_updates",
		icon = Icon::Fetch,
		keywords = "core.command_keywords.check_abkit_updates",
	)]
	CheckAbkitUpdates,
	/// Stop managing ABKit: remove Tern's link and its versions nothing runs.
	#[key(
		label = "core.commands.stop_managing_abkit",
		icon = Icon::X,
		keywords = "core.command_keywords.stop_managing_abkit",
	)]
	StopManagingAbkit,
}

impl Command {
	/// Its label where it shows in `app` (palette, tab menu): Move tab
	/// left and right read up and down where the tabs run down a column
	/// (vertical tabs, rail's column), and Collapse and Expand all sessions
	/// name groups where the vertical tabs are grouped another way.
	pub fn label_in(self, app: &Tern) -> Cow<'static, str> {
		match self {
			Self::MoveTabLeft if vtabs::column(app) => stencil_i18n::tr!("core.commands.move_tab_up"),
			Self::MoveTabRight if vtabs::column(app) => {
				stencil_i18n::tr!("core.commands.move_tab_down")
			},
			Self::CollapseAllSessions if app.session.settings.tab_grouping != TabGrouping::Session => {
				stencil_i18n::tr!("core.commands.collapse_all_groups")
			},
			Self::ExpandAllSessions if app.session.settings.tab_grouping != TabGrouping::Session => {
				stencil_i18n::tr!("core.commands.expand_all_groups")
			},
			Self::RecordPane if super::record::focused_recording(app) => {
				stencil_i18n::tr!("core.commands.stop_recording")
			},
			#[cfg(native)]
			Self::OpenLogs if super::phone::hostless(app) => {
				stencil_i18n::tr!("core.commands.share_logs")
			},
			#[cfg(native)]
			Self::ReportPerformance if super::report::profiling(app) => {
				stencil_i18n::tr!("core.commands.finish_profiling")
			},
			_ => self.label(),
		}
	}

	/// The tool an Install, Check for updates or Stop managing command acts
	/// on: ovnfs and ABKit for their own, omp for the rest.
	#[cfg(desktop)]
	fn tool(self) -> &'static crate::managed::Tool {
		match self {
			Self::InstallOvnfs | Self::CheckOvnfsUpdates | Self::StopManagingOvnfs => {
				&crate::managed::OVNFS
			},
			Self::InstallAbkit | Self::CheckAbkitUpdates | Self::StopManagingAbkit => {
				&crate::managed::ABKIT
			},
			_ => &crate::managed::OMP,
		}
	}

	/// The words the palette and the block chooser also find it by (its
	/// [`Command::keywords`] entry): in English, then in the user's language
	/// where it differs.
	pub fn aliases(self) -> Vec<String> {
		let key = self.keywords();
		if key.is_empty() {
			return Vec::new();
		}
		let english = crate::i18n::t_for(&Locale::EN, key);
		let local = stencil_i18n::tr!(key);
		let local = (local != english).then_some(local);
		english
			.split('|')
			.chain(local.iter().flat_map(|words| words.split('|')))
			.map(str::to_owned)
			.collect()
	}

	/// The keycaps of the chord shown for it (the keymap's first, else
	/// [`Command::native`]), empty when no key runs it.
	pub fn keys(self) -> Vec<Cow<'static, str>> {
		let caps = keymap::shown_caps(&keymap::Action::Run(self));
		match self.native() {
			Some(chord) if caps.is_empty() => keymap::caps(&[chord]),
			_ => caps,
		}
	}

	/// The chord the grid and text fields take for it themselves on Apple
	/// keyboards, outside the keymap: ⌘C copies, ⌘V pastes.
	fn native(self) -> Option<Shortcut> {
		let spelled = match self {
			Self::Copy => "cmd+c",
			Self::Paste => "cmd+v",
			_ => return None,
		};
		(!keymap::keyboard().is_pc()).then(|| spelled.parse().expect("native chords parse"))
	}

	/// The command whose native chord `press` is ([`Command::native`]: ⌘C
	/// and ⌘V on Apple keyboards, which the menu bar runs outside the
	/// keymap); views that take every other key run these themselves.
	pub fn native_pressed(press: &stencil_ui::KeyPress) -> Option<Self> {
		[Self::Copy, Self::Paste].into_iter().find(|command| {
			command
				.native()
				.is_some_and(|chord| Shortcut::pressed(press).any(|s| s == chord))
		})
	}

	/// Tooltip: the label and its shortcut (`Split right  ⌘D`).
	pub fn title(self) -> String {
		let keys = self.shortcut();
		if keys.is_empty() {
			self.label().into_owned()
		} else {
			format!("{}  {keys}", self.label())
		}
	}

	/// Menu sub-label: the shortcut as one label (`⌘D`, `Ctrl+Shift+Enter`
	/// on PCs).
	pub fn shortcut(self) -> String {
		keymap::label(&self.keys())
	}

	/// Whether the command can run now (the palette lists only those): file
	/// commands need a focused file block that can do them.
	pub fn available(self, app: &Tern) -> bool {
		let file = super::file::focused(app)
			.and_then(|id| app.session.pane(id))
			.and_then(|p| p.file());
		if super::draft::value_focused(app) {
			match self {
				Self::Save | Self::GoToLine | Self::ToggleWrap => return true,
				Self::SaveAs | Self::Revert | Self::ToggleSource | Self::ReopenWithEncoding => {
					return false;
				},
				_ => {},
			}
		}
		match self {
			Self::SetSessionStartFolder => !super::phone::on(app),
			Self::BroadcastInput => super::broadcast::available(app),
			Self::Carly | Self::CarlyNewConversation | Self::CarlyTasks | Self::NewCarlyBlock => {
				super::carly::offered(app)
			},
			Self::Save => {
				file.is_some_and(|b| super::file::editor_host::can_save(b.kind, b.mode))
					|| super::git::editor::focused_editing_block(app).is_some()
			},
			Self::SaveAs | Self::Revert => {
				file.is_some_and(|b| super::file::editor_host::can_save(b.kind, b.mode))
			},
			Self::GoToLine
			| Self::ToggleGitChanges
			| Self::ReopenWithEncoding
			| Self::FormatDocument
			| Self::FormatSelection
			| Self::DocumentSymbols => file.is_some_and(|b| b.mode.is_text()),
			Self::LineEndings
			| Self::ToggleWrap
			| Self::ToggleStickyScroll
			| Self::InsertSnippet
			| Self::ToggleGitBlame
			| Self::ToggleGitBlameGutter
			| Self::ToggleMinimap
			| Self::ToggleFontLigatures
			| Self::CycleLineNumberMode
			| Self::CycleWhitespaceMode
			| Self::FoldAll
			| Self::UnfoldAll => file.is_some_and(|b| b.mode.is_code()),
			Self::ToggleVimMode => true,
			// A focused pane with something to search.
			Self::Find => find::offered(app),
			Self::NavigateBack | Self::NavigateForward => file.is_some(),
			Self::DownloadGrammar => cfg!(desktop) && file.is_some_and(|b| b.mode.is_code()),
			Self::ToggleSource => {
				let target = super::file::source_target(app);
				target.is_some_and(|id| super::file::toggles_page(app, id))
					|| target
						.and_then(|id| app.session.pane(id)?.file())
						.is_some_and(|b| {
							matches!(
								b.kind,
								stencil_code::Kind::Markdown
									| stencil_code::Kind::Markup
									| stencil_code::Kind::Diagram
									| stencil_code::Kind::Data
									| stencil_code::Kind::Manifest
									| stencil_code::Kind::Lockfile
									| stencil_code::Kind::Tasks
									| stencil_code::Kind::Rules
							)
						})
			},
			Self::NextChange | Self::PrevChange => {
				super::file::focused(app).is_some_and(|id| super::file::has_changes(app, id))
			},
			Self::ToggleLsp => true,
			Self::RestartLsp => app.session.settings.lsp.enabled,
			Self::LspNextDiagnostic
			| Self::LspPrevDiagnostic
			| Self::LspGoToDefinition
			| Self::LspGoToTypeDefinition
			| Self::LspGoToImplementation
			| Self::LspFindReferences
			| Self::LspRenameSymbol
			| Self::LspCodeActions
			| Self::LspHover
			| Self::LspTriggerCompletion => {
				super::file::focused(app).is_some_and(|id| super::file::supports_lsp(app, id, self))
			},
			Self::RevealFile | Self::OpenFileOutside | Self::CopyFilePath | Self::CopyRelativePath => {
				file.is_some()
			},
			Self::FocusChanges | Self::FocusBranches => super::files::in_repo(app),
			Self::SendSelectionToAgent => super::file::send::available(app),
			Self::CommentOnSelection => super::file::comments::available(app),
			Self::SendCommentsToAgent => super::file::comments::sendable(app),
			Self::InlineAiEdit | Self::TriggerEditPrediction => super::file::inline_ai::available(app),
			Self::ToggleEditPredictions => true,
			Self::MacosPermissions => cfg!(target_os = "macos"),
			// The book is built into desktop windows.
			Self::OpenManual | Self::SearchManual => cfg!(desktop),
			Self::OpenSyntaxesFolder => cfg!(native),
			Self::BrowseFolder => file.is_some_and(|b| !b.is_note()),
			// These act on a focused picture in picture.
			Self::PipDock(_) | Self::PipCorner(_) => super::pip::focused(app),
			Self::PipStashAll => app.session.tab().is_some_and(|t| !t.pips.is_empty()),
			// A block sharing a split to grow, shrink or size within it.
			Self::GrowPane | Self::ShrinkPane | Self::SizePane(_) => app.session.focused_in_split(),
			// A pane to park, or to move in with another tab's: a block that
			// has its tab to itself stays with it.
			Self::ParkPane | Self::MovePaneToTab => app
				.session
				.focus_id()
				.is_some_and(|id| !app.session.indivisible(id)),
			// Cards to draw.
			Self::ParkedPanes => !app.session.park().is_empty(),
			// A terminal of this machine, and another window to take it
			// (or one this window can open).
			Self::MovePaneToWindow => {
				app.session
					.focus_id()
					.is_some_and(|id| app.session.can_hand_off(id))
					&& super::windows::can_move(app)
			},
			Self::MoveTabToWindow => {
				app.session
					.tab()
					.is_some_and(|t| app.session.can_hand_off_tab(t.id))
					&& super::windows::can_move(app)
			},
			// A connected remote host shown, one window of it at a time.
			Self::SwitchHostWindow => {
				let s = &app.session;
				cfg!(native)
					&& s.host(s.current_host()).is_some_and(|h| {
						!h.is_local()
							&& h.link.state == crate::session::hosts::HostState::Connected
							&& !h
								.link
								.client()
								.is_some_and(crate::daemon::client::Client::shows_every)
					})
			},
			Self::ReopenClosedTab => app.session.closed_tabs().next().is_some(),
			// A tidy title that differs from the one the tab has.
			Self::TidyTabTitle => app
				.session
				.tab()
				.is_some_and(|t| app.session.tidy_name(t.id).is_some()),
			// A terminal grid holding the keys.
			Self::SelectAll => super::composer::focused_grid(app).is_some(),
			// Another session on the focused pane's host to take it.
			Self::MovePaneToSession => app.session.focus_id().is_some_and(|id| {
				app.session
					.host_spaces(crate::session::hosts::host_of(id))
					.len()
					> 1
			}),
			// Another session on the current one's host to pass.
			Self::MoveSessionUp | Self::MoveSessionDown => {
				let s = &app.session;
				s.host_spaces(crate::session::hosts::host_of(s.space)).len() > 1
			},
			// The list is in an order of its own.
			Self::MoveTabLeft | Self::MoveTabRight => vtabs::ordered(app),
			// The vertical tab list, with a group to fold (or unfold).
			Self::CollapseAllSessions => {
				vtabs::vertical(app)
					&& vtabs::keys(app)
						.iter()
						.any(|key| !app.session.group_folded(key))
			},
			Self::ExpandAllSessions => {
				vtabs::vertical(app)
					&& vtabs::keys(app)
						.iter()
						.any(|key| app.session.group_folded(key))
			},
			Self::GroupTabs(_) | Self::SortTabs(_) => vtabs::vertical(app),
			// A desktop window, signed out or in.
			Self::SignIn => super::account::signed_out(app),
			// A terminal whose daemon records panes (Stop recording on one
			// recorded).
			Self::RecordPane => super::record::available(app),
			// A live program to put to sleep.
			Self::HibernatePane | Self::WakePane | Self::ToggleKeepAwake => {
				app.session.focused().is_some_and(|p| {
					app.session.sleep_commands(p)
						&& match self {
							Self::HibernatePane => !p.hibernated,
							Self::WakePane => p.hibernated,
							_ => p.can_sleep,
						}
				})
			},
			Self::SignOut => super::account::signed_in(app),
			// A window that updates itself; Restart while a build is pending.
			#[cfg(desktop)]
			Self::CheckForUpdates => super::update::applies(app),
			#[cfg(desktop)]
			Self::RestartToUpdate => super::update::pending(app).is_some(),
			#[cfg(desktop)]
			Self::GoBackToPreviousVersion => super::update::way_back(app).is_some(),
			// The web client and iOS don't update or restart themselves.
			#[cfg(not(desktop))]
			Self::CheckForUpdates
			| Self::RestartToUpdate
			| Self::GoBackToPreviousVersion
			| Self::RestartTern => false,
			#[cfg(native)]
			Self::RestartSessionDaemon => super::daemon::restartable(app),
			#[cfg(wasm)]
			Self::RestartSessionDaemon => false,
			// A desktop window: Install until Tern manages omp, then the rest.
			#[cfg(desktop)]
			Self::InstallOmp | Self::InstallOvnfs | Self::InstallAbkit => {
				let tool = self.tool();
				super::managed::applies(app, tool) && !super::managed::managed(app, tool)
			},
			#[cfg(desktop)]
			Self::CheckOmpUpdates
			| Self::StopManagingOmp
			| Self::CheckOvnfsUpdates
			| Self::StopManagingOvnfs
			| Self::CheckAbkitUpdates
			| Self::StopManagingAbkit => {
				let tool = self.tool();
				super::managed::applies(app, tool) && super::managed::managed(app, tool)
			},
			#[cfg(not(desktop))]
			Self::InstallOmp
			| Self::CheckOmpUpdates
			| Self::StopManagingOmp
			| Self::InstallOvnfs
			| Self::CheckOvnfsUpdates
			| Self::StopManagingOvnfs
			| Self::InstallAbkit
			| Self::CheckAbkitUpdates
			| Self::StopManagingAbkit => false,
			// A connected host running an older Tern.
			#[cfg(desktop)]
			Self::UpdateRemoteHost => hosts::update::any(app),
			#[cfg(not(desktop))]
			Self::UpdateRemoteHost => false,
			// A window that saves the hosts it adds (a browser tab has none).
			Self::ForgetHost => cfg!(native) && !app.session.is_ephemeral(),
			// A device that runs no programs of its own.
			Self::TryDemo => cfg!(all(unix, not(hosts))),
			// A machine that serves its sessions: macOS, Linux and Windows.
			Self::ConnectMobile => {
				cfg!(desktop)
			},
			// A local tab with a pane in a git checkout, while no send runs
			// (signed in for Stencil Cloud).
			#[cfg(desktop)]
			Self::SendToCloud => cfg!(cloud) && super::cloud::available(app),
			#[cfg(not(desktop))]
			Self::SendToCloud => false,
			#[cfg(desktop)]
			Self::BringBackFromCloud => cfg!(cloud) && super::cloud::back_unavailable(app).is_none(),
			#[cfg(not(desktop))]
			Self::BringBackFromCloud => false,
			// This machine's pane in a git checkout, signed in for Stencil
			// Cloud.
			#[cfg(desktop)]
			Self::CloudEnvironment => cfg!(cloud) && super::cloud_env::available(app),
			#[cfg(not(desktop))]
			Self::CloudEnvironment => false,
			// Where Cloud environment… is offered, while no send runs.
			#[cfg(desktop)]
			Self::SetUpCloudEnvironment => cfg!(cloud) && super::cloud::discover_available(app),
			#[cfg(not(desktop))]
			Self::SetUpCloudEnvironment => false,
			// Where this machine's processes can be read, or the current
			// session's host's daemon reads its own.
			Self::NewTaskManagerBlock => {
				stencil_procs::SUPPORTED
					|| !crate::session::hosts::on_this_machine(app.session.current_host())
			},
			// One process selected in a focused task-manager block.
			Self::ProfileProcess => super::procs::profile_target(app).is_some(),
			// A focused screen block driving its host.
			Self::ReleaseScreen => super::screen::controlled(app),
			// A focused screen block.
			Self::ScreenFullScreen => super::screen::focused(app),
			// A focused screen block whose pointer and keys go to its host.
			Self::ScreenGrab => super::screen::drives(app),
			// Where this machine runs git, or the current session's host's
			// daemon runs it.
			Self::NewGitBlock => {
				stencil_git::IN_PROCESS
					|| !crate::session::hosts::on_this_machine(app.session.current_host())
			},
			Self::NewFilesBlock => true,
			// The demo computer has no display to show.
			Self::NewScreenBlock => !app.session.on_demo(),
			// Windows that ask GitHub (not headless sessions, phones or
			// browser tabs).
			Self::ListPullRequests | Self::ListIssues | Self::ListActionsRuns => {
				super::github::available(app)
			},
			// As a git block, over a desktop window (the phone has no glimpses).
			Self::ReviewChanges => Self::NewGitBlock.available(app) && !super::phone::on(app),
			Self::ToggleTerminalGlimpse => {
				!super::phone::on(app) && !app.is_quick() && app.session.tab().is_some()
			},
			// Databases open on any host: new and opened ones ask for a path
			// on the current host; the recent list names this machine's.
			Self::NewMemoryDatabase
			| Self::NewDatabase
			| Self::OpenDatabase
			| Self::OpenDatabaseReadOnly => true,
			Self::OpenRecentDatabase => {
				crate::session::hosts::on_this_machine(app.session.current_host())
			},
			// A Markdown file block has focus (on any host).
			Self::OpenAsBoard => super::board::markdown_file(app).is_some(),
			Self::NewCanvasBlock | Self::OpenCanvas => crate::session::canvas::SUPPORTED,
			// Builds that offer the Workplane (`cfg(workplane)`, build.rs).
			Self::NewWorkplane => cfg!(workplane),
			Self::NewWindow => super::windows::can_open(app),
			// The quick terminal's focused block runs a program here.
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			Self::KeepQuick => super::quick::keeps(app),
			#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
			Self::KeepQuick => false,
			// A column to hide: tabs down the side.
			Self::Sidebar => vtabs::column(app),
			Self::AgentInspector => super::inspector_dock::supported(app),
			// The focused pane shows a chat with a prompt.
			Self::ReplyStart => app
				.session
				.focus_id()
				.and_then(|id| app.stage.grid(&app.ui, id))
				.is_some_and(stencil_termview::Grid::has_marks),
			// The focused pane has transcript text selected to quote into
			// its docked composer.
			Self::ReplyWithSelection => app
				.session
				.focus_id()
				.is_some_and(|id| super::composer::can_reply(app, id)),
			// The focused pane shows a command block with that to copy.
			Self::CopyCommand => has_command(app, CommandPart::Line),
			Self::CopyCommandOutput => has_command(app, CommandPart::Output),
			Self::CopyCommandAndOutput => has_command(app, CommandPart::Both),
			// The draft editor is open, or the focused pane's composer holds
			// a draft.
			Self::EditDraft => super::draft::available(app),
			// The focused chat shows a tray with cards.
			Self::FocusGlance => super::surface::has_glance(app),
			// A browser block to inspect.
			Self::InspectPage => super::browser::focused(app),
			// Only hosts that open the pet's window.
			Self::Clawdi => cfg!(any(target_os = "macos", target_os = "linux", windows)),
			// Only hosts that open the devtools' window, in builds with them.
			Self::Devtools => {
				cfg!(all(feature = "devtools", any(target_os = "macos", target_os = "linux", windows)))
			},
			Self::EditWidgets | Self::WidgetLook(_) => super::widgets::has_bar(app),
			// A bar with widgets to put away.
			Self::WidgetBar => super::widgets::hidden(app).is_some(),
			// The active tab runs an omp chat, in a desktop build.
			#[cfg(desktop)]
			Self::CopySessionLink => super::session_link::tab_pane(app).is_some(),
			#[cfg(not(desktop))]
			Self::CopySessionLink => false,
			// The focused pane runs a program in its daemon.
			Self::CopyPaneId => app
				.session
				.focus_id()
				.and_then(|id| app.session.pane(id))
				.is_some_and(|p| p.term.is_some()),
			Self::CopyTabId => app.session.tab().is_some(),
			Self::CopyWorkingDirectory => app.session.focused().and_then(working_directory).is_some(),
			// The devtools' meter.
			Self::Fps => cfg!(feature = "devtools"),
			// Not a browser tab, which keeps no reports; one performance
			// report at a time.
			#[cfg(native)]
			Self::ReportPerformance => super::report::performance_available(app),
			#[cfg(wasm)]
			Self::ReportPerformance | Self::ReportIssue => false,
			#[cfg(desktop)]
			Self::FilesUpload => super::files::ops::upload_dir(app, true).is_some(),
			#[cfg(not(desktop))]
			Self::FilesUpload => false,
			#[cfg(any(desktop, wasm))]
			Self::FilesDownload => super::files::ops::can_download(app),
			#[cfg(not(any(desktop, wasm)))]
			Self::FilesDownload => false,
			_ => true,
		}
	}

	/// Whether the command names the current state (the palette checks it).
	pub fn current(self, app: &Tern) -> bool {
		let s = &app.session;
		match self {
			Self::PipStashAll => s.pips_hidden(),
			Self::Tabs(tabs) => s.settings.tabs == tabs,
			Self::GroupTabs(by) => s.settings.tab_grouping == by,
			Self::SortTabs(by) => s.settings.tab_sorting == by,
			Self::PaneHeaders(heads) => s.settings.pane_headers == heads,
			Self::WidgetLook(look) => s.settings.widget_look == look,
			Self::Clawdi => s.settings.clawdi,
			#[cfg(feature = "devtools")]
			Self::Fps => stencil_devtools::fps::is_open(&app.ui),
			Self::Layout(layout) => s.settings.layout == layout,
			Self::Chat(chat) => s.settings.surface_chat == chat,
			Self::SurfaceHeadings(headings) => s.settings.surface_headings == headings,
			Self::SurfaceMdColors(colors) => s.settings.surface_md_colors == colors,
			Self::LockSession => s.is_locked(s.space),
			_ => false,
		}
	}

	/// Whether the command is destructive (the palette tints it).
	pub const fn danger(self) -> bool {
		matches!(self, Self::ClosePane | Self::CloseTab | Self::CloseSession | Self::Quit)
	}

	/// Runs the command and re-renders.
	pub fn run(self, app: &mut Tern) {
		let _span = tracing::trace_span!("ui_command", kind = self.id()).entered();
		// A plugin's `tern.override` may take it over (its `cx:command` runs
		// this built-in: the plugins are out of reach while it runs).
		if crate::plugins::override_command(app, self.id()) {
			return;
		}
		if matches!(
			self,
			Self::NewTab
				| Self::NewWindow
				| Self::NewShellBlock
				| Self::NewAgentBlock
				| Self::SplitRight
				| Self::SplitDown
				| Self::ClosePane
				| Self::CloseTab
				| Self::NextLayout
				| Self::Layout(_)
		) {
			tracing::debug!(kind = self.id(), "view operation requested");
		}
		menus::close(app);
		let s = &mut app.session;
		match self {
			Self::NewTab => s.new_tab(),
			Self::Carly => {
				super::carly::toggle(app);
				return;
			},
			Self::CarlyNewConversation => {
				super::carly::new_conversation(app);
				super::carly::summon(app);
				return;
			},
			Self::CarlyTasks => {
				super::prefs::open_carly_tasks(app, None);
				return;
			},
			Self::NewCarlyBlock => {
				super::carly::block::open(app);
				return;
			},
			Self::NewWindow => {
				palette::close(app);
				super::windows::request(app);
			},
			Self::KeepQuick => {
				palette::close(app);
				#[cfg(any(target_os = "macos", target_os = "linux", windows))]
				super::quick::keep(app);
			},
			Self::SwitchSession => {
				palette::toggle_scope(app, palette::Scope::Sessions);
				return;
			},
			Self::FindPane => {
				palette::toggle_scope(app, palette::Scope::Panes);
				return;
			},
			Self::ShowRunning => {
				palette::toggle_scope(app, palette::Scope::Running);
				return;
			},
			Self::NewSession => {
				s.new_space(None);
			},
			Self::RenameSession => {
				palette::close(app);
				let (space, anchor) = (app.session.space, super::sessions::anchor(app));
				menus::rename_session(app, space, anchor);
				return;
			},
			Self::SetSessionStartFolder => {
				if self.available(app) {
					let (space, anchor) = (app.session.space, super::sessions::anchor(app));
					palette::close(app);
					menus::edit_session_start_folder(app, space, anchor);
				}
				return;
			},
			Self::LockSession => {
				super::guard::toggle_lock(app);
				return;
			},
			Self::CloseSession => {
				let space = s.space;
				super::guard::close(app, super::guard::Target::Space(space));
				return;
			},
			Self::NewShellBlock => s.new_block(BlockKind::Shell),
			Self::ToggleTerminalGlimpse => {
				if self.available(app) {
					super::glimpse::toggle_terminal(app);
				}
				return;
			},
			Self::NewAgentBlock => s.new_block(BlockKind::Agent),
			Self::NewBrowserBlock => {
				super::browser::open(app, "");
				return;
			},
			Self::NewDatabase => {
				palette::close(app);
				super::sqlite::new_database(app);
				return;
			},
			Self::NewMemoryDatabase => {
				super::sqlite::new_memory(app);
				return;
			},
			Self::OpenDatabase | Self::OpenDatabaseReadOnly => {
				palette::close(app);
				super::sqlite::open_dialog(app, self == Self::OpenDatabaseReadOnly);
				return;
			},
			Self::OpenRecentDatabase => {
				palette::close(app);
				super::sqlite::open_recent(app);
				return;
			},
			Self::NewNotebook => {
				palette::close(app);
				super::notebook::new_notebook(app);
				return;
			},
			Self::OpenNotebook => {
				palette::close(app);
				super::notebook::open_dialog(app);
				return;
			},
			Self::NewBoardBlock => {
				// Another host's block opens once its hub answered.
				palette::close(app);
				super::board::open(app);
				return;
			},
			Self::OpenBoard => {
				palette::close(app);
				super::board::open_dialog(app);
				return;
			},
			Self::OpenAsBoard => {
				super::board::open_focused_file(app);
				return;
			},
			Self::NewCanvasBlock => {
				palette::close(app);
				super::canvas::open(app);
				return;
			},
			Self::NewWorkplane => {
				// A key or a plugin runs it unlisted: only where it's offered.
				if cfg!(workplane) {
					super::workplane::open(app);
				}
				return;
			},
			Self::OpenCanvas => {
				palette::close(app);
				super::canvas::open_dialog(app);
				return;
			},
			Self::NewTaskManagerBlock => {
				super::procs::open(app);
				return;
			},
			Self::ProfileProcess => {
				if let Some((host, pid, name)) = super::procs::profile_target(app) {
					super::profiler::record(app, host, pid, &name);
				}
				return;
			},
			Self::NewScreenBlock => {
				super::screen::open(app);
				return;
			},
			Self::ReleaseScreen => {
				super::screen::release_control(app);
				return;
			},
			Self::ScreenFullScreen => {
				super::screen::toggle_focused_full(app);
				return;
			},
			Self::ScreenGrab => {
				super::screen::toggle_focused_grab(app);
				return;
			},
			Self::NewGitBlock => {
				super::git::open(app);
				return;
			},
			Self::NewFilesBlock => {
				super::explorer::open(app);
				return;
			},
			Self::ListPullRequests => {
				super::github::list(app, crate::github::Page::Pulls);
				return;
			},
			Self::ListIssues => {
				super::github::list(app, crate::github::Page::Issues);
				return;
			},
			Self::ListActionsRuns => {
				super::github::list(app, crate::github::Page::Runs);
				return;
			},
			Self::ReviewChanges => {
				super::git::review::toggle(app);
				return;
			},
			Self::OpenUrlInSplit => {
				let url = super::browser::offered(app).unwrap_or_default();
				super::browser::open(app, &url);
				return;
			},
			Self::FocusAddress => {
				if super::file::focused(app).is_some() {
					super::file::command(app, self);
				} else {
					super::browser::focus_field(app);
				}
				return;
			},
			Self::InspectPage => {
				super::browser::inspect(app);
				return;
			},
			Self::SplitRight => s.split(Axis::Row),
			Self::SplitDown => s.split(Axis::Column),
			Self::ClosePane => {
				super::guard::close_focused(app);
				return;
			},
			Self::CloseTab => {
				let tab = s.tab().map(|t| super::guard::Target::Tab(t.id));
				// Tabs picked together close together.
				if !super::tabbar::close_picked(app) {
					super::guard::close_or_window(app, tab);
				}
				return;
			},
			Self::BroadcastInput => {
				if super::broadcast::available(app) {
					app.session.toggle_broadcast();
				}
			},
			Self::Zoom => {
				if super::pip::focused(app) {
					super::pip::toggle_expand(app);
					return;
				}
				app.session.toggle_zoom();
			},
			Self::Pip => {
				super::pip::toggle(app);
				return;
			},
			Self::PipDock(dir) => {
				super::pip::dock_focused(app, Some(dir));
				return;
			},
			Self::PipCorner(corner) => {
				super::pip::to_corner(app, corner);
				return;
			},
			Self::PipStashAll => {
				super::pip::stash_all(app);
				return;
			},
			Self::PipOver => {
				picker::open_pip_over(app);
				return;
			},
			Self::NewBrowserPip => {
				super::pip::new_browser(app, "");
				return;
			},
			Self::OpenUrlInPip => {
				let url = super::browser::offered(app).unwrap_or_default();
				super::pip::new_browser(app, &url);
				return;
			},
			Self::Equalize => {
				let floor = super::stage::floor(app);
				app.session.by_hand(|s| {
					if let Some(id) = s.tab().map(|t| t.id) {
						s.equalize(id, floor);
					}
				});
			},
			Self::GrowPane | Self::ShrinkPane => {
				let floor = super::stage::floor(app);
				app.session
					.by_hand(|s| s.grow_focused(self == Self::GrowPane, floor));
			},
			Self::SizePane(share) => {
				let floor = super::stage::floor(app);
				app.session.by_hand(|s| s.size_focused(share, floor));
			},
			Self::NextPane => s.focus_cycle(1),
			Self::PrevPane => s.focus_cycle(-1),
			Self::NextTab | Self::PrevTab => {
				let step = if self == Self::NextTab { 1 } else { -1 };
				super::stage::head(app, step);
				vtabs::cycle(app, step, false);
			},
			Self::NextTabAcross | Self::PrevTabAcross => {
				let step = if self == Self::NextTabAcross { 1 } else { -1 };
				super::stage::head(app, step);
				vtabs::cycle(app, step, true);
			},
			Self::MoveTabRight => s.move_tab(1),
			Self::MoveTabLeft => s.move_tab(-1),
			Self::MoveSessionUp => {
				let space = s.space;
				s.move_space(space, -1);
			},
			Self::MoveSessionDown => {
				let space = s.space;
				s.move_space(space, 1);
			},
			Self::CollapseAllSessions | Self::ExpandAllSessions => {
				let groups = vtabs::keys(app);
				app.session
					.fold_groups(&groups, self == Self::CollapseAllSessions);
			},
			Self::Rename => {
				palette::close(app);
				menus::rename(app);
				return;
			},
			// The composer's text, else the grid's.
			Self::SelectAll => {
				palette::close(app);
				select_all(app);
				return;
			},
			Self::Copy => {
				if super::surface::doc_editing(app) {
					app.ui
						.handle_input(stencil_ui::InputEvent::Command(stencil_ui::EditCommand::Copy));
				} else if let Some(id) = app.session.focus_id() {
					super::keys::copy_or_forward(app, id);
				}
				return;
			},
			// The clipboard is read on the host side (`Doc::sync`).
			Self::Paste => app.input.paste = Some(super::Paste::Pane),
			Self::PasteSelection => {
				let text = s
					.focused()
					.and_then(|p| p.term.as_ref())
					.and_then(|t| t.screen().selection_text())
					.filter(|t| !t.is_empty());
				if let (Some(text), Some(pane)) = (text, s.focus_id()) {
					super::ask::paste(app, pane, &text, Vec::new());
				}
			},
			Self::Find => {
				palette::close(app);
				// Find again where a find already has the keyboard widens it
				// to the project.
				if super::search::has_focus(app) {
					super::search::open(app, None);
					return;
				}
				if find::has_focus(app) {
					find::widen(app);
					return;
				}
				find::run(app);
				return;
			},
			Self::LineUp => scroll(app, Scroll::Lines(1)),
			Self::LineDown => scroll(app, Scroll::Lines(-1)),
			Self::PageUp => scroll(app, Scroll::Pages(1)),
			Self::PageDown => scroll(app, Scroll::Pages(-1)),
			Self::ScrollTop => scroll(app, Scroll::Top),
			Self::ScrollBottom => scroll(app, Scroll::Bottom),
			Self::PromptUp | Self::PromptDown => {
				let delta = if self == Self::PromptUp { -1 } else { 1 };
				jump_prompt(app, delta);
				return;
			},
			Self::ReplyStart => {
				jump_reply(app);
				return;
			},
			Self::ReplyWithSelection => {
				palette::close(app);
				if let Some(id) = app.session.focus_id()
					&& let Some(quoted) = super::composer::reply_quote(app, id)
				{
					super::composer::reply(app, id, &quoted);
				}
				return;
			},
			Self::EditDraft => {
				palette::close(app);
				super::draft::toggle(app);
				return;
			},
			Self::FocusGlance => {
				palette::close(app);
				super::surface::focus_glance(app);
				return;
			},
			Self::OpenScrollback => open_scrollback(app),
			Self::CopyCommand => {
				copy_command(app, CommandPart::Line);
				return;
			},
			Self::CopyCommandOutput => {
				copy_command(app, CommandPart::Output);
				return;
			},
			Self::CopyCommandAndOutput => {
				match app.menus.pressed_command() {
					Some((id, command)) => copy_command_of(app, id, &command),
					None => copy_command(app, CommandPart::Both),
				}
				return;
			},
			Self::FoldOutput => {
				fold_output(app);
				return;
			},
			Self::Clear => {
				if let Some(id) = s.focus_id() {
					// The phone asks first, naming what goes.
					if super::phone::on(app) {
						palette::close(app);
						super::term_run::confirm_clear(app, id);
						return;
					}
					app.session.clear(id);
				}
			},
			Self::Restart => {
				if let Some(id) = s.focus_id() {
					s.restart(id);
				}
			},
			Self::FontUp => super::zoom::step_font(app, Some(1)),
			Self::FontDown => super::zoom::step_font(app, Some(-1)),
			Self::FontReset => super::zoom::step_font(app, None),
			Self::Theme => {
				palette::close(app);
				theme_picker::open(app);
				return;
			},
			Self::AdjustColors => {
				super::hud::open_colors(app);
				return;
			},
			Self::ResetColors => super::colors::reset(app),
			Self::Opacity => {
				super::hud::open(app, super::hud::Knob::Opacity);
				return;
			},
			Self::Blur => {
				super::hud::open(app, super::hud::Knob::Blur);
				return;
			},
			Self::Gaps => {
				super::hud::open(app, super::hud::Knob::PaneGap);
				return;
			},
			Self::ToggleAppearance => {
				let pref = if app.dark_slot() {
					ThemePref::Light
				} else {
					ThemePref::Dark
				};
				app.session.set_appearance(pref);
			},
			Self::CopyOnSelect => s.toggle_copy_on_select(),
			Self::NativeSurfaces => s.toggle_native_surfaces(),
			Self::SurfaceHeadings(headings) => s.set_surface_headings(headings),
			Self::SurfaceMdColors(colors) => s.set_surface_md_colors(colors),
			Self::SurfaceDiffs => s.toggle_surface_diffs(),
			Self::FoldWork => s.toggle_surface_fold_work(),
			Self::FoldThinking => s.toggle_surface_fold_thinking(),
			Self::ComposerText => s.toggle_composer_text(),
			Self::Chat(chat) => s.set_surface_chat(chat),
			Self::NativePrompt => s.toggle_native_prompt(),
			Self::PromptStyle => {
				prefs::open(app, Some(prefs::Page::Terminal));
				return;
			},
			Self::PromptPart(part) => s.set_prompt_parts(part.next(&s.settings.prompt_config())),
			Self::PromptCollapse => {
				let mut parts = s.settings.prompt_parts.clone();
				parts.collapse = !parts.collapse;
				s.set_prompt_parts(parts);
			},
			Self::PromptSegments => {
				prefs::open_prompt_segments(app);
				return;
			},
			Self::NextLayout => s.set_layout(s.settings.layout.next()),
			Self::Layout(layout) => s.set_layout(layout),
			Self::OpenConfig => open_config(app),
			Self::ReloadConfig => {
				s.reload_settings();
				#[cfg(desktop)]
				super::background::reload(app);
				super::keys::apply(app);
				stencil_kit::toast(
					&mut app.ui,
					&stencil_i18n::tr!("core.command_feedback.reloaded_settings"),
					"settings.json",
				);
			},
			Self::ReloadPlugins => {
				s.reload_plugins();
				crate::plugins::reload(app);
			},
			Self::OpenLogs => {
				palette::close(app);
				open_logs(app);
				return;
			},
			Self::OpenAppData => {
				palette::close(app);
				open_app_data(app);
				return;
			},
			Self::OpenSyntaxesFolder => {
				palette::close(app);
				#[cfg(native)]
				open_syntaxes_folder(app);
				return;
			},
			Self::Quit => super::windows::quit::ask(app),
			Self::Inbox => {
				super::inbox::shortcut(app);
				return;
			},
			Self::PeekNextWaiting => {
				super::inbox::peek_next_waiting(app);
				return;
			},
			Self::ClearInbox => {
				super::inbox::clear_all(app);
				return;
			},
			Self::Peek => {
				super::peek::toggle_peek(app);
				return;
			},
			Self::ParkPane => {
				palette::close(app);
				super::park::park_focused(app);
				return;
			},
			Self::ParkedPanes => {
				palette::close(app);
				super::park::raise(app);
				return;
			},
			Self::MissionControl => {
				super::peek::toggle_mission(app);
				return;
			},
			Self::ToggleTabOrientation => {
				palette::close(app);
				vtabs::toggle(app);
				return;
			},
			Self::Tabs(tabs) => {
				palette::close(app);
				if app.session.settings.tabs != tabs {
					vtabs::toggle(app);
				}
				return;
			},
			Self::GroupTabs(by) => {
				palette::close(app);
				vtabs::group_by(app, by);
				return;
			},
			Self::SortTabs(by) => {
				palette::close(app);
				vtabs::sort_by(app, by);
				return;
			},
			Self::Sidebar => {
				palette::close(app);
				super::sidebar::toggle(app);
			},
			Self::ShowPreviousTab => {
				s.show_previous_tab();
			},
			Self::TidyTabTitle => {
				if let Some((name, before)) = s.tidy_tab_title() {
					let sub = stencil_i18n::tr!(
						"core.command_feedback.was_before_rename_to_undo",
						before = &before,
					);
					let title =
						stencil_i18n::tr!("core.command_feedback.tab_is_now_name", name = &name,);
					stencil_kit::toast(&mut app.ui, &title, &sub);
				}
			},
			Self::CopySessionLink => {
				palette::close(app);
				#[cfg(desktop)]
				super::session_link::copy(app);
			},
			Self::CopyPaneId => {
				palette::close(app);
				if let Some(id) = app.session.focus_id() {
					copy_id(app, id, &stencil_i18n::tr!("core.command_feedback.copied_pane_id"));
				}
			},
			Self::CopyTabId => {
				palette::close(app);
				if let Some(id) = app.session.tab().map(|tab| tab.id) {
					copy_tab_id(app, id);
				}
			},
			Self::CopyWorkingDirectory => {
				palette::close(app);
				if let Some(id) = app.session.focus_id() {
					copy_working_directory(app, id);
				}
			},
			Self::RecordPane => {
				palette::close(app);
				super::record::toggle_focused(app);
				return;
			},
			Self::HibernatePane => {
				if let Some(id) = s.focus_id() {
					s.hibernate_pane(id);
				}
			},
			Self::WakePane => {
				if let Some(id) = s.focus_id() {
					s.wake_pane(id);
				}
			},
			Self::ToggleKeepAwake => {
				if let Some((id, on)) = s.focused().map(|p| (p.id, !p.keep_awake)) {
					s.set_keep_awake(id, on);
				}
			},
			Self::PaneHeaders(heads) => s.set_pane_headers(heads),
			Self::WidgetLook(look) => s.set_widget_look(look),
			Self::WidgetBar => {
				palette::close(app);
				super::widgets::toggle(app);
			},
			Self::EditWidgets => {
				palette::close(app);
				super::widgets::edit(app);
			},
			Self::InterfaceStyle => {
				picker::open_style(app);
				return;
			},
			Self::ChangeLanguage => {
				picker::open_language(app);
				return;
			},
			Self::GotoDirectory => {
				picker::open_browse(app, picker::Browse::Goto);
				return;
			},
			Self::InsertPath => {
				picker::open_browse(app, picker::Browse::Insert);
				return;
			},
			Self::Files => {
				palette::close(app);
				super::files::toggle(app);
				return;
			},
			Self::AgentInspector => {
				palette::close(app);
				super::inspector_dock::toggle(app);
				return;
			},
			Self::FocusFiles => {
				palette::close(app);
				super::files::focus(app);
				return;
			},
			Self::FocusFileTree => {
				palette::close(app);
				super::files::focus_on(app, crate::filetree::FilesTab::Files);
				return;
			},
			Self::FocusChanges => {
				palette::close(app);
				super::files::focus_on(app, crate::filetree::FilesTab::Changes);
				return;
			},
			Self::FocusBranches => {
				palette::close(app);
				super::files::focus_on(app, crate::filetree::FilesTab::Refs);
				return;
			},
			Self::FocusTabs => {
				palette::close(app);
				super::tabbar::focus_tabs(app);
				return;
			},
			Self::RevealActiveFile => {
				palette::close(app);
				super::files::reveal_active(app, true);
				return;
			},
			Self::RevealCwd => {
				palette::close(app);
				super::files::reveal_cwd(app);
				return;
			},
			Self::FilesPin => {
				palette::close(app);
				super::files::set_open(app, true);
				super::files::toggle_pin(app);
				return;
			},
			Self::OpenFolder => {
				palette::close(app);
				super::files::open_folder(app);
				return;
			},
			Self::FilesUpload => {
				palette::close(app);
				#[cfg(desktop)]
				super::files::ops::upload_files(app, true);
				return;
			},
			Self::FilesDownload => {
				palette::close(app);
				#[cfg(any(desktop, wasm))]
				super::files::ops::download(app);
				return;
			},
			Self::FilesFilter => {
				palette::close(app);
				super::files::set_open(app, true);
				app.render();
				super::files::input::open_filter(app);
				return;
			},
			Self::FilesCollapseAll => {
				palette::close(app);
				super::files::collapse_all(app);
				return;
			},
			Self::FilesToggleHidden => {
				s.settings.file_tree.hidden = !s.settings.file_tree.hidden;
				s.save_settings();
			},
			Self::MovePane(dir) => {
				s.move_focused(dir);
			},
			Self::MovePaneToTab => {
				picker::open_move(app);
				return;
			},
			Self::MovePaneToSession => {
				picker::open_move_to_session(app);
				return;
			},
			Self::MovePaneToWindow => {
				if let Some(pane) = app.session.focus_id() {
					picker::open_move_to_window(app, super::windows::Moving::Pane(pane));
				}
				return;
			},
			Self::MoveTabToWindow => {
				if let Some(tab) = app.session.tab().map(|t| t.id) {
					picker::open_move_to_window(app, super::windows::Moving::Tab(tab));
				}
				return;
			},
			Self::SwitchHostWindow => {
				#[cfg(native)]
				picker::open_host_windows(app, app.session.current_host());
				return;
			},
			Self::SwitchHost => {
				hosts::open_pick(app, hosts::Pick::Switch);
				return;
			},
			Self::AddRemoteHost => {
				hosts::open_dialog(app, "");
				return;
			},
			Self::TryDemo => {
				#[cfg(unix)]
				match app.session.open_demo() {
					Ok(_) => super::tour::start(app),
					Err(error) => stencil_kit::toast_level(
						&mut app.ui,
						stencil_kit::ToastLevel::Error,
						&stencil_i18n::tr!("core.commands.could_not_open_the_demo"),
						&error,
					),
				}
				app.render();
				return;
			},
			Self::ConnectMobile => {
				#[cfg(desktop)]
				super::pair::open(app);
				return;
			},
			Self::NewSessionOnHost => {
				hosts::open_pick(app, hosts::Pick::NewSession);
				return;
			},
			Self::DisconnectHost => {
				hosts::open_pick(app, hosts::Pick::Disconnect);
				return;
			},
			Self::ForgetHost => {
				hosts::open_pick(app, hosts::Pick::Forget);
				return;
			},
			Self::UpdateRemoteHost => {
				hosts::open_pick(app, hosts::Pick::Update);
				return;
			},
			Self::SendToCloud => {
				palette::close(app);
				#[cfg(desktop)]
				super::cloud::start(app);
				return;
			},
			Self::BringBackFromCloud => {
				palette::close(app);
				#[cfg(desktop)]
				super::cloud::bring_back(app);
				return;
			},
			Self::CloudEnvironment => {
				palette::close(app);
				#[cfg(desktop)]
				super::cloud_env::open(app);
				return;
			},
			Self::SetUpCloudEnvironment => {
				palette::close(app);
				#[cfg(desktop)]
				super::cloud::set_up(app);
				return;
			},
			Self::Preferences => {
				prefs::toggle(app);
				return;
			},
			Self::KeyboardShortcuts => {
				super::shortcuts::toggle(app);
				return;
			},
			Self::Clawdi => s.set_clawdi(!s.settings.clawdi),
			Self::Fps => {
				#[cfg(feature = "devtools")]
				stencil_devtools::fps::toggle(&mut app.ui);
				return;
			},
			Self::Devtools => {
				#[cfg(all(feature = "devtools", native))]
				stencil_devtools::toggle(&app.ui);
				return;
			},
			Self::Screenshot => {
				screenshot(app);
				return;
			},
			Self::ShowCommands => {
				palette::toggle_scope(app, palette::Scope::Commands);
				return;
			},
			Self::OpenFile => {
				palette::open_scope(app, palette::Scope::Files);
				return;
			},
			Self::SearchProject => {
				super::search::open(app, None);
				return;
			},
			Self::ReplaceInProject => {
				super::search::open_replace(app);
				return;
			},
			Self::SearchFolder => {
				super::search::open_here(app);
				return;
			},
			Self::FormatDocument => {
				palette::close(app);
				// The language server formats first when enabled; the external
				// formatter (rustfmt, prettier, …) is the fallback.
				if !super::file::request_format(app)
					&& let Some(id) = super::file::focused(app)
				{
					super::file::format_document(app, id);
				}
				return;
			},
			Self::FormatSelection => {
				palette::close(app);
				if let Some(id) = super::file::focused(app) {
					super::file::format_selection(app, id);
				}
				return;
			},
			Self::ToggleFormatOnSave => {
				palette::close(app);
				let next = !app.session.settings.files.format_on_save;
				app.session.settings.files.format_on_save = next;
				app.session.save_settings();
				stencil_kit::toast(
					&mut app.ui,
					if next {
						"Format on save enabled"
					} else {
						"Format on save disabled"
					},
					"",
				);
				return;
			},
			Self::DocumentSymbols => {
				palette::open_scope(app, palette::Scope::Symbols);
				return;
			},
			Self::WorkspaceSymbols => {
				palette::open_scope(app, palette::Scope::WorkspaceSymbols);
				return;
			},
			Self::NewNote => {
				palette::close(app);
				super::file::new_note(app);
				return;
			},
			Self::ReleaseNotes => {
				palette::close(app);
				if let Some(notes) =
					crate::changelog::releases(crate::changelog::CHANGELOG, crate::VERSION)
				{
					let _ = super::file::seeded_note(app, notes);
				}
				return;
			},
			Self::MacosPermissions => {
				palette::close(app);
				#[cfg(target_os = "macos")]
				super::permissions::open(app);
				return;
			},
			Self::Help => {
				palette::close(app);
				app.system.open_url(DOCS_URL);
				return;
			},
			Self::OpenManual => {
				palette::close(app);
				#[cfg(desktop)]
				super::manual::open(app, None, None, super::file::Where::Default);
				return;
			},
			Self::SearchManual => {
				palette::open_scope(app, palette::Scope::Manual);
				return;
			},
			Self::ReportPerformance => {
				palette::close(app);
				#[cfg(native)]
				super::report::performance(app);
				return;
			},
			Self::ReportIssue => {
				palette::close(app);
				#[cfg(native)]
				super::report::feedback(app);
				return;
			},
			Self::SessionNote => {
				palette::close(app);
				if app.session.session_note().is_some() {
					app.render();
				}
				return;
			},
			Self::PaneNote => {
				palette::close(app);
				if app.session.pane_note().is_some() {
					app.render();
				}
				return;
			},
			Self::ReopenClosedTab => {
				palette::close(app);
				app.session.reopen_closed_tab(None);
			},
			Self::ReopenNote => {
				palette::close(app);
				if !super::canvas::reopen_last(app) {
					super::file::reopen_last_note(app);
				}
				return;
			},
			Self::Save => {
				palette::close(app);
				if let Some(id) = super::git::editor::focused_editing_block(app) {
					super::git::editor::save(app, id, false);
				} else {
					super::file::command(app, self);
				}
				return;
			},
			Self::SaveAs
			| Self::Revert
			| Self::ToggleSource
			| Self::GoToLine
			| Self::ToggleWrap
			| Self::ToggleStickyScroll
			| Self::DownloadGrammar
			| Self::InsertSnippet
			| Self::NavigateBack
			| Self::NavigateForward
			| Self::ToggleGitChanges
			| Self::ToggleGitBlame
			| Self::ToggleGitBlameGutter
			| Self::ToggleMinimap
			| Self::ToggleFontLigatures
			| Self::CycleLineNumberMode
			| Self::CycleWhitespaceMode
			| Self::NextChange
			| Self::PrevChange
			| Self::FoldAll
			| Self::UnfoldAll
			| Self::ReopenWithEncoding
			| Self::LineEndings
			| Self::BrowseFolder
			| Self::RevealFile
			| Self::OpenFileOutside
			| Self::CopyFilePath
			| Self::CopyRelativePath
			| Self::ToggleLsp
			| Self::RestartLsp
			| Self::LspGoToDefinition
			| Self::LspGoToTypeDefinition
			| Self::LspGoToImplementation
			| Self::LspFindReferences
			| Self::LspRenameSymbol
			| Self::LspCodeActions
			| Self::LspHover
			| Self::LspNextDiagnostic
			| Self::LspPrevDiagnostic
			| Self::LspTriggerCompletion => {
				palette::close(app);
				super::file::command(app, self);
				return;
			},
			Self::ToggleVimMode => {
				palette::close(app);
				super::file::toggle_vim_mode(app);
				return;
			},
			// A file block's selection, or a git diff's.
			Self::SendSelectionToAgent => {
				palette::close(app);
				super::file::send::send(app);
				return;
			},
			Self::CommentOnSelection => {
				palette::close(app);
				super::file::comments::comment(app);
				return;
			},
			Self::SendCommentsToAgent => {
				palette::close(app);
				super::file::comments::send(app);
				return;
			},
			Self::InlineAiEdit => {
				palette::close(app);
				super::file::inline_ai::open(app);
				return;
			},
			Self::ToggleEditPredictions => {
				palette::close(app);
				super::file::predict::toggle(app);
				return;
			},
			Self::TriggerEditPrediction => {
				palette::close(app);
				super::file::predict::trigger_now(app);
				return;
			},
			Self::SignIn => {
				palette::close(app);
				super::account::sign_in(app);
				return;
			},
			Self::SignOut => {
				palette::close(app);
				super::account::sign_out(app);
				return;
			},
			Self::RestartSessionDaemon => {
				palette::close(app);
				#[cfg(native)]
				super::daemon::restart(app);
				return;
			},
			Self::InstallOmp
			| Self::CheckOmpUpdates
			| Self::StopManagingOmp
			| Self::InstallOvnfs
			| Self::CheckOvnfsUpdates
			| Self::StopManagingOvnfs
			| Self::InstallAbkit
			| Self::CheckAbkitUpdates
			| Self::StopManagingAbkit => {
				palette::close(app);
				#[cfg(desktop)]
				match self {
					Self::InstallOmp | Self::InstallOvnfs | Self::InstallAbkit => {
						super::managed::install(app, self.tool());
					},
					Self::CheckOmpUpdates | Self::CheckOvnfsUpdates | Self::CheckAbkitUpdates => {
						super::managed::check(app, self.tool());
					},
					_ => super::managed::stop(app, self.tool()),
				}
			},
			Self::CheckForUpdates
			| Self::RestartToUpdate
			| Self::GoBackToPreviousVersion
			| Self::RestartTern => {
				palette::close(app);
				#[cfg(desktop)]
				match self {
					Self::RestartToUpdate => super::update::restart(app),
					Self::GoBackToPreviousVersion => super::update::go_back(app),
					Self::RestartTern => super::update::relaunch(app),
					_ => super::update::check(app),
				}
			},
		}
		app.render();
	}
}

/// Takes a framed screenshot of the window ([`super::screenshot`]).
#[cfg(native)]
fn screenshot(app: &mut Tern) {
	super::screenshot::take(app);
	app.render();
}

/// A browser tab cannot read its canvas back: says so.
#[cfg(wasm)]
fn screenshot(app: &mut Tern) {
	stencil_kit::toast_level(
		&mut app.ui,
		stencil_kit::ToastLevel::Info,
		&stencil_i18n::tr!("core.command_feedback.screenshots_need_the_tern_app"),
		&stencil_i18n::tr!("core.command_feedback.a_browser_tab_cannot_read_its_window_back"),
	);
}

/// Scrolls the focused pane's view through its grid (surface blocks count
/// by the pixel).
fn scroll(app: &mut Tern, by: Scroll) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let Some(handle) = app.stage.grid_handle(id) else {
		return;
	};
	let Tern { ui, session, .. } = app;
	let Some(term) = session.pane_mut(id).and_then(Pane::navigable_mut) else {
		return;
	};
	let page = i32::from(term.screen().rows().saturating_sub(1).max(1));
	handle.with_term(ui, Some(term), |grid, ui, term| {
		let Some(term) = term else { return };
		match by {
			Scroll::Lines(n) => grid.scroll_by(ui, term, n),
			Scroll::Pages(n) => grid.scroll_by(ui, term, n.saturating_mul(page)),
			Scroll::Top => grid.scroll_by(ui, term, i32::MAX),
			Scroll::Bottom => grid.scroll_to_end(ui, term),
		}
	});
}

/// Scrolls the focused pane `delta` prompts (shell integration marks).
fn jump_prompt(app: &mut Tern, delta: i32) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let Some(handle) = app.stage.grid_handle(id) else {
		return;
	};
	let Tern { ui, session, .. } = app;
	if let Some(term) = session.pane_mut(id).and_then(Pane::navigable_mut) {
		handle.with_term(ui, Some(term), |grid, ui, term| {
			if let Some(term) = term {
				grid.scroll_to_prompt(ui, term, delta);
			}
		});
	}
}

/// Scrolls the focused pane's chat to the start of the reply above its
/// view ([`stencil_termview::Grid::scroll_to_reply`]).
fn jump_reply(app: &mut Tern) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let Some(handle) = app.stage.grid_handle(id) else {
		return;
	};
	let Tern { ui, session, .. } = app;
	if let Some(term) = session.pane_mut(id).and_then(Pane::navigable_mut) {
		handle.with_term(ui, Some(term), |grid, ui, term| {
			if let Some(term) = term {
				grid.scroll_to_reply(ui, term);
			}
		});
	}
}

/// Whether the focused pane shows a command block with `part` to copy
/// ([`stencil_termview::Grid::has_command`]). Its blocks stay drawn when its
/// screen is gone, as after a restart that failed: nothing to copy from then.
fn has_command(app: &Tern, part: CommandPart) -> bool {
	app.session
		.focused()
		.filter(|pane| pane.term.is_some() || pane.ended.is_some())
		.and_then(|pane| app.stage.grid(&app.ui, pane.id))
		.is_some_and(|grid| grid.has_command(part))
}

/// Copies `part` of the focused pane's command block in view, also once its
/// shell ended ([`stencil_termview::Grid::copy_command`]).
fn copy_command(app: &mut Tern, part: CommandPart) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let Some(handle) = app.stage.grid_handle(id) else {
		return;
	};
	let Tern { ui, session, .. } = app;
	let pane = session.pane_mut(id);
	if let Some(term) = pane.and_then(|p| p.term.as_mut().or(p.ended.as_mut())) {
		handle.with_term(ui, Some(term), |grid, ui, term| {
			if let Some(term) = term {
				grid.copy_command(ui, term, part);
			}
		});
	}
}

/// Copies the line and output of pane `id`'s `command`, also once its shell
/// ended ([`stencil_termview::GridMenu::command`]).
fn copy_command_of(app: &mut Tern, id: u64, command: &Arc<PromptBar>) {
	let Some(handle) = app.stage.grid_handle(id) else {
		return;
	};
	let Tern { ui, session, .. } = app;
	let pane = session.pane_mut(id);
	if let Some(term) = pane.and_then(|p| p.term.as_mut().or(p.ended.as_mut())) {
		handle.with_term(ui, Some(term), |grid, ui, term| {
			if let Some(term) = term {
				grid.copy_command_of(ui, term, command);
			}
		});
	}
}

/// Folds or unfolds the command output at the focused pane's view, also once
/// its shell ended ([`stencil_termview::Grid::toggle_fold`]).
fn fold_output(app: &mut Tern) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let Some(handle) = app.stage.grid_handle(id) else {
		return;
	};
	let Tern { ui, session, .. } = app;
	let pane = session.pane_mut(id);
	if let Some(term) = pane.and_then(|p| p.term.as_mut().or(p.ended.as_mut())) {
		handle.with_term(ui, Some(term), |grid, ui, term| {
			if let Some(term) = term {
				grid.toggle_fold(ui, term);
			}
		});
	}
}

/// Writes command output a pane's scrollback keeps only in part (the
/// whole of it, [`stencil_termview::TermAction::Output`]) to a
/// temporary file and opens it in the external editor.
#[cfg(native)]
pub(crate) fn open_output(app: &mut Tern, pane: u64, text: String) {
	let path = std::env::temp_dir().join(format!(
		"tern-output-{}-{pane}-{}.txt",
		std::process::id(),
		jiff::Timestamp::now().as_millisecond()
	));
	match std::fs::write(&path, text) {
		#[cfg(desktop)]
		Ok(()) if !app.session.settings.git.external_editor.trim().is_empty() => {
			let line = app.session.settings.git.external_editor.clone();
			super::git::menus::spawn_line(app, &line, &path, &stencil_i18n::tr!("git.menus.editor"));
		},
		Ok(()) => app.system.open_path(path),
		Err(error) => stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Error,
			&stencil_i18n::tr!("core.command_feedback.could_not_write_the_command_s_output"),
			&error.to_string(),
		),
	}
}

/// A browser tab has no files or editors: says so.
#[cfg(wasm)]
pub(crate) fn open_output(app: &mut Tern, _pane: u64, _text: String) {
	stencil_kit::toast_level(
		&mut app.ui,
		stencil_kit::ToastLevel::Info,
		&stencil_i18n::tr!("core.command_feedback.the_whole_output_needs_the_tern_app"),
		&stencil_i18n::tr!("core.command_feedback.a_browser_tab_has_no_editor_to_open_it"),
	);
}

/// Opens a local text snapshot of the focused terminal in the chosen editor.
#[cfg(native)]
fn open_scrollback(app: &mut Tern) {
	let Some(pane) = app.session.focused() else {
		return;
	};
	let Some(term) = pane.navigable() else {
		return;
	};
	let origin = pane.id;
	let text = term.screen().scrollback_text();
	// A client without a session of its own shows no local blocks: opening
	// one there would leave the remote terminal for the welcome page.
	let target = if super::phone::hostless(app) {
		settings::ScrollbackTarget::External
	} else {
		app.session.settings.scrollback_target
	};
	let open_files: stencil_hash::HashSet<_> = app
		.session
		.panes
		.iter()
		.filter_map(|pane| pane.file())
		.filter(|block| block.file.host == crate::session::hosts::LOCAL)
		.map(|block| block.file.path.clone())
		.collect();
	#[cfg(desktop)]
	let mut external_editor = app.session.settings.git.external_editor.clone();
	let (tx, rx) = flume::bounded(1);
	let wake = app.ui.receive(app.stage.root(), rx, move |doc, result| {
		#[cfg(desktop)]
		let external_editor = std::mem::take(&mut external_editor);
		super::defer(doc, move |app| {
			finish_scrollback(
				app,
				origin,
				target,
				result,
				#[cfg(desktop)]
				&external_editor,
			);
		});
	});
	if let Err(error) = stencil_thread::blocking::run(stencil_thread::Qos::User, move || {
		if tx.send(scrollback_snapshot(&text, &open_files)).is_ok() {
			wake.wake();
		}
	}) {
		scrollback_failed(app, &error);
	}
}

#[cfg(native)]
fn scrollback_failed(app: &mut Tern, error: &std::io::Error) {
	stencil_kit::toast_level(
		&mut app.ui,
		stencil_kit::ToastLevel::Error,
		&stencil_i18n::tr!("core.command_feedback.could_not_write_the_scrollback"),
		&error.to_string(),
	);
}

#[cfg(native)]
fn finish_scrollback(
	app: &mut Tern,
	origin: u64,
	target: settings::ScrollbackTarget,
	result: std::io::Result<std::path::PathBuf>,
	#[cfg(desktop)] external_editor: &str,
) {
	use super::file::{self, FileRef, Open, Where};

	let path = match result {
		Ok(path) => path,
		Err(error) => return scrollback_failed(app, &error),
	};
	if target == settings::ScrollbackTarget::Tern {
		let here = app.session.focus_id() == Some(origin);
		let phone = super::phone::on(app);
		let file = FileRef::local(path);
		let how = if !here || file.host != app.session.current_host() {
			Where::Tab
		} else if phone {
			Where::Over(origin)
		} else {
			Where::Beside
		};
		// The terminal's input may still have a pending focus claim.
		app.ui.blur();
		file::open_source(app, Open::new(file, how));
		super::stage::focus_grid(app);
		return;
	}
	#[cfg(desktop)]
	if !external_editor.trim().is_empty() {
		super::git::menus::spawn_line(
			app,
			external_editor,
			&path,
			&stencil_i18n::tr!("git.menus.editor"),
		);
		return;
	}
	app.system.open_path(path);
}

/// A private, cached file per invocation, so a restored editor block or an
/// external editor can read it after Tern exits.
#[cfg(native)]
fn scrollback_snapshot(
	text: &str,
	open_files: &stencil_hash::HashSet<std::path::PathBuf>,
) -> std::io::Result<std::path::PathBuf> {
	use std::io::Write as _;

	let dir = stencil_os::user::Env::current()
		.cache_dir("Tern")
		.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?
		.join("scrollback");
	stencil_os::fs::private_dirs()
		.recursive(true)
		.create(&dir)?;
	// Without the `\\?\` prefix std adds, which Windows' shell can't open.
	let dir = dunce::canonicalize(&dir)?;
	prune_scrollback_snapshots(&dir, open_files, std::time::SystemTime::now());
	let mut file = tempfile::Builder::new()
		.prefix("tern-scrollback-")
		.suffix(".txt")
		.tempfile_in(dir)?;
	file.write_all(text.as_bytes())?;
	file
		.keep()
		.map(|(_, path)| path)
		.map_err(|error| error.error)
}

/// Remove old cached snapshots on subsequent captures. Leave the files the
/// current session is using, and never remove other files from the directory.
#[cfg(native)]
fn prune_scrollback_snapshots(
	dir: &std::path::Path,
	open_files: &stencil_hash::HashSet<std::path::PathBuf>,
	now: std::time::SystemTime,
) {
	let keep = std::time::Duration::from_hours(30 * 24);
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let name = entry.file_name();
		let Some(name) = name.to_str() else {
			continue;
		};
		if !name.starts_with("tern-scrollback-")
			|| !name.ends_with(".txt")
			|| !entry.file_type().is_ok_and(|kind| kind.is_file())
		{
			continue;
		}
		let path = entry.path();
		if !open_files.contains(&path)
			&& entry
				.metadata()
				.and_then(|meta| meta.modified())
				.is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > keep))
		{
			let _ = std::fs::remove_file(path);
		}
	}
}

#[cfg(all(test, native))]
#[test]
fn scrollback_cache_prunes_only_unused_old_snapshots() {
	use std::{
		fs,
		time::{Duration, SystemTime},
	};
	let dir = tempfile::tempdir().unwrap();
	let now = SystemTime::now();
	let stale = dir.path().join("tern-scrollback-stale.txt");
	let open = dir.path().join("tern-scrollback-open.txt");
	let recent = dir.path().join("tern-scrollback-recent.txt");
	let unrelated = dir.path().join("unrelated.txt");
	for path in [&stale, &open, &unrelated] {
		fs::File::create(path)
			.unwrap()
			.set_modified(now - Duration::from_hours(31 * 24))
			.unwrap();
	}
	fs::write(&recent, "new").unwrap();
	prune_scrollback_snapshots(dir.path(), &std::iter::once(open.clone()).collect(), now);
	assert!(!stale.exists());
	assert!(open.exists() && recent.exists() && unrelated.exists());
}

/// A browser tab has no files or editors: says so.
#[cfg(wasm)]
fn open_scrollback(app: &mut Tern) {
	stencil_kit::toast_level(
		&mut app.ui,
		stencil_kit::ToastLevel::Info,
		&stencil_i18n::tr!("core.command_feedback.open_scrollback_needs_the_tern_app"),
		&stencil_i18n::tr!("core.command_feedback.a_browser_tab_has_no_editor_to_open_it"),
	);
}

/// Opens `settings.json` (saving the current settings first so it exists).
fn open_config(app: &mut Tern) {
	app.session.save_settings();
	if let Some(dir) = settings::config_dir() {
		app.system.open_path(dir.join("settings.json"));
	}
}

/// The live state snapshot's name in the log folder ([`open_logs`]).
#[cfg(native)]
const STATE_SNAPSHOT: &str = "tern-state.json";

/// Open logs and app state: has the log's buffered lines written out, writes
/// a snapshot of what Tern shows (`Tern::state`, the control protocol's
/// `state`) with the folders Tern keeps its files in to `tern-state.json`
/// in the log folder, then opens the folder in Files and the snapshot in a
/// preview block. The snapshot holds the running command line and the
/// selection: it is written only when asked for. A device that runs no
/// shells shares the log instead ([`super::share_logs`]).
#[cfg(native)]
fn open_logs(app: &mut Tern) {
	use stencil_os::user::Env;

	use super::file::{FileRef, Open, Where};

	let Some(dir) = stencil_trace::log_dir().map(std::path::Path::to_path_buf) else {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Info,
			&stencil_i18n::tr!("core.command_feedback.tern_keeps_no_logs_here"),
			&stencil_i18n::tr!("core.command_feedback.there_is_no_home_folder_to_keep_them_in"),
		);
		return;
	};
	if super::phone::hostless(app) {
		super::share_logs::start(app, dir);
		return;
	}
	stencil_trace::flush_soon();
	let shown = |dir: Option<std::path::PathBuf>| dir.map(|d| d.display().to_string());
	let snapshot = serde_json::json!({
		"written": jiff::Zoned::now().to_string(),
		"pid": std::process::id(),
		"folders": {
			"logs": dir.display().to_string(),
			"state": shown(crate::daemon::state_dir()),
			"settings": shown(settings::config_dir()),
			"cache": shown(Env::current().cache_dir("Tern")),
		},
		"state": app.state(),
	});
	let path = dir.join(STATE_SNAPSHOT);
	let written = std::fs::create_dir_all(&dir).and_then(|()| {
		let text = serde_json::to_string_pretty(&snapshot).map_err(std::io::Error::other)?;
		std::fs::write(&path, text)
	});
	super::files::open_dir(app, &FileRef::local(dir));
	match written {
		Ok(()) => {
			super::file::open(app, Open::new(FileRef::local(path), Where::Preview));
		},
		Err(error) => {
			tracing::warn!(path = %path.display(), error = %error, "cannot write the state snapshot");
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Error,
				&stencil_i18n::tr!("core.command_feedback.could_not_write_the_app_state"),
				&error.to_string(),
			);
		},
	}
}

/// A browser tab keeps its log in the browser's console: says so.
#[cfg(wasm)]
fn open_logs(app: &mut Tern) {
	stencil_kit::toast_level(
		&mut app.ui,
		stencil_kit::ToastLevel::Info,
		&stencil_i18n::tr!("core.command_feedback.the_log_is_in_the_browser_s_console"),
		&stencil_i18n::tr!("core.command_feedback.localstorage_stencil_log_sets_what_it_shows"),
	);
}

/// Open app data folder: Tern's state folder in Files (the session
/// daemon's state, hot-exit journals, the crash log; settings.json too on
/// macOS).
#[cfg(native)]
fn open_app_data(app: &mut Tern) {
	match crate::daemon::state_dir() {
		Some(dir) => super::files::open_dir(app, &super::file::FileRef::local(dir)),
		None => stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Info,
			&stencil_i18n::tr!("core.command_feedback.tern_keeps_no_app_data_here"),
			&stencil_i18n::tr!("core.command_feedback.there_is_no_home_folder_to_keep_it_in"),
		),
	}
}

/// Open syntaxes folder: Tern's syntax folder in Files, made when missing
/// (grammars dropped into it apply as they are saved).
#[cfg(native)]
fn open_syntaxes_folder(app: &mut Tern) {
	let Some(dir) = crate::syntaxes::folder() else {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Info,
			&stencil_i18n::tr!("core.command_feedback.tern_keeps_no_syntaxes_here"),
			&stencil_i18n::tr!("core.command_feedback.there_is_no_home_folder_to_keep_it_in"),
		);
		return;
	};
	if let Err(error) = std::fs::create_dir_all(&dir) {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Error,
			&stencil_i18n::tr!("core.command_feedback.cannot_make_the_syntaxes_folder"),
			&error.to_string(),
		);
		return;
	}
	super::files::open_dir(app, &super::file::FileRef::local(dir));
}

/// A browser tab keeps no files.
#[cfg(wasm)]
fn open_app_data(app: &mut Tern) {
	stencil_kit::toast_level(
		&mut app.ui,
		stencil_kit::ToastLevel::Info,
		&stencil_i18n::tr!("core.command_feedback.app_data_needs_the_tern_app"),
		&stencil_i18n::tr!("core.command_feedback.a_browser_tab_keeps_no_files"),
	);
}

/// Selects all of the focused terminal's text: its composer's while native
/// editing applies there, else everything its scrollback and screen hold.
/// False when no terminal grid holds the keys.
pub fn select_all(app: &mut Tern) -> bool {
	let Some(id) = super::composer::focused_grid(app) else {
		return false;
	};
	if super::composer::run(app, stencil_ui::EditCommand::SelectAll) {
		return true;
	}
	if let Some(handle) = app.stage.grid_handle(id) {
		let term = app.session.pane_mut(id).and_then(Pane::navigable_mut);
		handle.with_term(&mut app.ui, term, |grid, doc, term| {
			if let Some(term) = term {
				grid.select_all(doc, term);
			}
		});
	}
	true
}

/// Moves focus to the pane in direction `dir`.
///
/// The Files pane is the neighbor of the stage's edge on its side while
/// [`settings::Settings::focus_enters_files`] is on: a move that way from a
/// block along that edge goes into it while it shows. The opposite move from
/// it goes back to the block along that edge focused last, either way. With
/// nothing further that way, [`settings::Settings::focus_edge`] decides: a
/// move along the tab list (←/→ under tabs along the top, ↑/↓ beside side
/// tabs) selects the previous or next tab
/// ([`Session::cross_tab`](crate::session::Session::cross_tab)), or focus
/// wraps to the opposite edge of the tab
/// ([`Session::focus_wrap`](crate::session::Session::focus_wrap)).
pub fn focus_dir(app: &mut Tern, dir: Dir) {
	let files = app.session.settings.file_tree.side.dir();
	if super::files::has_focus(app) {
		let moved = if dir == files.opposite() {
			app.session.focus_edge(files)
		} else {
			app.session.settings.focus_edge == FocusEdge::Tab
				&& along_tabs(app, dir)
				&& app.session.cross_tab(dir)
		};
		if moved {
			app.ui.blur();
			app.render();
			super::stage::focus_grid(app);
		}
		return;
	}
	if app.session.focus_dir(dir) {
		app.render();
	} else if dir == files && app.session.settings.focus_enters_files && super::files::shows(app) {
		super::files::enter(app);
	} else {
		let moved = match app.session.settings.focus_edge {
			FocusEdge::Stop => false,
			FocusEdge::Tab => along_tabs(app, dir) && app.session.cross_tab(dir),
			FocusEdge::Wrap => {
				let along = caret_along(app, dir);
				app.session.focus_wrap(dir, along)
			},
		};
		if moved {
			app.render();
		}
	}
}

/// Where the focused pane's caret sits across a move in `dir`, from 0 (top,
/// or left for ↑/↓) to 1; the middle when the pane shows no caret.
fn caret_along(app: &mut Tern, dir: Dir) -> f32 {
	let Some(id) = app.session.focus_id() else {
		return 0.5;
	};
	let Tern { ui, session, stage, .. } = app;
	let Some(root) = stage.pane_root(id) else {
		return 0.5;
	};
	let frame = ui.rect(root).raw();
	let caret = session
		.pane(id)
		.and_then(|p| p.term.as_ref())
		.and_then(|term| stage.caret(ui, id, term));
	let Some(caret) = caret else {
		return 0.5;
	};
	let (at, lo, len) = match dir.axis() {
		Axis::Row => (caret.y + caret.h / 2.0, frame.y, frame.h),
		Axis::Column => (caret.x + caret.w / 2.0, frame.x, frame.w),
	};
	if len > 0.0 {
		((at - lo) / len).clamp(0.0, 1.0)
	} else {
		0.5
	}
}

/// Whether `dir` runs along the tab list.
fn along_tabs(app: &Tern, dir: Dir) -> bool {
	let along = if vtabs::vertical(app) {
		Axis::Column
	} else {
		Axis::Row
	};
	dir.axis() == along
}

/// Moves the focused pane's nearest divider in direction `dir`.
pub fn resize(app: &mut Tern, dir: Dir) {
	if super::pip::focused(app) {
		super::pip::key_resize(app, dir);
		return;
	}
	let floor = super::stage::floor(app);
	app.session.by_hand(|s| s.resize(dir, floor));
	app.render();
}
