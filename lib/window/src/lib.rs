//! The generic Stencil app runtime: every app is a [`Doc`] plus an
//! [`App`] impl, and gets the same window
//! driver and command line. `stencil-harness` adds the headless session,
//! scenarios, the control protocol and the `shot`, `serve` and `ctl`
//! commands on top.
//!
//! - [`DocWindow`] runs a document in a `stencil-platform` window: GPU surface
//!   and renderer, input translation ([`translate`]), `-webkit-app-region`
//!   dragging, host sync ([`HostSync`]), frame pacing, frame timing
//!   (`STENCIL_PERF`), frozen timelines and, with a control channel
//!   ([`set_channels`]: the harness's live control hub), control lines.
//! - [`cli::run`] is every app's command line (window, `register` /
//!   `unregister` of its URL schemes and file types for the current user,
//!   `bundle` into a macOS `.app`; the harness's command line adds `shot`,
//!   `serve`, `ctl` and `--control`); [`#[app]`](app) on an app's boot function
//!   implements [`App`] and emits the `main` calling it, and on wasm32 the
//!   exported `mount` a web page calls instead (`web::mount`: the same
//!   identity, boot and extensions on a `<canvas>`). The runtime sets the app's
//!   identity ([`App::identity`]: id, display name and packaging metadata),
//!   associations (its [`App::BUNDLE`]'s) and web view policy
//!   (`App::WEB_VIEWS`, the `webview` feature) before anything else, and takes
//!   `--open-url` / `--open-file` out of the launch's arguments (and of a
//!   single-instance app's forwarded second launches), delivering them as
//!   `system`'s `SystemEvent::OpenUrl` / `SystemEvent::OpenFiles` once the
//!   document is attached.
//! - [`Menus`] are a document's native menus (Electron's application and window
//!   menus, context menus, Dock menu and tray): the app keeps them in its
//!   document and changes them from any handler; [`DocWindow`] installs them in
//!   the window (on Linux and Android, which have no native context menus, the
//!   app's [`Extension`]s draw them in the document, modal like native ones),
//!   and chosen items arrive at [`Doc::menu_action`] on every driver (headless
//!   through the scenario `menu` command).
//! - Tooltips are in-app: the document decides when the hovered element's
//!   `title` shows
//!   ([`InputState::tooltip`](stencil_ui::input::InputState::tooltip)), and
//!   every driver runs the app's [`Extension`]s per document after each update
//!   ([`Extension::updated`]), one of which draws it (`stencil-kit`'s
//!   `chrome::Chrome`: a glass overlay, shortcuts as keycaps); timing is the
//!   document's, so headless `hover SEL` + `wait 700` shows it.
//! - [`Extension`]s are the runtime behaviour an app adds around each document
//!   (`#[app(extensions = [...])]`, [`App::extensions`]): every driver builds a
//!   fresh [`Extensions`] per document and calls them where it updates the
//!   document, shows a context menu in it and routes input while one holds it.
//! - [`Plugin`]s are the process-wide registrations an app's sheets and views
//!   need (`#[app(plugins = [...])]`: native effects, markdown, model fences):
//!   registered in that order before the app boots ([`App::register_plugins`])
//!   and installed on its document as the app makes its [`Document`]
//!   ([`App::new_ui`]).
//! - Touch, pen and trackpad gestures: every pointer event carries its pointer
//!   (mouse, pen or finger, id, pressure, tilt), and trackpad pinches,
//!   rotations, smart magnify, swipes and Force Touch pressure arrive as their
//!   own events ([`translate`]: a pinch is a `Magnify` scale step, never a
//!   Ctrl+wheel); the document does touch's defaults (tap, scroll with
//!   momentum, long-press menu, two-finger pinch). Headless and over
//!   `--control`, the scenario's `pinch`, `rotate`, `smart-magnify`, `swipe`,
//!   `force-click` and `touch` commands play them.
//! - Accessibility: while an assistive technology reads a window, [`DocWindow`]
//!   keeps the host's AccessKit tree of the document current (a complete tree
//!   on activation, then one per frame that changed it) and routes the actions
//!   it requests (press, focus, scroll, set value, …) to the document. `ctl
//!   a11y` prints that tree on every driver, and the scenario's `a11y ACTION
//!   SELECTOR [VALUE]` performs those actions.
//! - System drag and drop (Electron's HTML5 drops and `startDrag`): drags over
//!   a window reach the document as HTML5 drag events (`DragEnter`, `DragOver`,
//!   `DragLeave`, `Drop` at the element under the pointer), and [`DocWindow`]
//!   answers the system with the operation the `DragOver` handlers chose; a
//!   document drags its data out with
//!   [`Document::start_drag`](stencil_ui::Document::start_drag) from a press
//!   handler (on the web only the primary `PointerDown` of a mouse or pen
//!   leaves the page; a later one stays inside it as below), [`HostSync`] hands
//!   it to the host, and the outcome reaches the source element as `DragEnd`.
//!   iOS and Android drag nothing out of the window: there the drag follows the
//!   press inside it
//!   ([`Document::drag_inside`](stencil_ui::Document::drag_inside)), over the
//!   same events. Headless (and over `--control`), the scenario's `drop TARGET
//!   …` plays a drag from another app and fails when the target rejects it,
//!   `drag-end [OP]` ends the document's drag out, and `ctl stats` shows it
//!   (`drag`).
//! - Native views (`stencil-webview`'s web views, Electron's `WebContentsView`)
//!   are the extensions': the document keeps a slot per element showing one,
//!   and the extension owning it keeps its native views in step after every
//!   event, wake and frame ([`Extension::synced`](crate::Extension::synced)),
//!   stages their geometry with each frame so it goes out in the transaction
//!   the frame presents in ([`Extension::stage`](crate::Extension::stage)),
//!   takes the host events that are theirs
//!   ([`Extension::host_event`](crate::Extension::host_event)) and, on Linux,
//!   has the window draw a view's own context menu
//!   ([`Extension::menu`](crate::Extension::menu)). `tree` marks their elements
//!   with what the view shows (`web`).
//! - Optional services are extensions that find what they serve among the
//!   document's [`Doc::SERVICES`]. The `system` module (the `system` feature)
//!   is a document's system integration (Electron's `dialog`, `shell`,
//!   `Notification`, clipboard writes, Dock / taskbar and window state, recent
//!   documents, `globalShortcut`, `powerSaveBlocker`, accent color and
//!   displays, share UI, URL-scheme / file-type registration, the global input
//!   monitor, privacy permissions and sounds): handlers call its `System`
//!   without a [`Host`], its `Integration` extension pushes the requests after
//!   every event, wake and frame, and the answers arrive at its
//!   `HasSystem::system_event` on every driver. Headless sessions record every
//!   request (`ctl system`) and answer them deterministically through its words
//!   (`dialog open /a`, `dialog button 1 checked`, `notification-click ID`,
//!   `global-shortcut ACCEL`, `global-input key`, `permission accessibility
//!   on`, `open-files`, `power lock`, `push-token TOKEN`, `live-activity-answer
//!   ID ASK ANSWER`, `share-finish SERVICE`, …); registration there only flips
//!   the recorded state.
//! - `stencil-secrets` is the app's secure storage (Electron's `safeStorage`
//!   and keychain secrets), for handlers and workers: the system's store under
//!   the app id in a window (owner-only files under the app's state directory
//!   instead in an ad-hoc signed or unsigned macOS build, which the keychain
//!   would re-ask about after every rebuild), a fresh in-memory store per boot
//!   headless (its extension's `secrets` word lists the account names of both,
//!   never values).
//! - Spell checking (Chromium's spellcheck in Electron text fields) is
//!   `stencil-spelling`'s `Spelling` extension: windows check the fields
//!   [`stencil_ui`] queues with the platform checker on a worker thread
//!   (debounced, latest text per field, stale results dropped); headless
//!   sessions check synchronously against a deterministic dictionary its
//!   `spelling WORD[=GUESS,…]…` / `spelling off` word sets, and `ctl tree`
//!   lists a field's `misspelled` words. Its `text_field_menu` opens the
//!   Electron-style text-field context menu (guesses, `Learn Spelling`, `Ignore
//!   Spelling`, edit roles) and `text_field_action` handles its rows from
//!   [`Doc::menu_action`].
//!
//! ```ignore
//! // The app crate:
//! #[stencil_window::app(name = "example", id = "com.example.app", world = World, window = options)]
//! pub fn boot(args: &[String], mode: Mode) -> Result<Example, String> { … }
//!
//! // Its src/main.rs:
//! use stencil_example::main;
//! ```
//!
//! An app with no [`Doc`] hooks of its own needs no app type: its boot
//! function returns the [`Document`] (made with `Document::new()`), and
//! [`#[app]`](app) generates the app, `Page` (the document in its `ui`
//! field). Motion that CSS cannot express runs from the document's own
//! callbacks: [`Document::on_refresh`] on every frame until it returns `true`
//! (reading the frame's document time, `doc.now`), [`Document::after_for`]
//! on the first frame its delay has passed. Document time is ms since the
//! first frame, where CSS animations start too: 0 on it, and in a harness
//! scenario `wait MS` ends on a frame at exactly `MS`, so a shot taken
//! there shows CSS animations and `doc.now` at the same `MS`.
//!
//! ```ignore
//! #[stencil_window::app(name = "hello", id = "com.example.hello", window = options, harness)]
//! fn boot(_args: &[String], _mode: Mode) -> Result<Document, String> {
//! 	let mut ui = Document::new();
//! 	let mut count = NodeId::default();
//! 	let body = ui.body();
//! 	ui!(retain &mut ui, body => <p ref={&mut count}>"0%"</p>);
//! 	// Counts to 100% over the first two seconds.
//! 	ui.on_refresh(move |doc| {
//! 		let p = (doc.now / 2000.0).min(1.0);
//! 		doc.set_text(count, &format!("{}%", (p * 100.0).round()));
//! 		p >= 1.0
//! 	});
//! 	Ok(ui)
//! }
//! ```
//!
//! Menus live in the document and report back through its hooks:
//!
//! ```ignore
//! impl Doc for Notes {
//! 	fn menus(&mut self) -> Option<&mut Menus> {
//! 		Some(&mut self.menus)
//! 	}
//!
//! 	fn menu_action(&mut self, id: &str) {
//! 		match id {
//! 			"wrap" => {
//! 				self.wrap = !self.wrap;
//! 				// Menus are data: install the new state.
//! 				self.menus.set_bar(Some(self.bar()));
//! 			},
//! 			"delete" => self.delete_selection(),
//! 			_ => {},
//! 		}
//! 	}
//! }
//!
//! // In a secondary-button `PointerDown` handler:
//! let menu = Menu::new().item(Action::new("delete", "Delete").keys("Backspace"));
//! notes.menus.popup(menu, event.x, event.y);
//! ```
//!
//! So do dialogs and other system calls (the `system` module); a dialog's
//! answer runs the continuation its call gave:
//!
//! ```ignore
//! // In a click handler:
//! let pick = OpenDialog { multiple: true, ..OpenDialog::default() };
//! notes.system.open_dialog_then(pick, |notes: &mut Notes, result| {
//! 	if let DialogResult::Open { files, .. } = result {
//! 		notes.import_files(&files);
//! 	}
//! });
//! notes.system.set_badge(Some("3"));
//!
//! impl Doc for Notes {
//! 	const SERVICES: &'static [Service] = &[system::service::<Self>()];
//! }
//!
//! impl HasSystem for Notes {
//! 	fn system(&mut self) -> &mut System {
//! 		&mut self.system
//! 	}
//!
//! 	fn system_event(&mut self, event: &SystemEvent) {
//! 		match event {
//! 			SystemEvent::Failed { error, .. } => self.toast(error.to_string()),
//! 			_ => {},
//! 		}
//! 	}
//! }
//!
//! // Headless: `click .import`, then `dialog open /tmp/a.md /tmp/b.md`.
//! ```
//!
//! The control protocol (`stencil-harness`'s, the same on a headless `serve`
//! and a live window) takes one command per line: scenario commands, the
//! app's extensions' words ([`Extension::commands`], written in a
//! [`grammar`]) and the app's world commands, plus inspection commands. A
//! window takes them through its control channel ([`set_channels`]), its
//! extensions through [`Driver::run`].
// The perf report's `json!` (`perf.rs`) nests deeper than the macro's
// default limit.
#![recursion_limit = "256"]
// `#[derive(Grammar)]` names this crate `::stencil_window`, here too.
extern crate self as stencil_window;

