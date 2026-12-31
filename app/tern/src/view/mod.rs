//! Tern's views on the Stencil design system.
//!
//! One document ([`Tern`]) whose chrome follows the layout setting
//! ([`Layout`](crate::settings::Layout), `html.lay-*`). Every layout is
//! terminal-first: the tab bar ([`tabbar`]) and widget bar ([`widgets`]) frame
//! the panel, which holds the active tab's panes ([`stage`]: one
//! `stencil_termview::Grid` per pane, dividers, exit and error cards, the
//! empty state). Overlays: the ⌘K palette ([`palette`]), the find bar
//! ([`find`]), the rename field and context menus ([`menus`]), the
//! Notification Center its chrome badge opens ([`inbox`]) with the
//! banners announcing completed work ([`banners`]), the quick
//! pickers ([`picker`]: interface style, go to directory, insert path,
//! move pane to tab), the HUD's sliders for the glass's opacity and blur
//! and the pane cards' gaps ([`hud`]),
//! the host popover and the Add remote host dialog ([`hosts`]), the shell's
//! Tab completions under the cursor ([`complete`]), a file block's
//! breadcrumb picker ([`crumbs`]), a program's image shown
//! large ([`lightbox`]); the FPS meter is the devtools'
//! (`stencil_devtools::fps`). Tabs lie along the top or
//! down the side ([`vtabs`], ⇧⌘S), each with its Deck icon ([`deck`]), and are
//! dragged to new places in either list ([`tabdrag`]); panes
//! are dragged onto each other or onto tabs ([`panedrag`]); the widget bar
//! runs along the foot of every layout once it holds a widget, and edits
//! itself in place ([`widgets`]); tab peek and
//! Mission Control float over the panel ([`peek`]); parked panes wait in a
//! pile on the stage's bottom edge and rise from it as a hand ([`park`]);
//! three fingers swiping sideways cycle the tabs ([`tabswipe`]). Settings… (⌘,)
//! docks the preferences as a sheet at the stage's right edge, the panes live
//! beside it ([`prefs`], the kit's scaffold). Over everything, a desktop
//! window's sign-in card ([`account`]), offered once on the first start and
//! from the palette: signing in to a Stencil account is optional.
//! A desktop window updates itself ([`update`]): a Restart to
//! update pill in the chrome once a new build is ready. At the top right,
//! the assistant ([`carly`], ⌘ tapped twice): Siri's liquid glass pill over
//! her last answer, running on the user's omp (a browser tab's and an iOS
//! window's on their host).
//!
//! State lives in the [`Session`]; handlers call session methods and then
//! [`Tern::render`], which publishes the window inputs to mounted views.
//! A view's retained host owns its reactions, actions and lifetime.
//!
//! Profiles use trace-level spans for view sync, pane drawing, input dispatch
//! and overlay phases; coarse file, browser and relay operations use debug
//! spans. These are disabled in the default log, which records rare failures
//! without terminal text, typed keys, clipboard data or account details.
//! Browser navigation diagnostics include only the scheme and host.

pub mod account;
pub mod addstrip;
pub mod annotate;
pub mod app;
#[cfg(native)]
pub mod app_icon;
pub mod ask;
mod asleep;
mod attach;
pub mod attention;
pub mod automation;
#[cfg(desktop)]
mod background;
pub mod banners;
pub(crate) mod block;
pub mod block_pill;
pub mod board;
mod broadcast;
pub mod browser;
pub mod bundled;
pub mod canvas;
mod card;
pub mod carly;
pub mod chat_select;
pub mod chooser;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub mod clawdi;
#[cfg(desktop)]
pub mod cloud;
#[cfg(desktop)]
pub mod cloud_env;
mod colors;
pub mod commands;
mod comment;
pub mod complete;
mod composer;
pub mod crumbs;
pub mod csd;
#[cfg(native)]
pub mod daemon;
pub mod deck;
pub mod diff;
pub mod disasm;
pub mod dock;
pub mod draft;
pub mod drain;
mod edge_panel;
pub mod explorer;
pub mod extrakeys;
#[cfg(native)]
mod favicons;
pub mod file;
pub mod files;
#[cfg(native)]
pub mod filesworld;
#[cfg(native)]
pub mod fileworld;
pub mod find;
pub mod fixture;
pub mod focus_follow;
pub mod framing;
pub mod git;
pub mod github;
#[cfg(native)]
pub mod gitworld;
pub mod glimpse;
pub mod guard;
#[cfg(native)]
pub mod hangs;
pub mod hosts;
pub mod hud;
pub mod inbox;
mod inspector;
pub mod inspector_dock;
pub mod jump;
pub(crate) mod keymap;
pub(crate) mod keys;
pub mod lightbox;
pub mod link;
#[cfg(desktop)]
pub mod managed;
#[cfg(desktop)]
mod manual;
pub mod menus;
pub mod monochrome;
#[cfg(native)]
pub mod navworld;
pub mod needs;
pub mod notebook;
pub mod notices;
#[cfg(native)]
pub mod open;
#[cfg(desktop)]
mod page_stills;
#[cfg(native)]
pub mod pair;
pub mod palette;
pub mod panedrag;
pub mod park;
pub mod path_preview;
pub mod pathask;
pub mod peek;
#[cfg(target_os = "macos")]
pub mod permissions;
pub mod phone;
pub mod phone_actions;
pub mod phone_agent;
pub mod phone_hosts;
pub mod phone_nav;
pub mod phone_new;
pub mod phone_peek;
pub mod phone_rise;
pub mod phone_search;
pub mod phone_sheet;
mod phone_start_folder;
pub mod phone_swipe;
pub mod phone_switch;
pub mod phone_watch;
pub mod picker;
pub mod picture;
pub mod pip;
pub mod place;
pub mod plugins;
pub mod power_off;
pub mod prefs;
pub mod procs;
pub mod profiler;
#[cfg(native)]
pub mod push;
#[cfg(native)]
pub mod qol;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub mod quick;
pub mod quicklook;
mod reactive;
pub mod read;
#[cfg(native)]
pub mod received;
pub(crate) mod reconnect;
pub mod record;
#[cfg(target_os = "macos")]
pub mod relocate;
#[cfg(native)]
pub mod remoteworld;
#[cfg(native)]
pub mod replay;
pub(crate) mod replica;
#[cfg(native)]
pub mod report;
pub mod retro;
pub mod runs;
#[cfg(native)]
pub mod scan;
pub mod screen;
#[cfg(native)]
pub mod screenshot;
pub mod search;
pub mod secure;
pub(crate) mod services;
#[cfg(desktop)]
pub mod session_link;
pub mod sessions;
#[cfg(native)]
pub mod sessworld;
#[cfg(native)]
pub mod share_logs;
pub mod shell;
pub mod shortcuts;
pub mod sidebar;
mod sidebar_feedback;
pub mod softkeys;
pub mod sqlite;
pub mod stage;
pub mod standing;
pub mod summon;
pub mod surface;
pub mod surface_commit;
pub mod surface_media;
pub mod surface_read;
pub mod tabbar;
pub mod tabcard;
pub mod tabdrag;
mod tabrow;
pub mod tabswipe;
pub mod term_actions;
pub mod term_blocks;
pub mod term_history;
pub mod term_run;
pub mod term_select;
pub mod termlinks;
pub mod theme_picker;
pub mod thumbs;
pub mod tmux;
pub mod touch;
#[cfg(unix)]
pub mod tour;
mod transcript;
#[cfg(desktop)]
pub mod transfer;
#[cfg(desktop)]
pub mod update;
#[cfg(native)]
pub mod upload;
pub mod vtabs;
#[cfg(wasm)]
mod web_download;
pub mod webdata;
#[cfg(target_os = "macos")]
mod webext;
pub mod widgets;
pub mod window;
pub mod windows;
pub mod workplane;
// The app's command line, scenarios and world commands: native binaries only.
#[cfg(native)]
pub mod world;
pub mod zoom;

use std::sync::Arc;

use reactive::{Change, Phase};
pub(crate) use reactive::{defer, defer_tracked};
use stencil_kit::Theme;
use stencil_termview::{GridHandle, GridMenu, Sending, TermAction, TermPolicy};
use stencil_ui::{
	Document, NodeId, Sheet,
	css::{Keyword, Property},
	sheet,
};
use web_time::Instant;

use crate::{
	session::{Clip, Session},
	settings::{LinkClick, ThemePref},
};

/// The blocks the SQLite and notebook blocks' editor ids name, by their
/// index in it ([`editor_block_index`]): an editor id has room for 40 bits
/// of a block, not its pane id, which passes them once the daemon has
/// welcomed 256 windows over its life (each takes 2³² ids) or names another
/// host in its top byte. It grows by one entry the first time a block gets
/// an editor and never shrinks: ids already handed out live on in editor
/// state and the events that name it, so an index must keep naming its
/// block rather than be reused for another. Bounded in practice: one `u64`
/// per SQLite or notebook block the process ever edited, hundreds over a
/// long session, so kilobytes and a short scan.
static EDITOR_BLOCKS: parking_lot::Mutex<Vec<u64>> = parking_lot::Mutex::new(Vec::new());

/// The index the editor ids of block `block` name it by
/// ([`EDITOR_BLOCKS`]; [`editor_block`] reads it back).
pub(crate) fn editor_block_index(block: u64) -> u64 {
	let mut blocks = EDITOR_BLOCKS.lock();
	let index = blocks
		.iter()
		.position(|&known| known == block)
		.unwrap_or_else(|| {
			blocks.push(block);
			blocks.len() - 1
		});
	index as u64
}

/// The block editor ids name by `index` ([`editor_block_index`]).
pub(crate) fn editor_block(index: u64) -> Option<u64> {
	let index = usize::try_from(index).ok()?;
	EDITOR_BLOCKS.lock().get(index).copied()
}

/// Window-wide defaults. Distinguish the shell from kit's in `css` commands.
const SHELL: Sheet = sheet!("tern-shell.css", "../../styles/shell.css");
const THEMES: Sheet = sheet!("../../styles/themes.css");

/// Puts `clip` on the clipboard: its text, HTML, and any structured custom
/// flavors (such as omp's `RichText` payload) a program offered.
fn copy(app: &mut Tern, clip: Clip) {
	if clip.custom.is_empty() {
		match clip.html {
			Some(html) => app.ui.copy_html(clip.text, html),
			None => app.ui.copy(clip.text),
		}
	} else {
		app.system.set_clipboard(stencil_window::ClipboardData {
			text: Some(clip.text),
			html: clip.html,
			custom: clip.custom,
			..Default::default()
		});
	}
}