mod app;
#[cfg(native)]
mod boot;
#[cfg(native)]
mod bundle;
#[cfg(native)]
mod channel;
#[cfg(native)]
pub mod cli;
mod clipboard;
mod convert;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod cursors;
#[cfg(native)]
mod driver;
mod extension;
#[cfg(native)]
mod gpu_env;
#[cfg(any(target_os = "linux", all(test, target_os = "macos")))]
mod gpu_recovery;
pub mod grammar;
#[cfg(native)]
mod hooks;
#[cfg(native)]
mod hung_gpus;
mod i18n;
mod launch;
mod menus;
#[cfg(native)]
mod pane;
pub mod perf;
mod resample;
mod shared;
#[cfg(feature = "system")]
pub mod system;
pub mod tap;
#[cfg(wasm)]
pub mod web;
mod window;

pub use app::{App, Mode};
#[cfg(target_os = "linux")]
pub use boot::GPU_RETRY_ENV;
#[cfg(desktop)]
pub use boot::run_child;
#[cfg(native)]
pub use channel::{Channel, ChannelHooks, ChannelWindow, set_channels};
pub use clipboard::read_clipboard;
pub use convert::translate;
#[cfg(native)]
pub use driver::{Driver, Emulation, FrameTiming, GpuMemory, Opening, Timeline};
pub use extension::{Extension, Extensions, Lent, PopupEnded, Route, Service, Synced};
#[cfg(native)]
pub use gpu_env::{GpuEnvError, gpu_options, gpu_preference};
#[cfg(native)]
pub use hung_gpus::HungGpus;
pub use launch::{associations, opens, second_instance, set_associations};
#[cfg(native)]
pub use menus::no_menus_json;
pub use menus::{Menus, swallowed_release};
#[cfg(native)]
pub use pane::Pane;
pub use serde_json::Value as Json;
pub use shared::Shared;
pub use stencil_macros::app;
use stencil_platform as platform;
#[cfg(feature = "tray")]
pub use stencil_platform::Tray;
pub use stencil_platform::{
	AccelMods, Accelerator, Action, Agent, AppIcon, AppIconChoice, AppIdentity, Associations,
	Backdrop, BundleConfig, Check, Chrome, Clipboard, ClipboardData, Daemon, DesktopEntry, Display,
	Event, FileRole, FileType, Host, HostError, Image, Level, MacBundle, Material, Menu, MenuItem,
	PlistValue, Rect, Role, RoleItem, Size, Submenu, SubmenuKind, UrlScheme, Vec2, WindowOptions,
};
#[cfg(feature = "share")]
pub use stencil_platform::{ShareData, ShareMenu};
#[cfg(feature = "webview")]
pub use stencil_platform::{UserAgent, WebViewPolicy};
/// The handle that wakes a document's driver from other threads
/// ([`Doc::waker`]).
pub use stencil_thread::Wake;
/// An app's diagnostics configuration, which [`App::trace`] adjusts
/// (named here for `#[app(trace = …)]`).
pub use stencil_trace::Config as TraceConfig;
/// What `#[app(plugins = [..])]` lists ([`App::register_plugins`]).
pub use stencil_ui::Plugin;
pub use stencil_ui::gfx::{GpuChoice, GpuOptions, RenderOptions};
use stencil_ui::{Document, HostRequest, Preferences, color::Rgba};
pub use window::{DocClock, DocWindow, INPUT_HOLD_MS, Refusal, SystemMedia};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use window::{open, open_app};

/// The first document's name for the control protocol's `target` command.
pub const MAIN: &str = "main";

/// What an app crate imports to boot (`use stencil_window::prelude::*;`).
///
/// This includes the [`#[app]`](app) attribute, the [`App`] and [`Doc`] it
/// implements, the window, host and wake types their hooks name, and the
/// `stencil-ui` document vocabulary. The document's event is `UiEvent` here,
/// beside the host's [`Event`].
pub mod prelude {
	pub use stencil_macros::app;
	pub use stencil_ui::{Document, Event as UiEvent, EventKind, NodeId, Preferences, ui};

	pub use crate::{
		App, Clipboard, Doc, Event, Host, Menus, Mode, Shared, Size, Vec2, Wake, WindowOptions,
	};
}