/// Where a clipboard paste waiting for the host goes ([`Tern::paste`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paste {
	/// The focused pane's program (bracketed when it asked).
	Pane,
	/// The focused editor or text field.
	Text,
}

/// The pastes Tern's own controls asked for while the clipboard is the
/// host's to hand over ([`Tern::paste_held`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldPaste {
	/// What [`Tern::paste`] held.
	pub to:    Option<Paste>,
	/// The Files pane's destination when it asked to paste.
	pub files: Option<file::FileRef>,
}

/// Shell mode context provided on the document root for retained components.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShellMode {
	/// Whether the compact phone shell is active.
	pub phone: bool,
	/// Whether this window is embedded inside a browser host.
	pub embed: bool,
	/// Whether this is the quick-terminal window.
	pub quick: bool,
}

/// Focused pane and tab identity provided on the document root for retained
/// components.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActivePane {
	/// Focused pane id.
	pub id:   Option<u64>,
	/// Focused `.tn-pane` node, when mounted.
	pub root: Option<NodeId>,
	/// Active tab id.
	pub tab:  Option<u64>,
}

/// Session state version provided on the document root for retained components.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionVersion(pub u64);

/// Where the regions mount (see [`shell`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct Regions {
	/// `#sidebar`, the vertical tab column.
	pub sidebar: NodeId,
	/// `#panel`.
	pub panel:   NodeId,
}

/// The app: its document, the session and every mounted view.
pub struct Tern {
	/// The document.
	pub ui:                   Document,
	/// The host endpoint paired with this document at construction.
	effects:                  std::rc::Rc<reactive::Channel>,
	/// App state.
	pub session:              Session,
	/// The locale revision last applied to the document and plugins.
	locale_rev:               u64,
	/// The last active language tag announced to plugins.
	last_locale:              stencil_i18n::Locale,
	/// The setting last applied; harness overrides can change independently.
	language:                 stencil_i18n::LanguagePref,
	/// The applied theme.
	pub theme:                Theme,
	/// The system appearance is dark (for [`ThemePref::System`]).
	pub dark:                 bool,
	/// The system's Reduce Motion setting is on (for
	/// [`ReduceMotion::System`](crate::settings::ReduceMotion::System)).
	pub system_motion:        bool,
	/// The first render is still due ([`Self::unrendered`]).
	unrendered:               bool,
	/// Mount points.
	pub regions:              Regions,
	#[cfg(native)]
	pub(crate) subscriptions: crate::plugins::cx::cap::Subscriptions,
	/// What `agents settled` asked the hosts of agents.
	#[cfg(native)]
	settled:                  sessworld::Settled,
	/// Native capabilities feature providers register (`procs`, `board`…),
	/// reached by plugins only through their declared names.
	pub(crate) capabilities:  tern_plugins::replica::cap::Caps,
	/// Where the window's own providers (`git`, `files`, `db`, `session`,
	/// `settings`, `clipboard`) answer ([`crate::caps::window`]).
	#[cfg(native)]
	pub(crate) cap_backend:   std::rc::Rc<crate::caps::window::Window>,
	/// A plugin gesture crossed a threshold since the last tick: one light
	/// impact plays for it ([`touch::haptic`]).
	pub(crate) replica_feel:  std::rc::Rc<std::cell::Cell<bool>>,
	/// Tab bar refs.
	pub tabbar:               tabbar::Tabbar,
	/// The card of the tab under the pointer.
	pub tabcard:              tabcard::TabCard,
	/// The widget bar, its editor and feeds.
	pub widgets:              widgets::Widgets,
	/// The top bar height the window's traffic lights were last centered
	/// in (window px, [`tabbar::titlebar_height`]).
	pub lights:               Option<f64>,
	/// How far the home indicator reaches up into the window (points), as
	/// `--tn-home` on `<html>` ([`window::set_home_indicator`]).
	pub home_indicator:       f64,
	/// How far the status bar reaches down into the window (points), as
	/// `--tn-top` on `<html>` ([`window::set_status_bar`]).
	pub status_bar:           f64,
	/// How far the surface runs on past the window's right edge (points), as
	/// `--tn-over` on `<html>` ([`window::set_overscan`]).
	#[cfg(target_os = "ios")]
	pub overscan:             f64,
	/// The panes.
	pub stage:                stage::Stage,
	/// The ⌘K palette.
	pub palette:              palette::Palette,
	/// The find bar.
	pub find:                 find::Find,
	/// The project search.
	pub search:               search::Search,
	/// The open context menu or rename field.
	pub menus:                menus::Menus,
	/// Input under way ([`Input`]).
	pub input:                Input,
	/// ⌘Q or the window asked to quit.
	pub quit:                 bool,
	/// The running world command's real-time state.
	#[cfg(native)]
	pub script:               world::Script,
	/// Shell calls to the system (open files and links).
	pub system:               stencil_window::system::System,
	/// Quick pickers (interface style, go to directory, insert path, move
	/// pane, send a selection to an agent).
	pub picker:               picker::Picker,
	/// The agent blocks, the one focused most recently first: where Send
	/// Selection to Agent goes ([`file::send::note_focus`]).
	pub agents_seen:          Vec<u64>,
	/// The native shell completion popover.
	pub complete:             complete::Complete,
	/// A file block's breadcrumb picker.
	pub crumbs:               crumbs::Crumbs,
	/// The vertical tab list.
	pub vtabs:                vtabs::Vtabs,
	/// The vertical tab column's auto-hide.
	pub sidebar:              sidebar::Sidebar,
	/// A pane being dragged to a new place.
	pub pane_drag:            panedrag::PaneDrag,
	/// A tab being dragged to a new place in its list.
	pub tab_drag:             tabdrag::TabDrag,
	/// The theme picker.
	pub theme_picker:         theme_picker::ThemePicker,
	/// The HUD (glass, gaps).
	pub hud:                  hud::Hud,
	/// The colors the window is tinted with (compared, not the catalog
	/// index: omp's themes reload while Tern runs).
	pub tint:                 Option<crate::themes::Variant>,
	/// The CSS theme laid over [`Self::tint`] ([`crate::themes::Theme::sheet`]).
	pub overlay:              Option<Arc<str>>,
	/// The needs-attention inbox: its badges and the Notification Center.
	pub inbox:                inbox::Inbox,
	/// The notification banners announcing new inbox entries.
	pub banners:              banners::Banners,
	/// The system notifications new inbox entries post while Tern is in
	/// the background.
	pub notices:              notices::Notices,
	/// What lets remote hosts notify a phone while Tern is closed: its
	/// registration, the grants held and a pushed notification's click.
	#[cfg(native)]
	pub push:                 push::View,
	/// Pictures another app shared with Tern, waiting for the chat they go
	/// to ([`received`]).
	#[cfg(native)]
	pub received:             received::Received,
	/// Pane recordings: the clips this window uploads ([`record`]).
	pub recorder:             record::Recorder,
	/// The phone shell's views ([`PhoneUi`]).
	pub phone_ui:             PhoneUi,
	/// Tab peek and Mission Control.
	pub peek:                 peek::Peek,
	/// Parked panes: the pile and the hand.
	pub park:                 park::View,
	/// Retained tab frames, shared by both overview levels.
	pub thumbs:               thumbs::Thumbs,
	/// Three fingers swiping between tabs.
	pub tabswipe:             tabswipe::TabSwipe,
	/// The command log and the History sheet ([`term_history`]).
	pub history:              term_history::History,
	/// The window's wake until the first frame is up (then the session's
	/// shells start; see [`window`]).
	pub launch:               window::Launch,
	/// When the window wakes ([`ViewWakes`]).
	pub wakes:                ViewWakes,
	/// The session buttons.
	pub sessions:             sessions::Sessions,
	/// The host buttons, popover and Add remote host dialog.
	pub hosts:                hosts::Hosts,
	/// The preferences page.
	pub prefs:                prefs::Prefs,
	/// The keyboard shortcuts cheatsheet modal (`Cmd+/`).
	pub shortcuts:            shortcuts::Shortcuts,
	/// The Files pane (the file tree).
	pub tree:                 files::TreeView,
	/// The Agent Inspector's column beside the stage.
	pub insp_dock:            inspector_dock::Dock,
	/// The native menu bar ([`window::menu_bar`]).
	pub bar:                  stencil_window::Menus,
	/// Secure Keyboard Entry as the window last showed it.
	pub secure:               secure::Secure,
	/// The window controls drawn without server-side decorations.
	pub csd:                  stencil_kit::chrome::controls::WindowControls,
	/// Pinching the font size.
	pub zoom:                 zoom::Zoom,
	/// Pictures in picture: drags, flights, decks, stash tabs.
	pub pip:                  pip::Pips,
	/// The glimpse's scrim and light dismiss.
	pub glimpse:              glimpse::Glimpses,
	/// Panes waiting on you summoned to the middle ([`summon`]).
	pub summon:               summon::Summons,
	/// What waits on you across every tab and session ([`crate::needs`])
	/// and its cards ([`needs`]); boxed, `Tern::new` builds it on the heap.
	pub needs:                Box<needs::Needs>,
	/// A chat composer's draft in the editor ([`draft`]).
	pub draft:                draft::DraftEditor,
	/// Open files: their documents and the file service.
	pub files:                file::Files,
	/// The task-manager blocks' sampler and samples.
	pub procs:                procs::Procs,
	/// The SQLite blocks' wake, native dialogs and pending projects.
	pub sqlite:               sqlite::Sqlite,
	/// The notebook blocks' wake, native dialogs and image cache.
	pub notebooks:            notebook::Notebooks,
	/// New board block's look on another host, and plugins' closed boards.
	pub boards:               board::Boards,
	/// The canvas blocks' links to their hosts' canvases, dialogs and
	/// closed canvases.
	pub canvases:             canvas::Canvases,
	/// The pointer lock and full screen the window holds for its screen
	/// blocks.
	pub screen_hold:          screen::WindowHold,
	/// The profile blocks' recordings and file reads.
	pub profiles:             profiler::Profiles,
	/// The disassembler blocks' worker sessions and probes.
	pub disasm:               disasm::DisasmManager,
	/// Shared thumbnail cache and clipboard for Files (Explorer) blocks.
	pub explorer:             explorer::ExplorerManager,
	/// What GitHub said, for the GitHub blocks ([`github`]).
	pub github:               crate::github::GitHub,
	/// A GitHub list waiting for a remote pane's host to name its
	/// repository ([`github::list`]).
	pub github_finding:       Option<github::Finding>,
	/// The force-click peek over a file block.
	pub quicklook:            quicklook::QuickLook,
	/// A surface image shown large.
	pub lightbox:             lightbox::Lightbox,
	/// The logs on their way to the share sheet.
	#[cfg(native)]
	pub share_logs:           share_logs::ShareLogs,
	/// A surface image being drawn on ([`annotate`]).
	pub annotator:            annotate::Annotator,
	/// The media viewers in surfaces' `media` nodes.
	pub surface_media:        surface_media::SurfaceMedia,
	/// The file reads surface views asked for.
	pub surface_reads:        surface_read::SurfaceReads,
	/// Commit lookups surface views asked for ([`surface_commit`]).
	pub surface_commits:      surface_commit::SurfaceCommits,
	/// Recordings playing at their recorded pace (`surface-play … paced`).
	#[cfg(native)]
	pub plays:                surface::Plays,
	/// `tern record` recordings playing back (`session-replay`).
	#[cfg(native)]
	pub replays:              replay::Replays,
	/// Shell code blocks' runs ([`runs`]).
	pub runs:                 runs::Runs,
	/// Scripts driving browser blocks' pages ([`automation`]).
	pub automation:           automation::Automation,
	/// `tern open --wait` commands of the programs this window runs.
	#[cfg(native)]
	pub opens:                open::Opens,
	/// ⌘-click on file paths in terminal output.
	pub links:                termlinks::TermLinks,
	/// Confirmations of programs' requests and pastes, waiting for answers.
	pub asks:                 ask::Asks,
	/// An approved close ([`guard`]), to finish during the host sync.
	pub close_window:         bool,
	/// The window's questions and offers about this machine's daemon
	/// ([`DaemonPrompts`]).
	#[cfg(native)]
	pub daemon_ux:            DaemonPrompts,
	/// The GPUs that stopped responding while windows drew ([`hangs`]).
	#[cfg(native)]
	pub hangs:                hangs::Hangs,
	/// The release notes since the version launched before this one
	/// ([`crate::changelog`]), waiting to open as a note once the window
	/// has settled.
	pub whats_new:            Option<String>,
	/// The Stencil account and its sign-in card.
	pub account:              account::View,
	/// What only a desktop window runs ([`Desktop`]).
	#[cfg(desktop)]
	pub desktop:              Desktop,
	/// Report performance issue's recording and the Report issue dialog
	/// ([`report`]).
	#[cfg(native)]
	pub report:               report::View,
	/// The signed-in account's profile picture on its avatars.
	pub picture:              picture::Picture,
	/// This window among the process's windows.
	pub windows:              windows::Window,
	/// This machine's files on their way to a remote host's pane or Carly
	/// ([`upload`]).
	#[cfg(native)]
	pub uploads:              upload::Uploads,
	/// The searches Google predicts for what is typed into browser blocks'
	/// address fields ([`browser::Predictions`]).
	#[cfg(native)]
	pub predictions:          browser::Predictions,
	/// The icons browser blocks' pages name, loaded for their tabs
	/// ([`favicons::Icons`]).
	#[cfg(native)]
	pub icons:                favicons::Icons,
	/// The in-app scanner for pairing codes ([`scan`]).
	#[cfg(native)]
	pub scan:                 scan::Sheet,
	/// The demo computer's guided tour ([`tour`]).
	#[cfg(unix)]
	pub tour:                 tour::Tour,
	/// What the git blocks and the Files pane's git tabs share.
	pub git:                  git::Git,
	/// Carly, the assistant: her pill, last answer and agent.
	pub carly:                carly::Carly,
	/// The window half of this machine's plugins ([`crate::plugins`]).
	pub plugins:              crate::plugins::Window,
	/// The remote hosts' plugin style sheets ([`plugins::sync_css`]).
	pub plugin_sheets:        plugins::Sheets,
	/// This window among those the grammars' changes re-highlight
	/// ([`crate::syntaxes`]).
	#[cfg(native)]
	pub syntaxes:             crate::syntaxes::Listener,
	/// The fonts of `tern web serve`'s host a browser tab loads for the
	/// characters its own lack ([`crate::web::fonts`]).
	#[cfg(wasm)]
	pub web_fonts:            crate::web::fonts::Fonts,
	/// The browser page driving this document, rather than a daemon.
	#[cfg(wasm)]
	pub embed:                Option<crate::web::embed::State>,
	/// The session's private home ([`Session::private_home`]). The last field:
	/// it goes after everything above ended its programs.
	#[cfg(unix)]
	_home:                    Option<Arc<stencil_login::home::Home>>,
}

/// The phone shell's views: its top bar and drawer, bottom sheet, agent
/// pill, split peek, terminal touch parts, software keys, Attention sheet
/// and lost-link word.
#[derive(Default)]
pub struct PhoneUi {
	/// The phone's Attention sheet and its quiet finish in sight.
	pub attention:   attention::Attention,
	/// The phone's word on a lost connection.
	pub link:        link::Link,
	/// The phone shell: its top bar and drawer.
	pub bar:         phone::Phone,
	/// The phone's bottom sheet, when one is open.
	pub sheet:       phone_sheet::PhoneSheet,
	/// The top bar's pill for an omp subagent on the phone.
	pub agent:       phone_agent::Pill,
	/// The phone's edit menu over a terminal's touch selection.
	pub term_select: term_select::State,
	/// Its edit menu over text selected in a chat message.
	pub chat_select: Option<chat_select::Over>,
	/// The phone's running, exited and crashed terminal parts: the Stop
	/// pill, the confirm sheet, the crash bar.
	pub term_run:    term_run::TermRun,
	/// The phone's peek at a split tab's other panes.
	pub peek:        phone_peek::PhonePeek,
	/// The software keyboard on a touch client: what raises it, its key row.
	pub softkeys:    softkeys::SoftKeys,
}

/// What only a desktop window runs: updates, managed tools, Send to
/// cloud, pairing, session links, transfers, the permissions guide, the
/// quick terminal and the desktop pet.
#[cfg(desktop)]
#[derive(Default)]
pub struct Desktop {
	/// The pictures shared by this window's terminal grids.
	background:        background::Background,
	/// The macOS permissions guide ([`permissions`]).
	#[cfg(target_os = "macos")]
	pub permissions:   permissions::View,
	/// The quick terminal's side of this window, when it is the quick
	/// terminal ([`quick`]).
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	pub quick:         Option<quick::Quick>,
	/// The desktop pet's setting as this window last saw it.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	pub clawdi:        clawdi::Seen,
	/// Auto update: the updater, where it stands, the Restart pills.
	pub update:        update::View,
	/// The managers of omp, ovnfs and ABKit: where each stands.
	pub managed:       managed::Views,
	/// Send to cloud: the running job, the machines, the progress pills.
	pub cloud:         cloud::View,
	/// The Cloud environment… sheet, while it is open.
	pub cloud_env:     cloud_env::Sheet,
	/// The Connect from mobile sheet ([`pair`]).
	pub pair:          pair::Sheet,
	/// Session, pane and tab links being looked up in the daemon
	/// ([`session_link`]).
	pub session_links: session_link::Lookups,
	/// Files moved between this machine and a remote host ([`transfer`]).
	pub transfers:     transfer::Transfers,
}

/// Input under way: taps, pastes waiting for the host,
/// the last press and the pane showing its composer to the host's text
/// system.
#[derive(Default)]
pub struct Input {
	/// The modifier taps under way (⌘ twice asks Carly).
	pub taps:       keys::Taps,
	/// A clipboard paste waiting for the host
	/// ([`Doc::sync`](stencil_window::Doc::sync)).
	pub paste:      Option<Paste>,
	/// The pastes waiting for the host's own Paste, where only that one
	/// reads the clipboard (iOS, [`window`]'s `ask_paste`): until it is
	/// chosen, or the user does something else.
	pub paste_held: Option<HeldPaste>,
	/// Where the last pointer press landed (viewport px): where the host's
	/// Paste shows for a paste one of Tern's controls asked for, the finger
	/// that tapped the control having lifted by then.
	pub pressed_at: Option<stencil_ui::gfx::Vec2>,
	/// The pane whose grid's input field shows its composer to the host's
	/// text system ([`composer::publish`]).
	pub host_text:  Option<u64>,
	/// Whether the keydown currently being dispatched is a host auto-repeat.
	pub key_repeat: bool,
}

/// Window services and frame deadlines shared by the mounted views.
#[derive(Default)]
pub struct ViewWakes {
	bus:               services::CapabilityBus,
	connected:         bool,
	/// When the timer re-polling for a held synchronized update fires, so one
	/// timer covers every pane's hold ([`Self::wake_for_sync`]).
	pub sync_wake:     Option<Instant>,
	/// Output a window wake parsed has yet to reach the views that show
	/// screens: they re-render once in the next frame's tick, however many
	/// wakes delivered output before it.
	pub screens_stale: bool,
	/// Document time (ms) the timer re-polling for the plugins' next timer
	/// fires at ([`Self::wake_for_plugins`]).
	pub plugin_wake:   Option<f64>,
	/// App time (ms) of the frame asked for the host halves' next timer on a
	/// headless session's clock ([`Self::tick_plugin_clock`]).
	#[cfg(desktop)]
	pub plugin_due:    Option<f64>,
}

/// The window's questions and offers about this machine's daemon.
#[cfg(native)]
#[derive(Default)]
pub struct DaemonPrompts {
	/// The question whether to replace a stale daemon is open
	/// ([`daemon::ask`]).
	pub asking:  bool,
	/// The outdated daemon was upgraded or its restart offered
	/// ([`daemon::offer`]).
	pub offered: bool,
	/// Checking whether a restart would end a running program.
	pub probe:   Option<daemon::Probe>,
	/// Files requested at launch, before the saved tabs replace the fresh tab.
	pub files:   Vec<file::Held>,
	/// The card offering to restart a daemon whose code identity macOS
	/// privacy holds against its programs ([`daemon::renew`]).
	#[cfg(target_os = "macos")]
	pub renew:   daemon::Renew,
}