/// A document and its app-side behavior, run by [`DocWindow`] and
/// `stencil-harness`'s headless session.
///
/// An app that needs none of these hooks implements none: its boot function
/// returns the [`Document`] and [`#[app]`](app) generates the app type.
///
/// Every hook has a default; handlers mutate the app and queue host
/// effects (show another window, quit) that [`Doc::sync`] applies. Hooks
/// without a [`Host`] run on every driver, headless ones included.
pub trait Doc: 'static {
	/// The document.
	fn ui(&mut self) -> &mut Document;
	/// The services the document implements for the app's extensions
	/// (`system::service::<Self>()`, …), which find theirs here
	/// ([`Lent::service`]); none by default, so service extensions leave the
	/// document alone.
	const SERVICES: &'static [Service] = &[];

	/// How the document takes its GPU (the adapter, hangs, loss, refused
	/// windows, rendering settings), when it cares: none by default.
	fn gpu(&mut self) -> Option<&mut dyn GpuPolicy> {
		None
	}

	/// How to wake the driver from worker threads or other windows. Called
	/// once, before the first frame. Calling the wake from any thread schedules
	/// this document's [`Doc::refresh`] on the UI thread soon after.
	fn waker(&mut self, _wake: Wake) {}

	/// The window exists (host services are available, other windows can be
	/// opened). Called once, after [`Doc::waker`] (windows only).
	fn attached(&mut self, _host: &mut Host) {}

	/// The active locale or translation catalog changed: refresh menus and
	/// localized UI.
	fn locale_changed(&mut self) {}

	/// Re-resolves the interface language after the browser's preferences
	/// change.
	#[cfg(wasm)]
	fn browser_languages_changed(&mut self) {
		stencil_i18n::apply_preference(&stencil_i18n::LanguagePref::Auto);
	}

	/// Advances app logic to `now_ms` (app time, ms since start) before the
	/// document updates; the document's clock already reads the frame's
	/// document time. While it returns `true` it runs on every frame, so
	/// per-frame motion can rely on it. It also runs after input, a wake, a
	/// due app timer, a viewport or appearance change and pending
	/// style/layout work. Once it returns `false`, frames drawn only for CSS
	/// animations still call it at least every 250 ms. An app that is just
	/// its [`Document`] puts per-frame work in [`Document::on_refresh`]
	/// instead, which runs on every frame until it returns `true`.
	///
	/// Returns whether the app needs the next frame: a window
	/// draws it at the next refresh the frame cap allows for [`INPUT_HOLD_MS`]
	/// after the user's input, and on the document's motion grid otherwise,
	/// as it does when wakes and timers come due. A change due later asks for
	/// one then instead ([`stencil_ui::Document::wake_at`]); one asked at the
	/// frame's own time or before is due at once, scheduled as any wake is.
	/// Ambient motion of
	/// its own (looping, not answering input) wakes on the document's pace
	/// instead ([`stencil_ui::anim::FramePolicy::next_tick`]).
	fn tick(&mut self, _now_ms: f64) -> bool {
		false
	}

	/// Observes every display frame, including motion-only frames, after the
	/// document clock and any app tick have advanced but before layout.
	/// `now_ms` is app time. Use this for frame accounting or forwarding
	/// virtual time; schedule general app work from [`Self::tick`].
	fn frame_clock(&mut self, _now_ms: f64) {}

	/// Whether app work is needed on an already scheduled frame for a
	/// reason outside the document, such as a native clip following a CSS
	/// transition. Does not schedule a frame by itself.
	fn app_frame_pending(&self) -> bool {
		false
	}

	/// Whether work started by [`Self::tick`] or [`Self::frame_clock`] still
	/// runs off the UI thread: a plugin's timer on its worker, whose output
	/// is not shown yet. Headless sessions hold their virtual time still
	/// after a frame until it is done, applying wakes and drawing frames as
	/// results land, so what it shows lands at the time it came due in
	/// every run; windows, whose time is real, never ask. None by default.
	fn clock_work(&mut self) -> bool {
		false
	}

	/// Fits what depends on measured sizes (text cut to its box, virtualized
	/// windows, terminal grids sized to their elements, observers of an
	/// element's size or scroll offset) to the frame's layout at document
	/// time `now_ms`, right after [`update`] laid the document out: reads
	/// cost no further style or layout pass, and only a fit that writes the
	/// DOM lays the document out once more (calling this again, up to four
	/// times a frame), before hover and paint. Returns whether the app needs
	/// another frame (a measured animation still running). Writes that need
	/// no measurement belong in [`Doc::tick`].
	fn fit(&mut self, _now_ms: f64) -> bool {
		false
	}

	/// A [`Wake`] arrived: applies background results and changes made by
	/// other documents.
	fn refresh(&mut self) {}

	/// The appearance and accessibility preferences the document follows,
	/// given the system's: called at start and whenever one of the
	/// system's changes (the `appearance`, `reduce-motion`, … scenario
	/// commands headless). The driver applies the result to the document
	/// ([`Document::set_preferences`](stencil_ui::Document::set_preferences):
	/// `prefers-color-scheme`, `prefers-reduced-motion`, …). By default the
	/// document follows the system; a document with settings of its own (a
	/// pinned theme, its own motion setting) returns those instead.
	fn preferences(&mut self, system: Preferences) -> Preferences {
		system
	}

	/// The color behind the document: its canvas background (CSS root
	/// background propagation). Opaque drivers composite it over white.
	fn background(&mut self) -> Rgba {
		self.ui().canvas_color()
	}

	/// A window or environment event, before it reaches the document
	/// (`WindowMoved`, `Fullscreen`, …). Return `true` to consume it
	/// (windows only).
	fn host_event(&mut self, _host: &mut Host, _event: &Event) -> bool {
		false
	}

	/// The window became the key window (`true`) or stopped being it, as the
	/// host, an extension's emulation or a scenario's `window-focus` says,
	/// before the document hears it. Every driver, unlike
	/// [`Self::host_event`].
	fn window_focus(&mut self, _focused: bool) {}

	/// Edit ▸ Paste (the paste shortcut or Edit menu command, a host paste
	/// command, the scenario's paste key) is about to insert the clipboard's
	/// text into the focused field: return `true` to paste yourself instead,
	/// reading what the paste needs from `clipboard` (an image, files, raw
	/// flavors such as an app's own format or another app's). Every driver;
	/// in a window it runs after [`Doc::host_event`] passed the command on,
	/// headless sessions read the headless clipboard. A middle click's paste
	/// ([`HostRequest::PastePrimary`]) comes here too, `clipboard` holding
	/// the primary selection's text alone (Linux, and headless sessions),
	/// read already. A window's clipboard is the system's: reading it waits
	/// on the app that copied, so read it off the UI thread when it detaches
	/// ([`Clipboard::detach`], [`read_clipboard`]).
	fn paste(&mut self, _clipboard: &dyn Clipboard) -> bool {
		false
	}

	/// Applies host effects queued by handlers. Runs after events, wakes and
	/// frames that run app work (windows only).
	fn sync(&mut self, _host: &mut Host) {}

	/// What a window opened with a [`Material`] shows behind the document
	/// (`Host::set_backdrop`), asked after every [`Self::sync`]; the driver
	/// applies a change. [`Backdrop::Opaque`] turns the swapchain opaque too,
	/// for a document whose background covers the window: the window server
	/// then composites it without blending it over the desktop.
	fn backdrop(&self) -> Backdrop {
		Backdrop::Material
	}

	/// Releases resources held for document work before the driver paints.
	/// Runs in windows and headless sessions; [`Self::sync`] handles host
	/// effects.
	fn document_frame_done(&mut self) {}

	/// The document's native menus (menu bar, Dock menu, tray icon, context
	/// menus), when it has any: drivers push their changes to the window
	/// after every event, wake and frame, and the scenario `menu` command
	/// and `menus` control command read them.
	fn menus(&mut self) -> Option<&mut Menus> {
		None
	}

	/// The [`Action`] `id` was chosen: from the menu bar, a context menu, the
	/// Dock or tray menu, or by its accelerator (every driver; headless
	/// through the scenario `menu` command).
	fn menu_action(&mut self, _id: &str) {}

	/// The context menu opened by [`Menus::popup`] closed, after its
	/// [`Doc::menu_action`] when an item was chosen. A pointer button the
	/// document still saw down (the menu swallowed its release) was released
	/// first.
	fn menu_closed(&mut self) {}

	/// The tray icon (without a menu; on Windows, a left click) was clicked
	/// (the `tray` feature, which `Menus::set_tray` needs too).
	fn tray_clicked(&mut self) {}
}