impl Tern {
	/// Changes this window's chrome and updates defaults for future windows.
	pub fn change_chrome(&mut self, change: impl FnOnce(&mut crate::settings::WindowChrome)) {
		let was = self.session.window_chrome().clone();
		let mut next = was.clone();
		change(&mut next);
		next.clamp();
		if next == was {
			return;
		}
		self.session.set_window_chrome(next.clone());
		if !self.is_quick() {
			let mut defaults = self.session.settings.window_chrome();
			if defaults.apply_diff(&was, &next) && self.session.settings.set_window_chrome(&defaults) {
				self.session.save_settings();
			}
		}
	}

	/// Whether this window is a chrome-free embedded terminal.
	pub const fn is_embed(&self) -> bool {
		#[cfg(wasm)]
		{
			self.embed.is_some()
		}
		#[cfg(not(wasm))]
		{
			false
		}
	}

	/// Whether this window is the quick terminal ([`quick`]; never off the
	/// desktop).
	pub const fn is_quick(&self) -> bool {
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		return self.desktop.quick.is_some();
		#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
		false
	}

	/// Boots the document over `session`: design system, stylesheets, the
	/// shell and every view, then the first render.
	pub fn new(session: Session) -> Self {
		let mut app = Self::unrendered(
			session,
			#[cfg(native)]
			None,
		);
		app.render();
		app
	}

	/// [`Self::new`] up to the first render, which the window of a launch
	/// leaves to [`Doc::preferences`](stencil_window::Doc::preferences): it
	/// learns the system's appearance there, so a dark window renders once and
	/// not light first. `installed`: as [`crate::plugins::load`] takes it.
	pub(super) fn unrendered(
		mut session: Session,
		#[cfg(native)] installed: Option<tern_plugins::manifest::Installed>,
	) -> Self {
		if session.ephemeral() {
			crate::i18n::init();
		} else {
			crate::i18n::init_locale(&session.settings.language);
		}
		let language = session.settings.language.clone();
		let locale_rev = stencil_i18n::revision();
		let last_locale = stencil_i18n::active_locale();
		session.set_plugin_locale(&last_locale);
		let mut ui = <Self as stencil_window::App>::new_ui();
		ui.sync_locale();
		ui.set_reversible_animations(&["dockFace"]);
		ui.set_display_rate_animations(&["rd-burst"]);
		stencil_kit::install(&mut ui, &[&stencil_theme_geist::GEIST, &stencil_theme_geist::PRODUCT]);
		stencil_kit::add_sheets(&mut ui, stencil_markdown_view::SHEETS);
		stencil_termview::add_symbols(&mut ui.fonts);
		// Standalone figure exports can precede the first mounted diagram.
		stencil_diagram_view::adopt_fonts(&ui.fonts);
		stencil_kit::add_sheets(&mut ui, &[stencil_termview::SHEET]);
		stencil_kit::add_sheets(&mut ui, tern_surface::SHEETS);
		stencil_kit::add_sheets(&mut ui, &[SHELL, THEMES]);
		stencil_kit::add_sheets(&mut ui, stencil_editor::SHEETS);
		// The renderer builds the power-off's pipeline with the first frame,
		// not with the first power-off.
		power_off::filter();
		let git = git::Git::default();
		#[cfg(unix)]
		let home = session.private_home();
		let mut app = Self {
			ui,
			effects: Default::default(),
			session,
			locale_rev,
			last_locale,
			language,
			theme: Theme::Light,
			dark: false,
			system_motion: false,
			unrendered: false,
			regions: Regions::default(),
			#[cfg(native)]
			subscriptions: Default::default(),
			#[cfg(native)]
			settled: Default::default(),
			capabilities: Default::default(),
			#[cfg(native)]
			cap_backend: Default::default(),
			replica_feel: Default::default(),
			tabbar: tabbar::Tabbar::default(),
			tabcard: tabcard::TabCard::default(),
			widgets: widgets::Widgets::default(),
			lights: None,
			home_indicator: 0.0,
			status_bar: 0.0,
			#[cfg(target_os = "ios")]
			overscan: 0.0,
			stage: stage::Stage::default(),
			palette: palette::Palette::default(),
			find: find::Find::default(),
			search: search::Search::default(),
			menus: menus::Menus::default(),
			input: Input::default(),
			quit: false,
			#[cfg(native)]
			script: world::Script::default(),
			system: stencil_window::system::System::default(),
			picker: picker::Picker::default(),
			agents_seen: Vec::new(),
			complete: complete::Complete::default(),
			crumbs: crumbs::Crumbs::default(),
			vtabs: vtabs::Vtabs::default(),
			sidebar: sidebar::Sidebar::default(),
			pane_drag: panedrag::PaneDrag::default(),
			tab_drag: tabdrag::TabDrag::default(),
			theme_picker: theme_picker::ThemePicker::default(),
			hud: hud::Hud::default(),
			tint: None,
			overlay: None,
			inbox: inbox::Inbox::default(),
			banners: banners::Banners::default(),
			notices: notices::Notices::default(),
			#[cfg(native)]
			push: push::View::default(),
			#[cfg(native)]
			received: received::Received::default(),
			recorder: record::Recorder::default(),
			phone_ui: PhoneUi::default(),
			peek: peek::Peek::default(),
			park: park::View::default(),
			thumbs: thumbs::Thumbs::default(),
			tabswipe: tabswipe::TabSwipe::default(),
			history: term_history::History::default(),
			launch: window::Launch::default(),
			wakes: ViewWakes::default(),
			sessions: sessions::Sessions,
			hosts: hosts::Hosts::default(),
			prefs: prefs::Prefs::default(),
			shortcuts: shortcuts::Shortcuts::default(),
			tree: files::TreeView::default(),
			insp_dock: inspector_dock::Dock::default(),
			bar: stencil_window::Menus::default(),
			secure: secure::Secure::default(),
			csd: stencil_kit::chrome::controls::WindowControls::default(),
			zoom: zoom::Zoom::default(),
			pip: pip::Pips::default(),
			glimpse: glimpse::Glimpses::default(),
			summon: summon::Summons::default(),
			needs: Box::default(),
			draft: draft::DraftEditor::default(),
			files: file::Files::default(),
			procs: procs::Procs::default(),
			sqlite: sqlite::Sqlite::default(),
			notebooks: notebook::Notebooks::default(),
			boards: board::Boards::default(),
			canvases: canvas::Canvases::default(),
			screen_hold: screen::WindowHold::default(),
			profiles: profiler::Profiles::default(),
			disasm: disasm::DisasmManager::default(),
			explorer: explorer::ExplorerManager::default(),
			github: crate::github::GitHub::default(),
			github_finding: None,
			quicklook: quicklook::QuickLook::default(),
			lightbox: lightbox::Lightbox::default(),
			#[cfg(native)]
			share_logs: share_logs::ShareLogs::default(),
			annotator: annotate::Annotator::default(),
			surface_media: surface_media::SurfaceMedia::default(),
			surface_reads: surface_read::SurfaceReads::default(),
			surface_commits: surface_commit::SurfaceCommits::default(),
			#[cfg(native)]
			plays: surface::Plays::default(),
			#[cfg(native)]
			replays: replay::Replays::default(),
			runs: runs::Runs::default(),
			automation: automation::Automation::default(),
			#[cfg(native)]
			opens: open::Opens::default(),
			links: termlinks::TermLinks::default(),
			asks: ask::Asks::default(),
			close_window: false,
			#[cfg(native)]
			daemon_ux: DaemonPrompts::default(),
			#[cfg(native)]
			hangs: hangs::Hangs::default(),
			whats_new: None,
			account: account::View::default(),
			#[cfg(desktop)]
			desktop: Desktop::default(),
			#[cfg(native)]
			report: report::View::default(),
			picture: picture::Picture::default(),
			windows: windows::Window::default(),
			#[cfg(native)]
			uploads: upload::Uploads::default(),
			#[cfg(native)]
			predictions: browser::Predictions::default(),
			#[cfg(native)]
			icons: favicons::Icons::default(),
			#[cfg(native)]
			scan: scan::Sheet::default(),
			#[cfg(unix)]
			tour: tour::Tour::default(),
			git,
			carly: carly::Carly::default(),
			plugins: crate::plugins::Window::default(),
			plugin_sheets: plugins::Sheets::default(),
			#[cfg(native)]
			syntaxes: crate::syntaxes::Listener::default(),
			#[cfg(wasm)]
			web_fonts: crate::web::fonts::Fonts::default(),
			#[cfg(wasm)]
			embed: None,
			#[cfg(unix)]
			_home: home,
		};
		#[cfg(native)]
		app.session.enable_open_routes();
		// Browser blocks draw the pages they showed before at once; headless
		// sessions leave no files and keep none.
		#[cfg(desktop)]
		if !app.session.ephemeral() {
			page_stills::install(&mut app.ui);
		}
		reactive::init(&mut app);
		services::install(&mut app);
		// Load plugin binds before the keymap is first applied.
		crate::plugins::load(
			&mut app,
			#[cfg(native)]
			installed,
		);
		shell::mount(&mut app);
		services::mount(&mut app);
		picker::mount(&mut app);
		complete::mount(&mut app);
		crumbs::mount(&mut app);
		panedrag::mount(&mut app);
		focus_follow::mount(&mut app);
		theme_picker::mount(&mut app);
		hud::mount(&mut app);
		banners::mount(&mut app);
		needs::mount(&mut app);
		notices::mount(&mut app);
		peek::mount(&mut app);
		park::mount(&mut app);
		tabswipe::mount(&mut app);
		// Ahead of the keyboard's listeners: a tap that only drops a chat
		// selection moves no keys.
		chat_select::install(&mut app);
		softkeys::mount(&mut app);
		zoom::mount(&mut app);
		pip::mount(&mut app);
		glimpse::mount(&mut app);
		summon::mount(&mut app);
		draft::mount(&mut app);
		sessions::mount(&mut app);
		hosts::mount(&mut app);
		// After the session button, at the end of the tab bar's lead.
		files::band::mount(&mut app);
		prefs::mount(&mut app);
		carly::mount(&mut app);
		link::mount(&mut app);

		// Compose the existing presentation hosts once. A view subscribes to
		// its own inputs and installs its workers and actions on its owner.
		shell::install(&mut app);
		zoom::install(&mut app);
		picker::install(&mut app);
		vtabs::install(&mut app);
		sidebar::install(&mut app);
		sessions::install(&mut app);
		picture::install(&mut app);
		hosts::install(&mut app);
		summon::install(&mut app);
		stage::install(&mut app);
		inspector_dock::install(&mut app);
		secure::install(&mut app);
		csd::install(&mut app);
		tabbar::install(&mut app);
		tabdrag::install(&mut app);
		phone::install(&mut app);
		phone_sheet::install(&mut app);
		phone_peek::install(&mut app);
		softkeys::install(&mut app);
		term_run::install(&mut app);
		term_actions::install(&mut app);
		term_select::install(&mut app);
		term_blocks::install(&mut app);
		git::install(&mut app);
		prefs::install(&mut app);
		files::install(&mut app);
		peek::install(&mut app);
		park::install(&mut app);
		find::install(&mut app);
		palette::install(&mut app);
		needs::install(&mut app);
		banners::install(&mut app);
		inbox::install(&mut app);
		notices::install(&mut app);
		#[cfg(native)]
		push::install(&mut app);
		#[cfg(native)]
		received::install(&mut app);
		attention::install(&mut app);
		link::install(&mut app);
		complete::install(&mut app);
		crumbs::install(&mut app);
		account::install(&mut app);
		#[cfg(desktop)]
		update::install(&mut app);
		#[cfg(desktop)]
		cloud::install(&mut app);
		ask::install(&mut app);
		#[cfg(native)]
		open::install(&mut app);

		file::install(&mut app);
		widgets::install(&mut app);
		tabcard::install(&mut app);
		#[cfg(native)]
		scan::install(&mut app);
		notebook::install(&mut app);
		canvas::install(&mut app);
		profiler::install(&mut app);
		disasm::install(&mut app);
		explorer::install(&mut app);
		github::install(&mut app);
		termlinks::install(&mut app);
		#[cfg(desktop)]
		{
			managed::subscribe(&mut app);
			cloud_env::install(&mut app);
			pair::install(&mut app);
			session_link::install(&mut app);
			record::install(&mut app);
			workplane::install(&mut app);
		}
		#[cfg(native)]
		{
			browser::install(&mut app);
			favicons::install(&mut app);
		}
		#[cfg(target_os = "macos")]
		webext::install(&mut app);
		carly::install(&mut app);
		draft::install(&mut app);
		services::session(&mut app);
		// Whatever rendered so far (a plugin that adds buttons as it loads)
		// drew before the views were mounted.
		app.unrendered = true;
		app
	}

	/// Picks and saves the interface language, applying even in a headless run.
	pub fn set_language(&mut self, language: stencil_i18n::LanguagePref) {
		if self.session.settings.language != language {
			self.session.settings.language = language;
			self.session.save_settings();
		}
		self.apply_language();
		self.render();
	}

	/// Applies a changed setting without clearing an unrelated harness override.
	fn apply_language(&mut self) {
		self.language = self.session.settings.language.clone();
		let locale = stencil_i18n::apply_preference(&self.language);
		if self.session.ephemeral() || stencil_i18n::pinned().is_some() {
			stencil_i18n::set_harness_locale(Some(locale));
		}
	}

	/// Publishes window and session inputs, then commits the mounted views'
	/// effects before returning to the caller.
	pub fn render(&mut self) {
		reactive::render(self, Change::Full);
		if std::mem::take(&mut self.unrendered) {
			services::ready(self);
		}
	}

	fn present(&mut self, change: Change) {
		let full = change == Change::Full;
		{
			let _span = tracing::trace_span!("present_head").entered();
			if full {
				self.stage.reclaim_terms(&mut self.session);
			}
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			clawdi::changed(self);
			if full {
				automation::forget_gone(self);
				// Closing the session shown powers off the window. A quick
				// terminal keeps its sessions and refills the emptied one.
				if !self.is_quick() {
					self.session.close_empty_spaces();
				}
			}
			if power_off::hold(self) {
				return;
			}
			self.wakes.screens_stale = false;
			if full && !self.render_host_and_theme() {
				return;
			}
		}

		reactive::issue(self, change);
		if full {
			reactive::through(self, Phase::Layout);
			bundled::pump(&mut self.ui, &self.session);
			self.needs.model.sync(&self.session, self.ui.now);
		}
		inbox::acknowledge_in_sight(self);
		reactive::through(self, Phase::Stage);
		// The focused pane now has its actual root. The chrome reads that
		// root and the stage's final focus, screen and file state together.
		if full {
			#[cfg(desktop)]
			background::sync(self);
			reactive::provide_structural(self);
		}
		reactive::through(self, Phase::Overlays);
		if full {
			file::send::note_focus(self);
			reactive::through(self, Phase::Effects);
			let _span = tracing::trace_span!("host_effects").entered();
			self.commit_host_effects();
		}
		reactive::through(self, Phase::Dialogs);
		if full {
			self.session.publish();
			reactive::provide(self);
			#[cfg(native)]
			crate::plugins::settings_rendered(self);
		}
		self.ui.render_components();
	}

	/// Sets the host config and the appearance the settings and the system
	/// select, syncs the plugin CSS and applies the phone shell. Returns false
	/// if the locale hook already performed the render.
	fn render_host_and_theme(&mut self) -> bool {
		let _span = tracing::trace_span!("host_and_theme").entered();
		if self.language != self.session.settings.language {
			self.apply_language();
		}
		if stencil_i18n::revision() != self.locale_rev {
			stencil_window::Doc::locale_changed(self);
			return false;
		}
		let settings = &self.session.settings;
		let host = stencil_ui::HostConfig {
			prefs: stencil_ui::HostPrefs {
				rubber_band:             settings.overscroll,
				finger_swipes:           !self.is_embed() && settings.three_finger_swipes,
				smooth_scroll:           settings.smooth_scroll,
				wheel_scale:             settings.wheel_scale(),
				middle_paste:            settings.middle_paste.pref(),
				pc_keys:                 settings.keyboard() == stencil_termview::Keyboard::Swapped,
				right_option_as_control: settings.right_option_as_ctrl,
			},
			..*self.ui.host_config()
		};
		self.ui.set_host_config(host);
		let reduce = self
			.session
			.settings
			.reduce_motion
			.applies(self.system_motion);
		self.ui.set_reduced_motion(reduce);
		#[cfg(native)]
		browser::apply_proxy(self);
		self.apply_text_snap();
		// Nothing to fade from before the first render.
		self.apply_theme(!self.unrendered);
		#[cfg(native)]
		app_icon::sync(self);
		plugins::sync_css(self);
		phone::apply(self);
		let root = self.ui.root();
		let mut policy = self
			.ui
			.context::<TermPolicy>(root)
			.cloned()
			.unwrap_or_else(|| TermPolicy {
				keeps: Some(std::rc::Rc::new(keys::grid_keeps)),
				pages: Some(std::rc::Rc::new(grid_pages)),
				holds: Some(std::rc::Rc::new(grid_holds)),
				take_text: Some(std::rc::Rc::new(grid_text)),
				hold_gesture: Some(std::rc::Rc::new(grid_hold)),
				queue_input: Some(std::rc::Rc::new(queue_grid_input)),
				sending: Some(std::rc::Rc::new(before_grid_send)),
				select_text: Some(std::rc::Rc::new(grid_select)),
				..TermPolicy::default()
			});
		policy.prompt_glyphs = prompt_glyphs();
		policy.plain_links = self.session.settings.link_click == LinkClick::Click;
		policy.touch_select = phone::client(self);
		policy.custom_paste = true;
		self.ui.provide(root, policy);
		true
	}

	/// Host requests consume the final state of the mounted presentations:
	/// banners and summons can already be displaying the pending toast.
	fn commit_host_effects(&mut self) {
		carly::configure(self);
		#[cfg(native)]
		daemon::offer(self);
		#[cfg(target_os = "macos")]
		daemon::renew(self);
		#[cfg(desktop)]
		self.session.toast_repo_notes();
		for toast in self.session.out.take_toasts() {
			match toast.pane {
				// The pane's banner or summoned card says it already.
				Some(id) if banners::shows(self, id) || summon::holds(self, id) => {},
				Some(id) => stencil_kit::toast_click(
					&mut self.ui,
					toast.level,
					&toast.text,
					&toast.sub,
					move |doc| {
						defer(doc, move |app| {
							app.session.focus(id);
							app.render();
						});
					},
				),
				None => stencil_kit::toast_level(&mut self.ui, toast.level, &toast.text, &toast.sub),
			}
		}
		if let Some(clip) = self.session.out.take_clipboard() {
			copy(self, clip);
		}
		if let Some(text) = self.session.out.take_primary() {
			self.ui.set_primary_selection(text);
		}
	}

	/// Pastes `text` into pane `pane` at its cursor (bracketed when its
	/// program asked; the clipboard's other `flavors` offered to one that
	/// reads pastes itself) and brings the pane's view back to the live end,
	/// as typing does ([`stencil_termview::Grid::show_input`]).
	pub fn paste_into(&mut self, pane: u64, text: &str, flavors: Vec<(String, Vec<u8>)>) {
		self.pasting(pane, |session| session.paste_into(pane, text, flavors));
	}

	/// Pastes `text`, the caption of files just pasted into pane `pane`, as
	/// [`Self::paste_into`] does but as no second paste event to a program
	/// still reading the first ([`Session::paste_caption`]).
	pub fn paste_caption(&mut self, pane: u64, text: &str) {
		self.pasting(pane, |session| session.paste_caption(pane, text));
	}

	/// Runs `paste`, a paste into pane `pane`, after the input its view holds,
	/// and brings the view back to the live end.
	fn pasting(&mut self, pane: u64, paste: impl FnOnce(&mut Session)) {
		self.stage.reclaim_terms(&mut self.session);
		if let Some(handle) = self.stage.grid_handle(pane) {
			self.stage.lend_terms(&mut self.session);
			stencil_termview::release_held(&mut self.ui, handle.root());
			self.stage.reclaim_terms(&mut self.session);
		}
		composer::send_kept(self, pane);
		// What a paste does to the composer is the program's to tell.
		composer::sent(self, pane, tern_surface::EditSent::Other);
		paste(&mut self.session);
		if let Some(handle) = self.stage.grid_handle(pane) {
			let term = self.session.term_or_mirror_mut(pane);
			handle.with_term(&mut self.ui, term, |grid, doc, term| {
				if let Some(term) = term {
					grid.show_input(doc, term);
				}
			});
		}
	}