/// A document's handling of its GPU ([`Doc::gpu`]): every method defaults.
/// `HungGpus` records the GPUs that hang so later starts avoid them.
pub trait GpuPolicy {
	/// The GPU adapter the driver renders with (a settings page shows it,
	/// [`GpuInfo::software`](stencil_ui::gfx::GpuInfo::software) warns of
	/// CPU rendering). Called once, right before [`Doc::waker`].
	fn opened(&mut self, _info: &stencil_ui::gfx::GpuInfo) {}

	/// The window asked for a translucent surface (`material` or bare chrome),
	/// but this graphics API or driver presents opaque only (for example
	/// Vulkan or OpenGL on Windows, or Direct3D 11 without DirectComposition).
	/// Documents whose glass styles leave their background translucent can
	/// switch to opaque surfaces here instead of blending over an opaque clear.
	fn surface_opaque(&mut self) {}

	/// The device `info` names hung on command buffers since the window's
	/// last frame (the GPU's watchdog reset it): `hangs` is the process's
	/// count so far ([`Gpu::hangs`](stencil_ui::gfx::Gpu::hangs)). Checked
	/// after every frame a window renders; never headless.
	fn hung(&mut self, _info: &stencil_ui::gfx::GpuInfo, _hangs: u64) {}

	/// The device `info` names was lost
	/// ([`Gpu::lost`](stencil_ui::gfx::Gpu::lost): its driver removed or
	/// reset it), so the window draws nothing more until the process opens
	/// another device. `reason` is the system's, where it gives one
	/// ([`Gpu::lost_reason`](stencil_ui::gfx::Gpu::lost_reason)). Called
	/// once per window, never headless. On Windows it can also come on a wake
	/// after the final frame. A window closed by an error in its setup may
	/// not receive it.
	fn lost(&mut self, _info: &stencil_ui::gfx::GpuInfo, _reason: Option<&str>) {}

	/// The GPU refused another of the process's windows: setting it up
	/// failed (`refusal`; running out of GPU memory with many windows
	/// opening at once), so it closed as it opened instead of taking the
	/// app down. Called on each window attached by then, once per refused
	/// window, `info` naming the device; never headless.
	fn refused(&mut self, _info: &stencil_ui::gfx::GpuInfo, _refusal: Refusal) {}

	/// How the document is drawn (anti-aliasing, MSAA) and, in a window,
	/// paced (frame cap) and presented (vsync, frame latency): the user's
	/// rendering settings.
	/// Read before every frame; a change applies to that frame (headless
	/// drivers apply the drawing part to their shots and timed frames).
	fn render_options(&mut self) -> RenderOptions {
		RenderOptions::default()
	}
}

/// [`GpuPolicy::render_options`] of `doc`, the defaults without a policy.
pub fn render_options<D: Doc>(doc: &mut D) -> RenderOptions {
	doc.gpu()
		.map_or_else(RenderOptions::default, |gpu| gpu.render_options())
}

/// A forced document update at document time `now_ms` (app time minus
/// `freeze-anims` spans). Display frames use [`FrameState`] instead.
///
/// Document update (animations, due timers), due
/// callbacks, forced style and layout, [`Doc::fit`] (and style and layout
/// again when it wrote), hover. Returns whether another frame is needed.
pub fn update<D: Doc>(doc: &mut D, now_ms: f64) -> bool {
	let more = update_document(doc, now_ms);
	let ui = doc.ui();
	let hovered = ui.update_hover();
	let motion = ui.schedule_motion();
	doc.document_frame_done();
	more || hovered || motion
}

/// A forced update through committed layout. A window serving a request
/// inside a display frame leaves hover to the same final scene as usual.
fn update_document<D: Doc>(doc: &mut D, now_ms: f64) -> bool {
	doc.ui().begin_layout_batch();
	let animating = doc.ui().update_document(now_ms);
	let now = doc.ui().now;
	let (fitting, _) = update_layout(doc, now);
	animating || fitting || doc.ui().refresh_pending()
}

fn update_layout<D: Doc>(doc: &mut D, now_ms: f64) -> (bool, bool) {
	doc.ui().run_callbacks();
	fit_layout(doc, now_ms)
}

fn fit_layout<D: Doc>(doc: &mut D, now_ms: f64) -> (bool, bool) {
	let mut fitting = false;
	let observed = stencil_ui::finish_layout_with(doc, D::ui, |doc| fitting |= doc.fit(now_ms));
	(fitting, observed)
}

/// Commit pending layout for a synchronous host read without advancing time or
/// firing timers.
fn inspect_document<D: Doc>(doc: &mut D) -> &mut Document {
	let ui = doc.ui();
	if ui.frame_layout_pending() {
		let now = ui.now;
		ui.begin_layout_batch();
		let (more, _) = fit_layout(doc, now);
		if more {
			doc.ui().wake_at(now);
		}
	}
	doc.ui()
}

/// Longest gap between app ticks while frames are already coming in.
const FRAME_HEARTBEAT_MS: f64 = 250.0;

/// The document environment as of the last frame.
#[derive(PartialEq)]
struct FrameStamp {
	viewport:    stencil_ui::gfx::Size,
	scale:       f32,
	preferences: Preferences,
	occluded:    bool,
	/// The user's input hold began or ended
	/// ([`stencil_ui::anim::FramePolicy::interacting`]): apps look again at
	/// what they put off while the user acts.
	interacting: bool,
}

/// Frame causes retained by a window or headless pane.
///
/// `STENCIL_CHECK_FRAME_TIERS=1` runs skipped stages too and asserts that
/// they neither change the document nor ask for further frames.
pub struct FrameState {
	stamp:       Option<FrameStamp>,
	last_app:    f64,
	generation:  u64,
	invalidated: bool,
	continued:   bool,
	/// The last app tick or fit changed the document. The next frame drawn
	/// lets the app see those writes, without asking for a frame.
	changed:     bool,
	check:       bool,
}

impl Default for FrameState {
	fn default() -> Self {
		Self {
			stamp:       None,
			last_app:    f64::NEG_INFINITY,
			generation:  0,
			invalidated: true,
			continued:   false,
			changed:     false,
			check:       std::env::var_os("STENCIL_CHECK_FRAME_TIERS").is_some_and(|on| on == "1"),
		}
	}
}

impl FrameState {
	/// Makes the next display frame an app frame (for input, wakes, or work
	/// done outside the update pipeline).
	pub const fn invalidate(&mut self) {
		self.invalidated = true;
	}

	/// Selects the app tier and advances app time before the document update.
	/// `now` is app time and `doc_now` is document timeline time, both in ms.
	///
	/// # Panics
	/// In check mode, panics if a skipped app tick does work.
	pub fn begin<D: Doc>(&mut self, doc: &mut D, now: f64, doc_now: f64) -> FrameTick {
		let requested = doc.app_frame_pending();
		let ui = doc.ui();
		let now = ui.set_refresh_time(now);
		let doc_now = if doc_now.is_finite() { doc_now } else { ui.now };
		let stamp = FrameStamp {
			viewport:    ui.viewport,
			scale:       ui.scale,
			preferences: ui.preferences(),
			occluded:    ui.occluded(),
			interacting: ui.frame_policy().interacting,
		};
		let changed = std::mem::take(&mut self.changed);
		// Check deadlines before beginning the display frame acknowledges them.
		let app = std::mem::take(&mut self.invalidated)
			|| self.continued
			|| changed
			|| requested
			|| self.stamp.as_ref() != Some(&stamp)
			|| self.generation != ui.generation()
			|| ui.needs_flush()
			|| ui.next_app_timer_due().is_some_and(|at| at <= doc_now)
			|| now - self.last_app >= FRAME_HEARTBEAT_MS;
		self.stamp = Some(stamp);
		let frame = ui.begin_frame(doc_now);
		let check = self.check && !app;
		let before = ui.generation();
		let ticking = if app {
			self.last_app = now;
			doc.tick(now)
		} else if check {
			let generation = ui.generation();
			let flushes = ui.flush_times().flushes;
			let timer = ui.next_app_timer_due();
			let painting = ui.needs_paint();
			assert!(!doc.tick(now), "skipped app tick requested another frame");
			let ui = doc.ui();
			assert_frame_clean(ui, generation, flushes, "app tick");
			assert!(painting || !ui.needs_paint(), "skipped app tick requested paint");
			assert_eq!(ui.next_app_timer_due(), timer, "skipped app tick rescheduled a timer");
			false
		} else {
			false
		};
		doc.frame_clock(now);
		// What the tick changed, a later part of the same tick may not have
		// read yet (output polled after a view was ticked): the next frame's
		// tick does.
		let changed = app && doc.ui().generation() != before;
		FrameTick { app, ticking, changed, check, frame }
	}

	/// Advances UI time, then runs only the document stages this frame needs.
	///
	/// # Panics
	/// In check mode, panics if skipped document stages do work.
	pub fn finish<D: Doc>(&mut self, doc: &mut D, tick: FrameTick) -> FrameWork {
		let ticking = tick.ticking;
		let mut work = self.finish_document(doc, tick);
		work.more |= ticking;
		self.finish_hover(doc, &mut work);
		if work.updated || work.check {
			work.more |= doc.ui().schedule_motion();
			doc.document_frame_done();
		}
		work
	}

	/// Layout and callbacks, up to the point where a window can paint. The
	/// stationary pointer is evaluated against that scene's *finished*
	/// order (including recording promotions), not a second provisional
	/// order built between fit and paint. Here `more` excludes the app's
	/// tick: a window paces that separately from work due next refresh.
	fn finish_document<D: Doc>(&mut self, doc: &mut D, tick: FrameTick) -> FrameWork {
		let ui = doc.ui();
		let generation = ui.generation();
		ui.begin_layout_batch();
		let scrolling = ui.advance_frame(tick.frame);
		if !tick.app {
			ui.check_frame_fonts();
		}
		let mut callbacks = !tick.app && ui.frame_callbacks_pending();
		let updated = tick.app
			|| ui.generation() != generation
			|| ui.frame_layout_pending()
			|| ui.input().frame_work_pending()
			|| callbacks;
		let check = tick.check && !updated;
		self.changed = tick.changed;
		let (animating, fitting, observed) = if updated || check {
			let generation = ui.generation();
			let flushes = ui.flush_times().flushes;
			let animating = ui.finish_frame_time(scrolling);
			callbacks |= !tick.app && !callbacks && ui.frame_callbacks_pending();
			let before_fit = ui.generation();
			let painting = check && ui.needs_paint();
			let now = ui.now;
			let (fitting, observed) = update_layout(doc, now);
			let ui = doc.ui();
			self.changed |= ui.generation() != before_fit;
			if check {
				assert!(!fitting && !observed && !callbacks, "skipped fit or callbacks did work");
				assert_frame_clean(ui, generation, flushes, "document update");
				assert!(painting || !ui.needs_paint(), "skipped document update requested paint");
			}
			(animating, fitting, observed)
		} else {
			(ui.finish_idle_frame(scrolling), false, false)
		};

		let ui = doc.ui();
		self.generation = ui.generation();
		self.continued = tick.ticking || fitting;
		// Callbacks and observers can enter app code on a document frame
		// without changing the DOM, e.g. to post a native effect.
		let entered = callbacks || observed;
		let follow_up = !tick.app && entered;
		self.invalidated |= follow_up;
		FrameWork {
			more: fitting || animating || follow_up || ui.refresh_pending(),
			updated,
			sync: tick.app || fitting || entered,
			check: tick.check,
		}
	}

	/// A headless update may not paint; a window runs this after painting
	/// and staging its native views. Boundary handlers and hover CSS are
	/// applied now. Changes to what's drawn get their own layout/fit and
	/// scene next frame rather than invalidating an order mid-build.
	fn finish_hover<D: Doc>(&mut self, doc: &mut D, work: &mut FrameWork) {
		if doc.ui().update_hover() {
			self.invalidate();
			work.more = true;
			work.sync = true;
			work.updated = true;
		}
	}
}

/// App-phase result passed to the document phase of the same frame.
pub struct FrameTick {
	app:         bool,
	/// The app requested another frame from its tick.
	pub ticking: bool,
	/// The app's tick changed the document.
	changed:     bool,
	check:       bool,
	frame:       stencil_ui::StartedFrame,
}

/// Work done and follow-up needed after a document's frame update.
pub struct FrameWork {
	/// The app or document requested another frame.
	pub more: bool,
	/// The document stages ran (including on app frames).
	updated:  bool,
	/// The app may have queued effects for its host.
	sync:     bool,
	/// Run and verify skipped work on this frame.
	check:    bool,
}

impl FrameWork {
	/// Whether an active accessibility client needs a refresh this frame.
	/// A deferred send that came due outranks the frame tier; a complete
	/// tree requested by the host is passed as `full`.
	const fn accessibility(&self, full: bool, due: bool) -> bool {
		self.updated || self.sync || full || due
	}
}

fn assert_frame_clean(doc: &Document, generation: u64, flushes: u64, stage: &str) {
	assert_eq!(doc.generation(), generation, "skipped {stage} changed the document");
	assert_eq!(doc.flush_times().flushes, flushes, "skipped {stage} flushed the document");
}

/// What a document's copy ([`HostRequest::Clipboard`]) puts on the
/// clipboard: `text`, its `html`, and its `markdown` as the raw
/// [`stencil_ui::MARKDOWN_FLAVOR`].
pub fn clipboard_data(
	text: String,
	html: Option<String>,
	markdown: Option<String>,
) -> ClipboardData {
	ClipboardData {
		text: Some(text),
		html,
		custom: markdown.map_or_else(Vec::new, |md| {
			vec![(String::from(stencil_ui::MARKDOWN_FLAVOR), md.into_bytes())]
		}),
		..ClipboardData::default()
	}
}

/// `background` composited for an opaque surface: over white, unless the
/// surface is `transparent`.
pub fn clear_color(background: Rgba, transparent: bool) -> Rgba {
	if transparent {
		return background;
	}
	let Rgba([r, g, b, a]) = background;
	let over_white = |v: f32| v.mul_add(a, 1.0 - a);
	Rgba::new(over_white(r), over_white(g), over_white(b), 1.0)
}

/// Host-side state last pushed from a document, to skip redundant calls.
#[derive(Debug, Default)]
pub struct HostSync {
	/// Cursor shape.
	cursor:        Option<platform::Cursor>,
	/// The input method is on for the focused text input.
	ime:           Option<bool>,
	/// The focused text input as last pushed.
	text_input:    Option<platform::TextInput>,
	/// Shaped paragraph and viewport origin behind the native field's glyph
	/// snapshot.
	field_lines:   Option<stencil_ui::input::FieldLinesKey>,
	/// Whether the window was focused at the last push: coming back on iOS,
	/// the focused text input goes to the host again.
	focused:       bool,
	/// The document's touch slop as last pushed (iOS's text input document
	/// tells taps from pans by it).
	#[cfg(target_os = "ios")]
	touch_slop:    Option<f32>,
	/// The document's host requests drained so far this turn (reused).
	requests:      Vec<HostRequest>,
	/// Whether the window's input region as last pushed is the document's
	/// rects (`Some(false)`: the whole window; `None`: never pushed, the
	/// window keeps its own).
	#[cfg(target_os = "linux")]
	region_on:     Option<bool>,
	/// The input region's rects as last pushed.
	#[cfg(target_os = "linux")]
	region:        Vec<platform::Rect>,
	/// The input region's rects this turn (reused).
	#[cfg(target_os = "linux")]
	region_now:    Vec<platform::Rect>,
	/// Whether clicks pass through the window, as last pushed (`None`:
	/// never pushed, the window keeps its own).
	#[cfg(any(target_os = "macos", windows))]
	click_through: Option<bool>,
}

/// Host operations driven by [`HostSync::push`]; tests substitute a recorder.
trait PushHost {
	fn reads_text_fields(&self) -> bool;
	fn set_cursor(&mut self, cursor: platform::Cursor);
	#[cfg(target_os = "ios")]
	fn set_touch_slop(&mut self, slop: f64);
	#[cfg(target_os = "macos")]
	fn set_pc_keys(&mut self, pc_keys: bool);
	#[cfg(target_os = "macos")]
	fn set_right_option_as_control(&mut self, on: bool);
	#[cfg(target_os = "macos")]
	fn set_key_repeat(&mut self, on: bool);
	fn set_ime(&mut self, enabled: bool);
	fn set_text_input(&mut self, input: Option<&platform::TextInput>);
	fn handle_request(&mut self, request: HostRequest);
}