	/// Applies queued work synchronously for commands and headless callers.
	/// Standalone sessions have no driver to signal worker completions.
	pub fn poll(&mut self) {
		if !self.wakes.connected || self.session.ephemeral() {
			self.wakes.bus.notify_all();
		} else {
			self.wakes.bus.notify(services::Capability::Session);
		}
		self.deliver_services();
		self.render_stale_screens();
	}

	/// Input that fed the screen directly also needs a render if no state
	/// change was reported. A full render clears the same dirty flag.
	#[cfg(native)]
	pub(super) fn poll_and_render_screens(&mut self) {
		self.wakes.screens_stale = true;
		self.poll();
	}

	/// Re-renders the screens' views when output left them stale.
	pub fn render_stale_screens(&mut self) {
		if std::mem::take(&mut self.wakes.screens_stale) {
			self.render_screens();
		}
	}

	/// Schedules a poll for when the plugins' earliest timer is due (one
	/// timer at a time, moved earlier when a sooner one appears).
	pub(crate) fn wake_for_plugins(&mut self, due: Instant) {
		let root = self.ui.root();
		let ms = due.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0 + 1.0;
		// In the debounce's own time: `due` is the real moment a virtual
		// deadline is that many milliseconds from, so deadlines computed at
		// different real moments only compare there.
		let at = self.ui.now + ms;
		// Even an overdue timer is still pending until its deferred poll
		// runs. Service wakes must not each queue another one.
		if self.wakes.plugin_wake.is_some_and(|armed| armed <= at) {
			return;
		}
		self.wakes.plugin_wake = Some(at);
		self.ui.debounce(root, ms, move |doc| {
			defer_tracked(doc, move |app| {
				// A service might have replaced this wake since it fired.
				if app.wakes.plugin_wake == Some(at) {
					app.wakes.plugin_wake = None;
					services::plugin_events(app);
				}
			});
		});
	}

	/// Moves a headless session's plugin clock to app time `now_ms` (the
	/// host halves' timers due by then run on their workers, which the frame
	/// waits for: [`crate::session::Session::plugin_clock_work`]), and asks
	/// for a frame when the next one comes due, so a session idling between
	/// commands fires it too. Nothing in a window, whose plugins run on real
	/// time.
	#[cfg(desktop)]
	pub(crate) fn tick_plugin_clock(&mut self, now_ms: f64) {
		let Some(due) = self.session.tick_plugin_clock(now_ms) else {
			return;
		};
		if self
			.wakes
			.plugin_due
			.is_some_and(|at| at > now_ms && at <= due)
		{
			return;
		}
		self.wakes.plugin_due = Some(due);
		// Frame and document time can have different origins.
		self.ui.wake_at(self.ui.now + (due - now_ms));
	}

	/// Schedules a poll for when the earliest held synchronized update times
	/// out: a program that never ends its block would otherwise freeze its
	/// pane until some unrelated wake.
	fn wake_for_sync(&mut self) {
		let Some(due) = self.session.sync_deadline() else {
			return;
		};
		let now = Instant::now();
		if self.wakes.sync_wake.is_some_and(|w| w > now && w <= due) {
			return;
		}
		self.wakes.sync_wake = Some(due);
		let ms = due.saturating_duration_since(now).as_secs_f64() * 1000.0 + 1.0;
		self
			.ui
			.after_for(self.stage.root(), ms, |doc| defer_tracked(doc, Self::resume_session));
	}

	/// Re-syncs the views that read panes' screens after output that
	/// changed nothing else: the stage's grids, then the line counts and
	/// sizes the widget bar, the pane rows and the tabs show, previews in
	/// tab peek and parked panes, and find's matches. The rest of the chrome,
	/// the theme and the published structure depend on the session's state
	/// alone.
	fn render_screens(&mut self) {
		let _span = tracing::trace_span!("screens").entered();
		reactive::render(self, Change::Screens);
	}

	/// The appearance the settings and the system select: which of the dark
	/// and light theme choices applies ([`crate::session::Session::theme`]).
	pub const fn wanted_theme(&self) -> Theme {
		match self.session.settings.theme {
			ThemePref::Light => Theme::Light,
			ThemePref::Dark => Theme::Dark,
			ThemePref::System => {
				if self.dark {
					Theme::Dark
				} else {
					Theme::Light
				}
			},
		}
	}

	/// Whether the dark theme choice applies.
	pub const fn dark_slot(&self) -> bool {
		matches!(self.wanted_theme(), Theme::Dark)
	}

	/// Snaps every glyph in the window to whole pixels while
	/// [`crate::settings::Settings::snap_text`] is on: `-stencil-text-snap`
	/// on the root, which elements inherit unless CSS sets their own.
	fn apply_text_snap(&mut self) {
		let snap = self.session.settings.snap_text;
		let root = self.ui.root();
		let mut style = self.ui.style(root);
		if snap {
			style.set(Property::StencilTextSnap, Keyword::Pixel);
		} else {
			style.clear(Property::StencilTextSnap);
		}
	}

	/// Shows the theme a preview picked ([`theme_picker::shown`]) without
	/// re-rendering the views, which draw from the appearance: only a
	/// preview that turns it renders them all ([`Self::render`]). With
	/// `fade`, the whole window cross-fades to it ([`Self::apply_theme`]).
	pub fn show_theme(&mut self, fade: bool) {
		if self.apply_theme(fade) {
			self.render();
		}
	}

	/// Whether the shown theme ([`theme_picker::shown`]) differs from the
	/// colors or the appearance the window wears.
	fn theme_differs(&mut self) -> bool {
		theme_picker::catalog(self);
		let shown = theme_picker::shown(self);
		self.session.themes.get(shown).is_some_and(|chosen| {
			let theme = if chosen.dark {
				Theme::Dark
			} else {
				Theme::Light
			};
			self.tint != Some(chosen.variant)
				|| self.overlay != chosen.sheet
				|| theme != self.theme
				|| Theme::current(&self.ui) != theme
				|| self.ui.preferences().dark != chosen.dark
		})
	}

	/// Sets `data-theme` to the shown look's appearance (the picker's
	/// preview, else the preferences gallery's, else the look the wanted
	/// appearance wears), and re-tints the window and the programs when
	/// the shown colors changed. True when the appearance turned.
	///
	/// The document's color scheme (`prefers-color-scheme`, `light-dark()`)
	/// follows the shown look here, with its tokens, rather than when the
	/// system's changes (the window's `preferences` keeps the scheme the
	/// document has), so a preview of the other appearance's look shows it
	/// whole: scheme, `data-theme` and tokens
	/// land in one pass, so a flip restyles each element once and the
	/// cross-fade's capture shows the old appearance whole.
	///
	/// With `fade`, once tinted, nothing changes in this frame: the window's
	/// next paint is captured and the change lands after it, the whole
	/// window (chrome and content alike) cross-fading from that capture
	/// ([`stencil_effects::screen::play_then`]; a short fade under reduced
	/// motion). No element transitions its colors: a flip restyles once. Out of
	/// sight the window paints nothing to capture: the change lands at once.
	pub(crate) fn apply_theme(&mut self, fade: bool) -> bool {
		if fade && !self.ui.occluded() && self.tint.is_some() && self.theme_differs() {
			// One capture covers every change asked for before it lands:
			// the change applies whatever the shown theme is by then.
			if !stencil_effects::screen::capture_pending(&self.ui) {
				stencil_effects::screen::play_then(
					&mut self.ui,
					stencil_effects::screen::ScreenTransition::FADE,
					|doc| defer(doc, |app| app.show_theme(false)),
				);
			}
			return false;
		}
		theme_picker::catalog(self);
		let shown = theme_picker::shown(self);
		let Some(chosen) = self.session.themes.get(shown) else {
			return false;
		};
		let (variant, sheet, theme) = (
			chosen.variant,
			chosen.sheet.clone(),
			if chosen.dark {
				Theme::Dark
			} else {
				Theme::Light
			},
		);
		let mut turned = theme != self.theme || Theme::current(&self.ui) != theme;
		if turned {
			self.theme = theme;
			theme.apply(&mut self.ui);
			git::theme_changed(self);
		}
		let scheme = theme == Theme::Dark;
		if self.ui.preferences().dark != scheme {
			let preferences = self.ui.preferences();
			self
				.ui
				.set_preferences(stencil_ui::Preferences { dark: scheme, ..preferences });
			turned = true;
		}
		if self.tint != Some(variant) || self.overlay != sheet {
			self.tint = Some(variant);
			theme_picker::tint(self, &variant, sheet.as_deref());
			picker::sync_style(self);
			self.overlay = sheet;
			self.session.set_colors(crate::profile::theme(&variant));
		}
		self
			.session
			.set_surface_view(theme == Theme::Dark, self.ui.reduced_motion);
		stage::sync_profiles(self);
		turned
	}
}

#[derive(Clone, Copy)]
struct GridOwner {
	id:   u64,
	grid: GridHandle,
}

/// The grid containing a key target, including its surface widgets.
fn owning_grid(doc: &Document, node: NodeId) -> Option<GridHandle> {
	doc.ancestors(node)
		.find_map(|n| doc.state::<GridOwner>(n).map(|owner| owner.grid))
}

/// The grid whose input `node` is: the focused grid when `node` has the
/// keys.
fn input_grid(doc: &Document, node: NodeId) -> Option<GridHandle> {
	let grid = owning_grid(doc, node)?;
	grid
		.get(doc)
		.is_some_and(|g| g.input() == node)
		.then_some(grid)
}

/// Subscribes `grid`'s root to [`TermAction`] emissions from
/// `stencil-termview`.
pub(super) fn wire_grid_actions(doc: &mut Document, grid: GridHandle, id: u64) {
	doc.set_state(grid.root(), GridOwner { id, grid });
	chat_select::listen(doc, grid.root(), id);
	doc.on_action::<TermAction>(grid.root(), move |doc, action| {
		let action = action.clone();
		// Typing and scrubbing restyle what they touch; the rest may
		// change what any view shows.
		if matches!(action, TermAction::Typed | TermAction::Scrubbed(_)) {
			defer_tracked(doc, move |app| handle_term_action(app, id, action));
		} else {
			defer(doc, move |app| handle_term_action(app, id, action));
		}
		true
	});
}