impl PushHost for Host {
	fn reads_text_fields(&self) -> bool {
		Self::reads_text_fields(self)
	}

	fn set_cursor(&mut self, cursor: platform::Cursor) {
		Self::set_cursor(self, cursor);
	}

	#[cfg(target_os = "ios")]
	fn set_touch_slop(&mut self, slop: f64) {
		Self::set_touch_slop(self, slop);
	}

	#[cfg(target_os = "macos")]
	fn set_pc_keys(&mut self, pc_keys: bool) {
		Self::set_pc_keys(self, pc_keys);
	}

	#[cfg(target_os = "macos")]
	fn set_right_option_as_control(&mut self, on: bool) {
		Self::set_right_option_as_control(self, on);
	}

	#[cfg(target_os = "macos")]
	fn set_key_repeat(&mut self, on: bool) {
		Self::set_key_repeat(self, on);
	}

	fn set_ime(&mut self, enabled: bool) {
		Self::set_ime(self, enabled);
	}

	fn set_text_input(&mut self, input: Option<&platform::TextInput>) {
		Self::set_text_input(self, input);
	}

	fn handle_request(&mut self, request: HostRequest) {
		match request {
			HostRequest::PastePrimary => {},
			HostRequest::Tapped(kind) => {
				// A tap that focused a field brings its keyboard up (phone
				// browsers' too); elsewhere no software keyboard waits for
				// one.
				#[cfg(any(not(desktop), windows))]
				self.tapped(kind);
				#[cfg(all(desktop, not(windows)))]
				let _ = kind;
			},
			HostRequest::EditMenu(menu) => {
				// iOS and Android show one.
				#[cfg(not(hosts))]
				self.show_edit_menu(&convert::host_edit_menu(menu));
				#[cfg(hosts)]
				let _ = menu;
			},
			HostRequest::Loupe(at) => {
				// iOS and Android magnify a dragged selection handle.
				#[cfg(not(hosts))]
				self.show_loupe(at);
				#[cfg(hosts)]
				let _ = at;
			},
			HostRequest::Clipboard { text, html: None, markdown: None } => {
				self.set_clipboard_text(&text);
			},
			HostRequest::Clipboard { text, html, markdown } => {
				self.set_clipboard(&clipboard_data(text, html, markdown));
			},
			HostRequest::PrimarySelection(text) => {
				#[cfg(target_os = "linux")]
				self.set_primary(text);
				#[cfg(not(target_os = "linux"))]
				drop(text);
			},
			HostRequest::HidePointer => self.hide_pointer(),
			HostRequest::EndComposition => self.end_composition(),
			HostRequest::StartDrag(out) => {
				#[cfg(hosts)]
				{
					let image = out.image.as_ref().map(convert::host_drag_image);
					let image = image.as_ref().map(|(bitmap, grab)| (bitmap, *grab));
					self.start_drag(&out.data, image, out.allowed);
				}
				#[cfg(not(hosts))]
				drop(out);
			},
		}
	}
}

impl HostSync {
	/// Takes the document's middle-click paste request, if it made one
	/// ([`HostRequest::PastePrimary`]); its other requests wait for
	/// [`HostSync::push`].
	pub fn take_paste_primary(&mut self, doc: &mut Document) -> bool {
		doc.drain_host_requests(&mut self.requests);
		let before = self.requests.len();
		self.requests.retain(|r| *r != HostRequest::PastePrimary);
		self.requests.len() != before
	}

	/// Pushes the document's input region ([`Document::set_input_region`])
	/// when it changed: on Linux as the window's input region (its boxes'
	/// bounding rects, layout as last laid out), on macOS and Windows as
	/// click-through while the cursor the host reports is off every box. A
	/// document that never set a region leaves the window as its options
	/// made it.
	#[cfg_attr(
		not(any(target_os = "linux", target_os = "macos", windows)),
		expect(clippy::missing_const_for_fn, reason = "desktop hosts push the region at run time")
	)]
	pub fn push_input_region(&mut self, host: &mut Host, doc: &Document) {
		#[cfg(target_os = "linux")]
		{
			self.region_now.clear();
			let on = doc.input_region_rects(&mut self.region_now);
			let unchanged = match self.region_on {
				None => !on,
				Some(was) => was == on && (!on || self.region == self.region_now),
			};
			if !unchanged {
				host.set_input_region(on.then_some(&self.region_now[..]));
				self.region_on = Some(on);
				std::mem::swap(&mut self.region, &mut self.region_now);
			}
		}
		#[cfg(any(target_os = "macos", windows))]
		{
			let through = match doc.input_region() {
				None if self.click_through.is_none() => return,
				None => false,
				Some(_) => !host.cursor_position().is_some_and(|at| {
					let frame = host.window().frame();
					doc.in_input_region(at.x - frame.x, at.y - frame.y)
				}),
			};
			if self.click_through != Some(through) {
				self.click_through = Some(through);
				host.set_click_through(through);
			}
		}
		#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
		let _ = (host, doc);
	}

	/// Drops the document's drag out request, if it made one
	/// ([`HostRequest::StartDrag`]): the host can only drag from a real press.
	/// Its other requests wait for [`HostSync::push`].
	pub fn drop_drag(&mut self, doc: &mut Document) {
		doc.drain_host_requests(&mut self.requests);
		self
			.requests
			.retain(|r| !matches!(r, HostRequest::StartDrag(_)));
	}

	/// Pushes the document's cursor (when `cursor` is set; drivers skip it for
	/// injected pointer events), on iOS its touch slop
	/// ([`InputTuning::touch_slop`](stencil_ui::InputTuning::touch_slop)),
	/// on macOS its modifier preferences
	/// ([`HostPrefs`](stencil_ui::HostPrefs)), whether the
	/// focused text input takes the input method ([`Document::set_ime`]),
	/// on macOS whether held keys repeat in it ([`Document::set_key_repeat`]),
	/// its caret (with the focused field's text and glyphs for a host that
	/// reads fields), then carries out its [`HostRequest`]s. On iOS the text
	/// input goes again as the window comes back into focus (the app may have
	/// lost its field while it was away). The requests: a finger's or pen's
	/// tap (iOS, Android, Windows and phone browsers bring the software keyboard
	/// up on it), the edit menu a long press asks for (iOS shows it), copied
	/// text, the primary selection (Linux; dropped elsewhere), a hide of the
	/// pointer while typing, a composition the app committed itself (the
	/// input method drops its own) and requested drag out of the window
	/// ([`Document::start_drag`](stencil_ui::Document::start_drag); iOS and
	/// Android drag nothing out: the window carries it inside, see
	/// [`Document::drag_inside`](stencil_ui::Document::drag_inside)). A
	/// middle-click paste is the window's ([`HostSync::take_paste_primary`]),
	/// dropped here. Tooltips are not native: the app's extensions draw them
	/// into the document ([`Extension::updated`]).
	pub fn push(&mut self, host: &mut Host, doc: &mut Document, cursor: bool) {
		self.push_to(host, doc, cursor);
	}

	fn push_to<H: PushHost>(&mut self, host: &mut H, doc: &mut Document, cursor: bool) {
		doc.flush_field_reveal();
		let ime = doc.focused().is_none_or(|n| doc.ime(n));
		let input_changed = convert::sync_text_input(
			doc,
			host.reads_text_fields(),
			&mut self.text_input,
			&mut self.field_lines,
		);
		let shape = doc.input().cursor();
		if cursor && self.cursor != Some(shape) {
			self.cursor = Some(shape);
			host.set_cursor(shape);
		}
		// Before text input comes on: its taps are the document's.
		#[cfg(target_os = "ios")]
		{
			let slop = doc.host_config().tuning.touch_slop;
			if self.touch_slop != Some(slop) {
				self.touch_slop = Some(slop);
				host.set_touch_slop(f64::from(slop));
			}
		}
		#[cfg(target_os = "macos")]
		{
			let prefs = doc.host_config().prefs;
			host.set_pc_keys(prefs.pc_keys);
			host.set_right_option_as_control(prefs.right_option_as_control);
		}
		#[cfg(target_os = "macos")]
		host.set_key_repeat(doc.focused().is_some_and(|n| doc.key_repeat(n)));
		// Before the caret: text input coming on takes the input's choice
		// from its first key.
		if self.ime != Some(ime) {
			self.ime = Some(ime);
			host.set_ime(ime);
		}
		let focused = doc.window_focused();
		let refocused = cfg!(target_os = "ios") && focused && !self.focused;
		self.focused = focused;
		if input_changed || (refocused && self.text_input.is_some()) {
			host.set_text_input(self.text_input.as_ref());
		}
		// After the text input: a tap and an edit menu act on the field it
		// focused.
		doc.drain_host_requests(&mut self.requests);
		for request in self.requests.drain(..) {
			host.handle_request(request);
		}
	}
}