/// Dispatches one [`TermAction`] emitted by pane `id`'s terminal grid.
fn handle_term_action(app: &mut Tern, id: u64, action: TermAction) {
	match action {
		TermAction::Menu(menu) => grid_menu(app, id, menu),
		TermAction::RequestPaste => {
			let id = app.session.mirror_host(id).unwrap_or(id);
			if app.session.focus_id() != Some(id) {
				app.session.focus(id);
				app.render();
			}
			app.input.paste = Some(Paste::Pane);
		},
		TermAction::Back => grid_back(app, id),
		TermAction::Typed => grid_typed(app, id),
		TermAction::Selected => grid_selected(app, id),
		TermAction::CopyPromptDirectory => commands::copy_working_directory(app, id),
		TermAction::OpenUrl { url, mods } => open_url(app, id, &url, mods),
		TermAction::LinkRested(url) => link_rested(app, id, &url),
		TermAction::OpenHyperlink { url, mods } => open_hyperlink(app, id, &url, mods),
		TermAction::Output(text) => commands::open_output(app, id, text),
		TermAction::Control(control) => term_blocks::control(app, control),
		TermAction::TouchSelect(what) => term_select::event(app, id, what),
		TermAction::Scrubbed(scrub) => {
			touch::haptic(app, match scrub {
				stencil_termview::Scrub::Grab => touch::Haptic::Light,
				stencil_termview::Scrub::Turn => touch::Haptic::Selection,
			});
		},
		TermAction::Paste(text) => window::paste_text(app, id, text),
	}
}

/// A tmux pane mirror's overlay grid opens its host pane's menu.
fn grid_menu(app: &mut Tern, id: u64, mut menu: GridMenu) {
	let host = app.session.mirror_host(id);
	if host.is_none() {
		// A mirror's commands aren't its host pane's.
		menu.command = app
			.stage
			.grid(&app.ui, id)
			.and_then(|grid| grid.command_under(&app.ui, menu.y));
	}
	let id = host.unwrap_or(id);
	if term_blocks::sha_menu(app, id, menu.x, menu.y) {
		return;
	}
	let copy = tern_surface::EditOp::Command(stencil_ui::EditCommand::Copy);
	menu.selected = menu.selected || composer::accepts(app, copy);
	menus::pane_menu(app, id, menu);
}

/// Tern's Python, Node and Go marks.
fn prompt_glyphs() -> stencil_termview::PromptGlyphs {
	use tern_icons::Icon;
	stencil_termview::PromptGlyphs {
		python: Icon::AppPython.any(),
		node:   Icon::AppNode.any(),
		go:     Icon::AppGo.any(),
	}
}

/// What pane `root`'s grid asks of the app, as the app published it for
/// dispatch (`keys::publish`).
fn grid_keys(doc: &Document, root: NodeId) -> Option<(u64, keys::PaneKeys)> {
	let &GridOwner { id, .. } = doc.state::<GridOwner>(root)?;
	Some((id, keys::KeyContext::current(doc)?.pane(id)))
}

/// `TermPolicy::pages`: the pane's surfaces page its scrollback.
fn grid_pages(doc: &Document, root: NodeId) -> bool {
	grid_keys(doc, root).is_some_and(|(_, keys)| keys.pages)
}

/// `TermPolicy::holds`: the pane's chat agent, starting, is not ready for
/// `input` ([`composer::hold`]).
fn grid_holds(doc: &mut Document, root: NodeId, input: Sending<'_>) -> bool {
	let Some((id, keys)) = grid_keys(doc, root) else {
		return false;
	};
	if !keys.hold.holds(input) {
		return false;
	}
	if keys.hold == composer::Hold::All {
		defer(doc, move |app| composer::held(app, id));
	}
	true
}

/// `TermPolicy::take_text`: text typed or committed into the grid that is
/// not the program's: dropped while a chat's web page has the keyboard,
/// one character the extra keys hold modifiers for, a Space accepting the
/// composer's suggestion on a phone, or the composer's.
fn grid_text(doc: &mut Document, root: NodeId, text: &str) -> bool {
	let Some(ctx) = keys::KeyContext::current(doc) else {
		return false;
	};
	if ctx.web() {
		return true;
	}
	let mut chars = text.chars();
	let one = chars.next().is_some() && chars.next().is_none();
	if one && ctx.extra_held() {
		let text = text.to_owned();
		defer(doc, move |app| {
			extrakeys::text(app, &text);
		});
		return true;
	}
	if ctx.composer_inserts() {
		let Some(&GridOwner { id, .. }) = doc.state::<GridOwner>(root) else {
			return false;
		};
		let text = text.to_owned();
		defer(doc, move |app| {
			// Over a picker's selected query the edit only clears it: the
			// text itself is still the program's.
			if !composer::insert(app, &text) {
				grid_sending(app, id, Sending::Text(&text));
				if let Some(term) = app.session.pane_mut(id).and_then(|p| p.term.as_mut()) {
					term.write(text.as_bytes());
				}
			}
		});
		return true;
	}
	text == " " && extrakeys::row_shown(doc) && accept_suggestion(doc, root)
}

/// Accepts the suggestion omp's empty prompt shows in grid `root` by the
/// `→` omp takes it with; false when there is none, or a key accepting it
/// went already ([`tern_surface::View::take_suggestion`]).
fn accept_suggestion(doc: &mut Document, root: NodeId) -> bool {
	let Some(&GridOwner { id, grid }) = doc.state::<GridOwner>(root) else {
		return false;
	};
	// A paste on its way fills the prompt first.
	if window::input_waits(doc, id) {
		return false;
	}
	let taken = grid
		.with(doc, |_, doc, term| {
			term
				.and_then(|term| composer::omp_prompt(term.screen()))
				.is_some_and(|live| tern_surface::View::take_suggestion(doc, root, live))
		})
		.unwrap_or(false);
	if taken {
		stencil_termview::press_key(doc, root, stencil_term::Key::Right);
	}
	taken
}

/// Queues input already routed to a terminal behind that pane's pending paste.
fn queue_grid_input(doc: &mut Document, root: NodeId, input: Sending<'_>) -> bool {
	let Some(&GridOwner { id, .. }) = doc.state::<GridOwner>(root) else {
		return false;
	};
	window::queue_grid_input(doc, id, input)
}

/// Opens the collapsed question that has grid `root`'s keys as `input` is
/// about to go to it, the terminal lent to the document. True when the input
/// must be dropped, which would have answered the question unseen.
fn expand_ask(doc: &mut Document, root: NodeId, input: Sending<'_>) -> bool {
	let Some(&GridOwner { grid, .. }) = doc.state::<GridOwner>(root) else {
		return false;
	};
	grid.with(doc, |_, doc, term| {
		term
			.and_then(|term| term.screen().surfaces().live())
			.is_some_and(|live| {
				let typing = !matches!(input, Sending::Key(..));
				tern_surface::View::expand_ask(doc, root, live, typing)
			})
	}) == Some(true)
}

/// TermPolicy calls this while the terminal is lent to the document and
/// before it writes the current key. Only the window effects can wait. True
/// when the input opened a collapsed question rather than answer it unseen.
fn before_grid_send(doc: &mut Document, root: NodeId, input: Sending<'_>) -> bool {
	let Some(&GridOwner { id, grid }) = doc.state::<GridOwner>(root) else {
		return false;
	};
	if expand_ask(doc, root, input) {
		return true;
	}
	grid.with(doc, |_, doc, term| {
		if let Some(term) = term
			&& let Some(live) = term.screen().surfaces().live()
		{
			// Text on its way fills the prompt: a suggestion still drawn there
			// is none for a Space after it to accept.
			if !matches!(input, Sending::Key(..)) {
				tern_surface::View::take_suggestion(doc, root, live);
			}
			if let Some(text) = tern_surface::View::take_kept(doc, root, live) {
				term.write(text.as_bytes());
			}
		}
	});
	// The summoned stack and the composer show what was sent themselves.
	match input {
		Sending::Key(key, mods, base) => {
			defer_tracked(doc, move |app| grid_sending(app, id, Sending::Key(key, mods, base)))
		},
		Sending::Text(text) => {
			let text = text.to_owned();
			defer_tracked(doc, move |app| grid_sending(app, id, Sending::Text(&text)));
		},
		Sending::Paste(text) => {
			let text = text.to_owned();
			defer_tracked(doc, move |app| grid_sending(app, id, Sending::Paste(&text)));
		},
	}
	false
}

pub(crate) fn grid_sending(app: &mut Tern, id: u64, input: Sending<'_>) {
	broadcast::typed(app, id, input);
	needs::attend(app, id);
	summon::sending(app, id, input);
	composer::sending(app, id, input);
}

fn grid_select(doc: &mut Document, root: NodeId, anchor: usize, focus: usize) -> bool {
	let Some(&GridOwner { id, grid }) = doc.state::<GridOwner>(root) else {
		return false;
	};
	if grid
		.get(doc)
		.and_then(|grid| doc.host_text(grid.input()))
		.is_none()
	{
		return false;
	}
	defer(doc, move |app| {
		composer::select(app, id, anchor, focus);
	});
	true
}

fn grid_typed(app: &mut Tern, id: u64) {
	tabbar::typed(app);
	summon::typed(app);
	pip::typed(app, id);
	park::dodge(app);
}

/// A `file://` link, or a target that is a path (`./README.md`,
/// `docs/a.md:12`, `~/x`: relative to the pane's directory), opens the
/// file in a file block (⌥: beside, else the default place; a host that
/// is not this machine resolves to the pane's host), a folder on this
/// machine in the Files pane; a path that is not there on this machine
/// is a toast naming it. A web link opens
/// where [`crate::settings::Settings::link_target`] says (⌥: the other
/// place), anything else through the window's system integration (a
/// failure becomes a toast). Surface links (`surface::Ask::Open`) open
/// here too. Plugins' `tern.route.link` handlers decide first
/// ([`routed_link`]), and their `tern.route.open` handlers see the
/// files.
pub(super) fn open_url(app: &mut Tern, id: u64, url: &str, mods: stencil_ui::Modifiers) {
	open_url_from(app, id, url, mods, LinkOrigin::InApp);
}

/// A plugin can change the target, but not where the request came from.
#[derive(Clone, Copy)]
enum LinkOrigin {
	InApp,
	System,
}

fn open_url_from(
	app: &mut Tern,
	id: u64,
	url: &str,
	mods: stencil_ui::Modifiers,
	origin: LinkOrigin,
) {
	// A link in a tmux pane mirror's overlay opens from its host pane.
	let id = app.session.mirror_host(id).unwrap_or(id);
	if app.is_embed() || !routed_link(app, id, url, mods, origin) {
		follow_link(app, id, url, mods, true, origin);
	}
}

/// Readies the server of a web link the pointer rests on, when a click
/// would open it in a browser block ([`browser::warm_link`]).
fn link_rested(app: &mut Tern, id: u64, url: &str) {
	if app.is_embed() {
		return;
	}
	let id = app.session.mirror_host(id).unwrap_or(id);
	browser::warm_link(app, id, url);
}

/// [`open_url`] once [`ask::hyperlink`] allows it.
fn open_hyperlink(app: &mut Tern, id: u64, url: &str, mods: stencil_ui::Modifiers) {
	let link = url.to_owned();
	ask::hyperlink(app, url, move |app| open_url(app, id, &link, mods));
}

/// omp's subagent view goes up to the subagent's parent, as its crumb
/// (or, under the main session, its `esc main` pill) does.
fn grid_back(app: &mut Tern, id: u64) {
	let Tern { session, stage, .. } = app;
	let Some(term) = session.term_or_mirror_mut(id) else {
		return;
	};
	let Some(surface) = term.screen().surfaces().live() else {
		return;
	};
	let backed = stage
		.surfaces_only_mut(id)
		.and_then(|v| v.live_mut(term))
		.is_some_and(|view| view.back(surface));
	if backed {
		app.render();
	}
}

/// Copy on select, when the setting asks for it.
fn grid_selected(app: &mut Tern, id: u64) {
	if app.session.settings.copy_on_select {
		keys::copy(app, id);
	}
}

/// `TermPolicy::hold_gesture`: a finger's long press on a link the phone
/// marks previews it ([`path_preview::hold`]) instead of selecting the word.
fn grid_hold(doc: &mut Document, root: NodeId, x: f32, y: f32) -> bool {
	let Some(&GridOwner { id, .. }) = doc.state::<GridOwner>(root) else {
		return false;
	};
	if !termlinks::marked_at(doc, root, x, y) {
		return false;
	}
	defer(doc, move |app| {
		path_preview::hold(app, id, x, y);
	});
	true
}

/// Runs what the plugins' `tern.route.link` handlers decide for link `url`
/// clicked in pane `id` with `mods` held: a plugin block (beside the pane
/// with ⌥), another URL (handled built-in, routes not asked again), a path
/// (opened in a file block on the pane's host), or nothing more. False when
/// no handler decided, so the caller's own handling runs.
fn routed_link(
	app: &mut Tern,
	id: u64,
	url: &str,
	mods: stencil_ui::Modifiers,
	origin: LinkOrigin,
) -> bool {
	use crate::plugins::{Decision, LinkRequest, Mods};
	let link = LinkRequest {
		url:  url.to_owned(),
		pane: app.session.pane(id).map(|p| p.id),
		mods: Mods { cmd: mods.primary, alt: mods.alt, shift: mods.shift, ctrl: mods.secondary },
	};
	let how = if mods.alt {
		file::Where::Beside
	} else {
		file::Where::Default
	};
	match crate::plugins::route_link(app, &link) {
		None => return false,
		Some(Decision::Handled) => {},
		Some(Decision::Url(url)) => follow_link(app, id, &url, mods, false, origin),
		Some(Decision::Path { path, how: named }) => {
			let host = crate::session::hosts::host_of(id);
			let how = named
				.and_then(|h| crate::plugins::how(&h, app.session.focus_id()))
				.unwrap_or(how);
			let file = file::FileRef { host, path: std::path::PathBuf::from(path) };
			file::look_up(app, file, move |app, file, _| {
				file::open_resolved(app, file::Open::new(file, how), false);
			});
		},
		Some(Decision::Block { kind, args }) => {
			let (host, cwd) = match app.session.pane(id) {
				Some(pane) => (crate::session::hosts::host_of(id), Some(pane.dir.path.clone())),
				None => (app.session.current_host(), None),
			};
			if cwd.is_some() {
				app.session.focus(id);
			}
			app.session.routed_plugin_block(host, &kind, args, cwd, how);
		},
	}
	app.render();
	true
}

/// The built-in handling of link `url` in pane `id` with `mods` held
/// ([`open_url`]): an in-page `#fragment` the pane's Markdown
/// heading it names ([`reveal_heading`]), the pane or tab a `tern://` link
/// names ([`jump::follow`]), a file in a file block
/// (`routes`: through the plugins' `tern.route.open` handlers first), a
/// folder in the Files pane, a web link in a browser block or the browser
/// (a remote host's `localhost` through a forwarded port, when
/// [`crate::settings::Settings::forward_localhost_links`] says so),
/// anything else but a [`plugin_scheme`] through the system, except a
/// `tern:` link the system itself handed over ([`LinkOrigin::System`]),
/// which shows an error. A file or folder on this machine opens once its
/// disk answered ([`file::look_up`]).
fn follow_link(
	app: &mut Tern,
	id: u64,
	url: &str,
	mods: stencil_ui::Modifiers,
	routes: bool,
	origin: LinkOrigin,
) {
	if url.starts_with('#') {
		if !reveal_heading(app, id, url) {
			tracing::debug!(fragment = url, "no heading the link names in the pane");
		}
		return;
	}
	#[cfg(wasm)]
	if app.is_embed() {
		crate::web::embed::open_url(app, url);
		return;
	}
	if jump::follow(app, id, url) {
		return;
	}
	let host = crate::session::hosts::host_of(id);
	let (target, written) = match file::file_url(url, host, file::pane_dir(app, id)) {
		Some(target) => (Some(target), false),
		None => (file::link_path(app, id, url), true),
	};
	if let Some((path, line, col)) = target {
		let named = file::FileRef { host, path };
		file::look_up(app, named.clone(), move |app, file, kind| {
			if written && kind == crate::pathlink::Kind::Missing {
				app.session.out.toast(crate::session::Toast {
					level: stencil_kit::ToastLevel::Error,
					text:  stencil_i18n::tr!("core.view.file_not_found").into_owned(),
					sub:   named.path.display().to_string(),
					pane:  Some(id),
				});
				app.render();
				return;
			}
			app.session.focus(id);
			if kind == crate::pathlink::Kind::Dir {
				files::open_dir(app, &named);
				return;
			}
			let how = if mods.alt {
				file::Where::Beside
			} else {
				file::Where::Default
			};
			let open = file::Open { file, line, col, how };
			if routes {
				file::open_found(app, open, |_, _| {});
			} else {
				file::open_resolved(app, open, true);
			}
		});
		return;
	}
	// A GitHub page opens in a GitHub block; ⌥ opens it as a web page,
	// where web links open.
	let github_page =
		app.session.settings.github_links && crate::github::Target::parse(url).is_some();
	if !mods.alt && github::route(app, id, url) {
		return;
	}
	#[cfg(desktop)]
	if app.session.settings.forward_localhost_links && app.session.forwards_page(host, url) {
		if mods.alt {
			app.session.focus(id);
			browser::open(app, url);
		} else {
			browser::open_forwarded(app, host, url);
		}
		return;
	}
	let in_tern = app.session.settings.link_target.in_tern(url);
	if browser::is_web(url) && in_tern != (mods.alt && !github_page) {
		app.session.focus(id);
		browser::open(app, url);
	} else if plugin_scheme(url) {
		tracing::info!(url, "no plugin claimed the link; dropped");
	} else {
		match origin {
			// The system would hand this back to Tern, even after a plugin
			// redirect. An in-app click can still reach the registered instance.
			#[cfg(native)]
			LinkOrigin::System if own_scheme(url) => {
				stencil_kit::toast_level(
					&mut app.ui,
					stencil_kit::ToastLevel::Error,
					&stencil_i18n::tr!("stage.session_link.tern_can_t_open_this_link"),
					"",
				);
				app.render();
			},
			_ => app.system.open_url(url),
		}
	}
}

/// Scrolls pane `id` to the Markdown heading link fragment `fragment`
/// names ([`heading_in`]: an agent chat's, a plugin view's, any `.md` view
/// it draws). False when the pane shows none.
pub(crate) fn reveal_heading(app: &mut Tern, id: u64, fragment: &str) -> bool {
	let Some(heading) = app
		.stage
		.pane_root(id)
		.and_then(|pane| heading_in(&app.ui, pane, fragment))
	else {
		return false;
	};
	app.ui
		.scroll_into_view(heading, stencil_ui::ScrollBlock::Start);
	true
}

/// The heading of a Markdown view under `root` link fragment `fragment`
/// names, anchored as GitHub anchors headings ([`stencil_markdown::anchor`]:
/// each view's repeated headings numbered `-1`, `-2`, …): the first that
/// matches, in document order.
fn heading_in(doc: &Document, root: NodeId, fragment: &str) -> Option<NodeId> {
	use stencil_markdown::anchor::{self, Slugger};
	let want = anchor::fragment(fragment);
	let headings = doc.query_all(".md [data-anchor]").ok()?;
	// Each view numbers its own repeats.
	let mut views: Vec<(NodeId, Slugger)> = Vec::new();
	headings.into_iter().find(|&h| {
		if !doc.inclusive_ancestors(h).any(|n| n == root) {
			return false;
		}
		let Some(slug) = doc
			.attr(h, "data-anchor")
			.and_then(|v| v.text())
			.map(std::borrow::Cow::into_owned)
		else {
			return false;
		};
		let Some(view) = doc.closest(h, ".md") else {
			return false;
		};
		let at = if let Some(at) = views.iter().position(|(v, _)| *v == view) {
			at
		} else {
			views.push((view, Slugger::default()));
			views.len() - 1
		};
		views[at].1.unique(&slug) == want
	})
}

/// `url` is in one of Tern's plugin schemes (`tern-<plugin>:`), which no
/// other application handles: one no plugin claims is dropped, not handed
/// to the system.
fn plugin_scheme(url: &str) -> bool {
	url.split_once(':').is_some_and(|(scheme, _)| {
		scheme.len() > "tern-".len()
			&& scheme
				.get(.."tern-".len())
				.is_some_and(|s| s.eq_ignore_ascii_case("tern-"))
			&& scheme
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
	})
}

/// The `tern:` scheme registered with the system, not a plugin's `tern-…:`.
#[cfg(native)]
fn own_scheme(url: &str) -> bool {
	use crate::daemon::remote::pair::SCHEME;

	url.trim_start()
		.split_once(':')
		.is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(SCHEME))
}

#[cfg(test)]
mod tests;