#[cfg(test)]
mod frame_tests {
	use std::{cell::Cell, rc::Rc};

	use stencil_ui::{Document, Event, EventKind, InputEvent, Modifiers, Pointer, Tag, anim::Pace};

	use super::{Doc, FrameState, FrameWork};

	#[derive(Default)]
	struct Probe {
		ui:      Document,
		ticks:   u32,
		fits:    u32,
		frames:  u32,
		calls:   Rc<Cell<u32>>,
		write:   bool,
		hover:   Rc<Cell<u32>>,
		/// The tick asks for a wake this long (ms) after its frame's time.
		wake:    Option<f64>,
		ticking: bool,
	}

	impl Doc for Probe {
		fn ui(&mut self) -> &mut Document {
			&mut self.ui
		}

		fn tick(&mut self, _now_ms: f64) -> bool {
			self.ticks += 1;
			if let Some(after) = self.wake {
				let at = self.ui.now + after;
				self.ui.wake_at(at);
			}
			if self.write {
				let root = self.ui.root();
				self.ui.set_attr(root, "data-changed", "true");
			}
			self.ticking
		}

		fn fit(&mut self, _now_ms: f64) -> bool {
			self.fits += 1;
			false
		}

		fn frame_clock(&mut self, _now_ms: f64) {
			self.frames += 1;
		}
	}

	fn assert_app_frame(work: &FrameWork) {
		assert!(work.updated && work.sync, "the app and its host follow-up ran");
		assert!(work.accessibility(false, false), "accessibility was considered");
	}

	fn assert_motion_frame(work: &FrameWork) {
		assert!(!work.updated && !work.sync, "only motion advanced");
		assert!(!work.accessibility(false, false), "accessibility waited");
	}

	#[test]
	fn a_continuing_app_tick_does_not_demand_an_unpaced_refresh() {
		let mut doc = Probe { ticking: true, ..Probe::default() };
		let mut state = FrameState { check: false, ..FrameState::default() };
		assert!(step(&mut state, &mut doc, 0.0).more, "headless still runs the next tick");
		let tick = state.begin(&mut doc, 33.0, 33.0);
		assert!(tick.ticking);
		assert!(!state.finish_document(&mut doc, tick).more, "the window can stay capped");
		doc.ticking = false;
		assert!(!step(&mut state, &mut doc, 66.0).more);
		assert_eq!(doc.ticks, 3, "the paced continuation ran, then stopped");
	}

	#[test]
	fn a_wake_the_tick_asks_for_at_its_time_runs_the_next_frame() {
		let mut doc = Probe { wake: Some(0.0), ..Probe::default() };
		let mut state = FrameState { check: false, ..FrameState::default() };
		step(&mut state, &mut doc, 0.0);
		assert_eq!(doc.ui.next_app_timer_due(), Some(0.0), "the glide's next step is due");
		super::update_document(&mut doc, 0.0);
		assert_eq!(
			doc.ui.next_app_timer_due(),
			Some(0.0),
			"a forced document update isn't an app tick"
		);
		step(&mut state, &mut doc, 0.0);
		assert_eq!(doc.ticks, 2, "the next frame ran the app even with time frozen");
		doc.wake = Some(100.0);
		step(&mut state, &mut doc, 16.0);
		assert_eq!(doc.ui.next_app_timer_due(), Some(116.0), "a later wake waits for its time");
	}

	fn step(state: &mut FrameState, doc: &mut Probe, now: f64) -> FrameWork {
		let tick = state.begin(doc, now, now);
		state.finish(doc, tick)
	}

	/// Creates the opacity animation's value slot, then switches to window
	/// pacing so its next sample is an internal motion deadline.
	fn paced_slot(doc: &mut Probe, state: &mut FrameState) -> f64 {
		step(state, doc, 0.0);
		step(state, doc, 16.0);
		doc.ui.set_frame_policy(stencil_ui::anim::FramePolicy {
			pace: Pace::Ambient,
			..Default::default()
		});
		step(state, doc, 20.0);
		doc.ui
			.next_timer_due()
			.expect("paced opacity requested a sample")
	}

	fn animated(property: &str, from: &str, to: &str) -> Probe {
		let mut doc = Probe::default();
		let node = doc.ui.create(Tag::Div);
		doc.ui.add_class(node, "box");
		doc.ui.append_text(node, "x");
		let body = doc.ui.body();
		doc.ui.append(body, node);
		doc.ui.set_viewport(300.0, 200.0, 1.0);
		let errors = doc.ui.add_sheet(
			"test.css",
			&format!(
				"body{{margin:0}}
				.box{{position:absolute;left:10px;top:10px;width:40px;height:40px;
					border:2px solid #013;background:#03f;animation:p 1s linear infinite}}
				@keyframes p{{from{{{property}:{from}}}to{{{property}:{to}}}}}"
			),
		);
		assert!(errors.is_empty(), "{errors:?}");
		doc
	}

	#[test]
	fn slot_frames_only_advance_motion_and_count_frames() {
		let mut doc = animated("opacity", ".2", ".9");
		let mut state = FrameState { check: false, ..FrameState::default() };
		let due = paced_slot(&mut doc, &mut state);
		let (ticks, fits, frames) = (doc.ticks, doc.fits, doc.frames);
		doc.ui.wake_at(100.0);
		assert!(due < 100.0);
		doc.ui.take_flush_times();
		let work = step(&mut state, &mut doc, due);
		assert_motion_frame(&work);
		assert_eq!((doc.ticks, doc.fits, doc.frames), (ticks, fits, frames + 1));
		assert_eq!(doc.ui.flush_times().flushes, 0);
		assert_eq!(doc.ui.next_app_timer_due(), Some(100.0));
	}

	#[test]
	fn motion_frames_hold_app_host_stages_until_a_wake_or_event() {
		let mut doc = animated("opacity", ".2", ".9");
		let body = doc.ui.body();
		let target = doc.ui.children(body)[0];
		let hover = doc.hover.clone();
		doc.ui
			.on(target, EventKind::PointerEnter, move |_: &mut Document, _: &mut Event| {
				hover.set(hover.get() + 1);
			});
		let mut state = FrameState { check: false, ..FrameState::default() };
		let due = paced_slot(&mut doc, &mut state);
		let (ticks, fits) = (doc.ticks, doc.fits);
		let work = step(&mut state, &mut doc, due);
		assert_motion_frame(&work);
		// `fit` is the layout tail that runs callbacks, fit and hover.
		assert_eq!((doc.ticks, doc.fits, doc.hover.get()), (ticks, fits, 0));

		// The driver's wake path invalidates the state before the next frame.
		state.invalidate();
		assert_app_frame(&step(&mut state, &mut doc, due + 1.0));
		assert_eq!(doc.ticks, ticks + 1);
		assert!(doc.fits > fits, "the wake ran fit");
		let fits = doc.fits;

		// Input routes through the same invalidation; its handler runs and the
		// following frame refreshes the app and host stages.
		doc.ui.handle_input(InputEvent::PointerMove {
			x:       12.0,
			y:       12.0,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		});
		state.invalidate();
		assert_app_frame(&step(&mut state, &mut doc, due + 2.0));
		assert_eq!((doc.ticks, doc.hover.get()), (ticks + 2, 1));
		assert!(doc.fits > fits, "the event ran fit");
	}

	#[test]
	fn window_hover_follows_final_geometry_and_schedules_its_layout_change() {
		let mut doc = Probe::default();
		let mut state = FrameState::default();
		doc.ui.set_viewport(300.0, 200.0, 1.0);
		let body = doc.ui.body();
		let box_ = doc.ui.create(Tag::Div);
		doc.ui.add_class(box_, "box");
		doc.ui.append(body, box_);
		let css = ".box{position:absolute;left:100px;top:0;width:40px;height:40px}
			.box.near{left:0}.box:hover{height:60px}";
		assert!(doc.ui.add_sheet("hover.css", css).is_empty());
		step(&mut state, &mut doc, 0.0);
		doc.ui.handle_input(InputEvent::PointerMove {
			x:       12.0,
			y:       12.0,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		});
		let tick = state.begin(&mut doc, 16.0, 16.0);
		let mut work = state.finish_document(&mut doc, tick);
		// A final write after fit. Materialize the order the scene sees.
		doc.ui.begin_layout_batch();
		doc.ui.add_class(box_, "near");
		doc.ui.end_layout_batch();
		assert_eq!(doc.ui.hit_test(12.0, 12.0), Some(box_));
		assert_ne!(doc.ui.input().hovered(), Some(box_));
		state.finish_hover(&mut doc, &mut work);
		assert_eq!(doc.ui.input().hovered(), Some(box_));
		assert_eq!(doc.ui.box_size(box_).h, 60.0);
		assert!(work.more && work.sync && state.invalidated);
	}

	#[test]
	fn accessibility_refresh_waits_for_work_or_due_and_full_requests() {
		let idle = FrameWork { more: false, updated: false, sync: false, check: false };
		assert!(!idle.accessibility(false, false));
		assert!(idle.accessibility(true, false), "activation sends a full tree");
		assert!(idle.accessibility(false, true), "a deferred update comes due");
		assert!(FrameWork { updated: true, ..idle }.accessibility(false, false));
		assert!(FrameWork { sync: true, ..idle }.accessibility(false, false));
	}

	#[test]
	fn layout_motion_fits_without_ticking_or_syncing_the_app() {
		let mut doc = animated("width", "40px", "150px");
		let mut state = FrameState { check: false, ..FrameState::default() };
		step(&mut state, &mut doc, 0.0);
		let ticks = doc.ticks;
		let fits = doc.fits;
		let work = step(&mut state, &mut doc, 32.0);
		assert!(work.updated && !work.sync);
		assert_eq!(doc.ticks, ticks);
		assert!(doc.fits > fits);
	}

	#[test]
	fn invalid_clock_samples_neither_fire_deadlines_nor_poison_following_frames() {
		let mut doc = Probe::default();
		let mut state = FrameState { check: false, ..FrameState::default() };
		step(&mut state, &mut doc, 8.0);
		doc.ui.wake_at(f64::NAN);
		doc.ui.wake_at(12.0);
		step(&mut state, &mut doc, f64::INFINITY);
		assert_eq!(doc.ui.now, 8.0);
		assert_eq!(doc.ui.next_app_timer_due(), Some(12.0));
		assert_app_frame(&step(&mut state, &mut doc, 12.0));
		assert_motion_frame(&step(&mut state, &mut doc, 12.0));
	}

	#[test]
	fn a_debounce_can_start_motion_that_waits_for_its_first_change() {
		let mut doc = Probe::default();
		let mut state = FrameState { check: false, ..FrameState::default() };
		doc.ui.set_viewport(300.0, 200.0, 1.0);
		let node = doc.ui.create(Tag::Div);
		doc.ui.append(doc.ui.body(), node);
		doc.ui.append_text(node, "status");
		let errors = doc.ui.add_sheet(
			"status.css",
			"@keyframes fade{0%,50%{opacity:1}100%{opacity:0}}.ready{animation:fade 1s linear}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		step(&mut state, &mut doc, 0.0);
		doc.ui
			.debounce(node, 50.0, move |ui| ui.add_class(node, "ready"));
		let work = step(&mut state, &mut doc, 50.0);
		assert!(!work.more, "a stationary effect shouldn't tick every refresh");
		let due = doc.ui.next_timer_due().expect("wake when the fade begins");
		assert!((due - 550.0).abs() < 1e-6);
		step(&mut state, &mut doc, due + 250.0);
		let style = &doc.ui.node(node).style().computed;
		assert_eq!(style.number(stencil_ui::css::Property::Opacity), Some(0.5));
	}

	#[test]
	fn app_deadlines_and_heartbeat_advance_the_app() {
		let mut doc = Probe::default();
		let mut state = FrameState { check: false, ..FrameState::default() };
		step(&mut state, &mut doc, 0.0);
		let calls = doc.calls.clone();
		doc.ui
			.after_for(doc.ui.root(), 15.0, move |_| calls.set(calls.get() + 1));
		assert_motion_frame(&step(&mut state, &mut doc, 5.0));
		doc.ui.wake_at(10.0);
		assert_app_frame(&step(&mut state, &mut doc, 10.0));
		assert_eq!((doc.ticks, doc.calls.get()), (2, 0));
		assert_app_frame(&step(&mut state, &mut doc, 15.0));
		assert_eq!((doc.ticks, doc.calls.get()), (3, 1));
		assert_motion_frame(&step(&mut state, &mut doc, 264.0));
		assert_app_frame(&step(&mut state, &mut doc, 265.0));
		state.invalidate();
		assert_app_frame(&step(&mut state, &mut doc, 266.0));
		assert_eq!(doc.ticks, 5);
	}

	#[test]
	#[should_panic(expected = "skipped app tick changed the document")]
	fn check_mode_rejects_a_missing_app_cause() {
		let mut doc = Probe::default();
		let mut state = FrameState { check: true, ..FrameState::default() };
		step(&mut state, &mut doc, 0.0);
		doc.write = true;
		step(&mut state, &mut doc, 10.0);
	}

	#[test]
	fn deferred_focus_publishes_text_input_before_touch_tap_drains() {
		use stencil_ui::{HostRequest, PointerButton, PointerType};

		#[derive(Debug, PartialEq, Eq)]
		enum PushEvent {
			Ime(bool),
			TextInput(Option<(String, (usize, usize))>),
			Tapped(PointerType),
		}

		#[derive(Default)]
		struct RecordingHost {
			events: Vec<PushEvent>,
		}

		impl super::PushHost for RecordingHost {
			fn reads_text_fields(&self) -> bool {
				true
			}

			fn set_cursor(&mut self, _: stencil_platform::Cursor) {}

			#[cfg(target_os = "ios")]
			fn set_touch_slop(&mut self, _: f64) {}

			#[cfg(target_os = "macos")]
			fn set_pc_keys(&mut self, _: bool) {}

			#[cfg(target_os = "macos")]
			fn set_right_option_as_control(&mut self, _: bool) {}

			#[cfg(target_os = "macos")]
			fn set_key_repeat(&mut self, _: bool) {}

			fn set_ime(&mut self, enabled: bool) {
				self.events.push(PushEvent::Ime(enabled));
			}

			fn set_text_input(&mut self, input: Option<&stencil_platform::TextInput>) {
				let field = input
					.and_then(|ti| ti.field.as_ref())
					.map(|f| (f.text.clone(), f.selection));
				self.events.push(PushEvent::TextInput(field));
			}

			fn handle_request(&mut self, request: HostRequest) {
				if let HostRequest::Tapped(kind) = request {
					self.events.push(PushEvent::Tapped(kind));
				}
			}
		}

		let mut doc = Document::new();
		doc.set_viewport(390.0, 844.0, 1.0);
		let errors = doc.add_sheet(
			"deferred-ime.css",
			"html, body { margin: 0; } button { display: block; width: 120px; height: 44px; } input \
			 { display: block; width: 200px; height: 36px; }",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let body = doc.body();
		let button = doc.create(Tag::Button);
		doc.append(body, button);
		let input = doc.create(Tag::Input);
		doc.append(body, input);
		doc.set_input_value(input, "218");
		doc.update(0.0);

		let touch = Pointer {
			kind: PointerType::Touch,
			id: 1,
			pressure: 0.5,
			primary: true,
			..Pointer::MOUSE
		};
		let mods = Modifiers::default();
		doc.handle_input(InputEvent::PointerDown {
			x: 20.0,
			y: 20.0,
			button: PointerButton::Primary,
			clicks: 1,
			pointer: touch,
			mods,
		});
		doc.handle_input(InputEvent::PointerUp {
			x: 20.0,
			y: 20.0,
			button: PointerButton::Primary,
			pointer: touch,
			mods,
		});

		// Deferred click callback focuses and selects the input outside
		// handle_input.
		doc.focus(input);
		doc.select_input_range(input, 0, 3);
		assert_eq!(doc.input().caret(), None, "caret awaits reveal before HostSync::push");

		let mut host = RecordingHost::default();
		super::HostSync::default().push_to(&mut host, &mut doc, false);
		assert_eq!(host.events, vec![
			PushEvent::Ime(true),
			PushEvent::TextInput(Some((String::from("218"), (0, 3)))),
			PushEvent::Tapped(PointerType::Touch),
		]);
	}
}
