//! Screen blocks' views: a pane's host's display, live and controllable.
//!
//! The pointer, the wheel, the keyboard, typed text and the clipboard go
//! back while control is on: screen sharing over Tern's own links,
//! `stencil_screen`'s protocol, the host's session daemon sharing.
//!
//! While the block shows (in the current tab, or as a picture in picture
//! that isn't stashed) its view holds a session with the daemon of the
//! pane's host ([`crate::daemon::client::ScreenSession`]; headless runs,
//! which attach no daemon, host it in this process on the synthetic test
//! pattern) and drops it when the block hides. A link lost and found again
//! carries the session over ([`ScreenSession::reattach`]). Frames decode
//! into the session's mirror off the UI thread; each poll takes the
//! regions that changed into the canvas's image and acknowledges them, so
//! the host sends the next.
//!
//! The toolbar picks the display (from what the host lists), zooms (fit
//! to the block, actual size, steps in and out; a pinch zooms at the
//! pointer, and a zoomed display pans with a drag or the wheel in view
//! only, with ⌃⌥ held and the wheel while controlling), switches between
//! control and view only, grabs the pointer, says what is shown (`host ·
//! display · frame size`), switches the host's sound on or off when offered,
//! picks the quality frames come at (presets, or the codec, JPEG quality
//! and bitrate cap one by one; applied without reconnecting) and shows the
//! block full screen. The canvas places the display ([`paint::placement`]) and
//! draws the host's pointer: under the local pointer while that drives it (the
//! local one hidden), else where the host reports it. Cards
//! over it say it is connecting, the host is unreachable, or sharing
//! failed, with what fixes it (try again; a virtual display, on hosts that
//! can make one; on this Mac, the System Settings pane that grants the
//! permission); a banner says why input goes nowhere while the host refuses
//! it.
//!
//! Input with control on ([`input`]): presses, moves and releases of every
//! button (captured while dragging), the wheel (pixels from trackpads,
//! lines from notched wheels), keys by their physical position (macOS key
//! codes to USB HID) with the modifiers held, and text an input method or a
//! keyless input commits. Tern's own chords stay Tern's; every other key
//! (⌃ and ⌥ chords, unbound ⌘ ones) goes to the host. ⌘C and ⌘V copy and
//! paste there with the host's chord (⌘ on a Mac, else Ctrl), this
//! clipboard's text going first; text the host copies comes back to this
//! clipboard. Focus leaving the block, or the window, releases everything
//! held there.
//!
//! The release chord (`release_screen`: ⌃⌥⎋, PCs Ctrl+Alt+Esc, after
//! virtual machines' ⌃⌥ and Ctrl+Alt) switches the block to view only,
//! letting go of everything held on the host and of a grabbed pointer: the
//! way out when the host is this machine, whose pointer and keys come back
//! to the block. Pressed again right away (its key lifted in between), it
//! turns control back on and goes to the host instead, as tmux's prefix
//! pressed twice does.
//!
//! Grabbing the pointer ([`input::Grab`]) locks it in the window where the
//! platform can (macOS, Windows, Linux: hidden, its motion relative) and
//! moves the host's pointer by that motion, so it reaches every edge of
//! the host's display; every key goes to the host then, Tern's own chords
//! too, but the release chord. The window losing focus, the block losing
//! the keys or control, and the release chord let go.
//!
//! Full screen puts the block over the whole window and the window in full
//! screen; Escape (in view only) or the toolbar's button leaves.

mod input;
mod paint;
#[cfg(native)]
pub mod world;

use std::{cell::RefCell, fmt::Write as _, num::NonZeroU32, rc::Rc};

use stencil_i18n::tr;
use stencil_kit::{MenuChild, MenuItem, Slider, SliderAction};
use stencil_math::Vec2;
use stencil_screen::{
	Display, Failure, FailureKind, Mirror, Os, Region,
	proto::{Codec, Cursor, Event, Open, Quality, Request, SessionEnv},
	translate::{Convention, Translator},
};
use stencil_ui::{Document, EventKind, NodeId, RetainedComponent, Tag, gfx, ui};
use tern_icons::Icon;
use web_time::Instant;

use self::paint::{Scene, Shape, Zoom};
use super::{
	Tern,
	commands::Command,
	keymap::{self, Action},
	menus,
	services::{self, Capability},
};
use crate::{
	daemon::client::{Client, ScreenSession},
	session::{
		Pane, ScreenBlock, ScreenCodec, ScreenKeys, ScreenQuality,
		hosts::{self, HostId, HostState},
	},
};

/// The class of a screen block's hidden text input, which takes its keys
/// and input methods' text (`keys` counts it as no text field).
pub const INPUT_CLASS: &str = "sc-input";
/// How long a resize waits after the last fit asked before asking the host
/// to fit its frames again (ms).
const FIT_MS: f64 = 100.0;
/// System Settings' Screen Recording pane (macOS).
const SCREEN_RECORDING: &str =
	"x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
/// System Settings' Accessibility pane (macOS), which lets an app control the
/// computer.
const ACCESSIBILITY: &str =
	"x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// A session hosted in this process: the engine and the mirror its frames
/// decode into.
#[cfg(desktop)]
struct Local {
	/// The host's side.
	server: stencil_screen::Server,
	/// The viewer's copy.
	mirror: Mirror,
}

/// Where a block's frames come from.
enum Link {
	/// The pane's host's daemon.
	Daemon(ScreenSession),
	/// This process (headless runs, which attach no daemon).
	#[cfg(desktop)]
	Local(Box<Local>),
}

impl Link {
	/// Sends `request` to the host.
	fn send(&self, request: Request) {
		match self {
			Self::Daemon(session) => session.send(request),
			#[cfg(desktop)]
			Self::Local(local) => local.server.send(request),
		}
	}

	/// The next chrome or input event; frames go to the mirror and sound is not
	/// shown.
	fn try_recv(&self) -> Option<Event> {
		match self {
			Self::Daemon(session) => session.try_recv(),
			#[cfg(desktop)]
			Self::Local(local) => loop {
				let event = local.server.try_recv()?;
				if matches!(event, Event::Audio { .. }) {
					continue;
				}
				if let Some(event) = local.mirror.apply(event) {
					return Some(event);
				}
			},
		}
	}

	/// The frames received so far.
	fn mirror(&self) -> &Mirror {
		match self {
			Self::Daemon(session) => session.mirror(),
			#[cfg(desktop)]
			Self::Local(local) => &local.mirror,
		}
	}
}

/// Where a block's session stands.
#[derive(Clone, Debug, PartialEq)]
enum Phase {
	/// Waiting for the block to show, its host's daemon or the first frame.
	Connecting,
	/// Frames arrive.
	Live,
	/// Sharing stopped ([`Event::Failed`]); trying again opens it anew.
	Failed(Failure),
}

/// The card over the canvas.
#[derive(Clone, Debug, PartialEq)]
enum Note {
	/// None: frames show.
	None,
	/// Waiting for the first frame.
	Connecting {
		/// Who shares.
		host:   String,
		/// The host may be showing a Wayland sharing dialog.
		portal: bool,
	},
	/// The host's daemon is out of reach.
	Lost {
		/// Who.
		host:   String,
		/// What its link is doing.
		detail: String,
	},
	/// Sharing failed.
	Failed {
		/// Why.
		failure: Failure,
		/// Who.
		host:    String,
		/// Its operating system, once it said.
		os:      Option<Os>,
		/// It is this machine (its settings open from here).
		here:    bool,
		/// The display to offer instead of the one that failed.
		instead: Option<Instead>,
	},
}

/// A display a failure card offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Instead {
	/// The host's main one.
	Main,
	/// A virtual one the host makes ([`Display::VIRTUAL_ID`]).
	Virtual,
}

/// Screen-specific context. Frame and pointer updates stay on the painter.
#[derive(Debug, PartialEq)]
struct Face {
	id:            u64,
	compact:       bool,
	/// The picker's label.
	display:       String,
	/// How large the display shows.
	zoom:          Zoom,
	/// Control or view only.
	control:       bool,
	/// The pointer and keys go to the host now (grabbing may start).
	drives:        bool,
	/// The pointer is grabbed.
	grab:          bool,
	/// The block covers the window.
	full:          bool,
	/// Whether the viewer and host use different shortcut conventions.
	keys:          bool,
	/// Whether sound is on, or `None` when it is not offered.
	sound:         Option<bool>,
	/// What the host says when it cannot share the requested sound.
	sound_failure: Option<String>,
	/// The quality asked for; `None` while the host lists no codecs (an
	/// older one, or before it says).
	quality:       Option<ScreenQuality>,
	/// `host · display · frame size`.
	status:        String,
	/// The card over the canvas.
	note:          Note,
	/// Why input goes nowhere (the host refuses it), and whether this
	/// machine's settings can fix it.
	banner:        Option<(String, bool)>,
	/// The release chord's keys (empty when unbound).
	release:       String,
}

impl Face {
	fn initial(id: u64, zoom: Zoom, control: bool) -> Self {
		Self {
			id,
			compact: false,
			display: String::new(),
			zoom,
			control,
			drives: false,
			grab: false,
			full: false,
			keys: false,
			sound: None,
			sound_failure: None,
			quality: None,
			status: String::new(),
			note: Note::None,
			banner: None,
			release: String::new(),
		}
	}
}

/// Actions emitted by [`ScreenPane`] to the window controller.
#[derive(Clone)]
enum ScreenAction {
	DisplayMenu(NodeId),
	ZoomStep(bool),
	ZoomMenu(NodeId),
	ToggleControl,
	ToggleGrab,
	KeysMenu(NodeId),
	ToggleSound,
	QualityMenu(NodeId),
	ToggleFull,
	OpenUrl(&'static str),
	MainDisplay,
	VirtualDisplay,
	Retry,
}

/// Only the painted surface and the IME focus target escape the template.
#[derive(Default)]
struct ScreenPane {
	canvas: Option<NodeId>,
	input:  Option<NodeId>,
}

impl ScreenPane {
	fn focus(doc: &mut Document, root: NodeId) {
		if let Some(input) = doc
			.component_state::<Self>(root)
			.and_then(|pane| pane.input)
		{
			doc.focus(input);
		}
	}
}

impl RetainedComponent for ScreenPane {
	type Action = ScreenAction;
	type Props<'a> = Face;
	type State = Self;

	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> =
		Some(("tn-screen", &stencil_ui::sheet!("../../../styles/screen.css")));

	fn mount(doc: &mut Document, parent: NodeId, face: Face) -> (NodeId, Self) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		doc.provide(root, Rc::new(face));
		(root, Self::default())
	}

	fn patch(doc: &mut Document, root: NodeId, _: &mut Self, face: Face) {
		doc.provide(root, Rc::new(face));
	}

	fn slot(_: &Document, _: NodeId, state: &Self) -> NodeId {
		state.canvas.expect("mounted screen canvas")
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut Self) {
		let face = doc
			.use_context::<Rc<Face>>(root)
			.expect("screen context")
			.clone();
		let id = face.id;
		let (grabbed, live, zoom) = (face.grab, face.drives, face.zoom);
		let display_title =
			tr!("widgets.screen.display_2", value = stencil_i18n::Arg::display(&face.display));
		let zoom_text = zoom_label(face.zoom);
		let zoom_title =
			tr!("widgets.screen.zoom_value", value = stencil_i18n::Arg::display(&zoom_text));
		let (ctl_icon, ctl_label, ctl_title) = if face.control {
			let title = if face.release.is_empty() {
				tr!("widgets.screen.control_the_pointer_and_keys_go_to_the_screen").into_owned()
			} else {
				tr!(
					"widgets.screen.control_the_pointer_and_keys_go_to_the_screen_for_view",
					value = stencil_i18n::Arg::display(&face.release),
				)
			};
			(Icon::Cursor, tr!("widgets.screen.control"), title)
		} else {
			(
				Icon::Eye,
				tr!("widgets.screen.view_only"),
				tr!("widgets.screen.view_only_the_pointer_and_keys_stay_here").into_owned(),
			)
		};
		let grab_title = if !face.drives {
			tr!("widgets.screen.grab_needs_control").into_owned()
		} else if face.release.is_empty() {
			tr!("widgets.screen.grab_the_pointer").into_owned()
		} else {
			tr!(
				"widgets.screen.grab_the_pointer_until",
				value = stencil_i18n::Arg::display(&face.release),
			)
		};
		let sound_on = face.sound == Some(true);
		let sound_title = face
			.sound_failure
			.as_ref()
			.map_or_else(|| tr!("widgets.screen.sound").into_owned(), Clone::clone);
		let quality_text = face.quality.map(quality_label).unwrap_or_default();
		let quality_title = if face.quality.is_some() {
			tr!("widgets.screen.quality_value", value = stencil_i18n::Arg::display(&quality_text))
		} else {
			String::new()
		};
		let full_title = if face.full {
			tr!("widgets.screen.exit_full_screen")
		} else {
			tr!("widgets.screen.full_screen")
		};
		let full_icon = if face.full {
			Icon::Minimize
		} else {
			Icon::FullScreen
		};

		ui!(patch doc, root =>
			<div class="tn-screen"
				on:pointerdown={move |doc, ev| {
					ScreenPane::focus(doc, root);
					ev.keep_focus();
				}}
				class:compact={face.compact}
				class:zoomed={face.zoom != Zoom::Fit}
				class:grab={face.grab}
				class:full={face.full}
				class:ctl={face.control}
				class:noted={face.note != Note::None}
				role="region" aria-label={tr!("widgets.screen.screen")}>
				<div class="sc-bar">
					<button class="btn sm quiet sc-pick" aria-haspopup="menu"
						title={display_title.clone()} aria-label={display_title}
						on:click={|doc, ev| doc.emit(ev.current, ScreenAction::DisplayMenu(ev.current))}>
						<i:monitor/><span class="lbl">{face.display.as_str()}</span><i:chev/>
					</button>
					<span class="sc-zoom" role="group" aria-label={tr!("widgets.screen.zoom")}>
						<button class="btn sm quiet icon sc-zo" title={tr!("widgets.screen.zoom_out")}
							aria-label={tr!("widgets.screen.zoom_out")}
							on:click={ScreenAction::ZoomStep(false)}><i:minus/></button>
						<button class="btn sm quiet sc-zl" aria-haspopup="menu"
							title={zoom_title.clone()} aria-label={zoom_title}
							on:click={|doc, ev| doc.emit(ev.current, ScreenAction::ZoomMenu(ev.current))}>
							{zoom_text}
						</button>
						<button class="btn sm quiet icon sc-zi" title={tr!("widgets.screen.zoom_in")}
							aria-label={tr!("widgets.screen.zoom_in")}
							on:click={ScreenAction::ZoomStep(true)}><i:plus/></button>
					</span>
					<button class="btn sm quiet sc-ctl" role="switch"
						title={ctl_title} aria-checked={if face.control { "true" } else { "false" }}
						aria-label={tr!("widgets.screen.control")}
						on:click={ScreenAction::ToggleControl}>
						<span class="sc-ctl-i" aria-hidden="true"><Icon props={ctl_icon}/></span>
						<span class="lbl">{ctl_label}</span>
					</button>
					<button class="btn sm quiet sc-grab" role="switch"
						class:dis={!face.drives}
						aria-disabled={if face.drives { "false" } else { "true" }}
						aria-checked={if face.grab { "true" } else { "false" }}
						aria-label={tr!("widgets.screen.grab_pointer")}
						title={grab_title}
						on:click={ScreenAction::ToggleGrab}>
						<i:lock/><span class="lbl">{tr!("widgets.screen.grab")}</span>
					</button>
					<span class="sc-sp"/>
					<span class="sc-status" title={face.status.as_str()}>{face.status.as_str()}</span>
					<button class="btn sm quiet icon sc-keys" class:off={!face.keys} aria-haspopup="menu"
						title={tr!("widgets.screen.keys")} aria-label={tr!("widgets.screen.keys")}
						on:click={|doc, ev| doc.emit(ev.current, ScreenAction::KeysMenu(ev.current))}>
						<i:keyboard/>
					</button>
					<button class="btn sm quiet icon sc-sound"
						class:off={face.sound.is_none()}
						class:failed={face.sound_failure.is_some()}
						role="switch"
						aria-checked={if sound_on { "true" } else { "false" }}
						title={sound_title} aria-label={tr!("widgets.screen.sound")}
						on:click={ScreenAction::ToggleSound}>
						if face.sound.is_some() {
							<Icon props={if sound_on { Icon::Volume } else { Icon::VolumeX }}/>
						}
					</button>
					<button class="btn sm quiet sc-q" class:off={face.quality.is_none()} aria-haspopup="menu"
						title={quality_title.clone()} aria-label={quality_title}
						on:click={|doc, ev| doc.emit(ev.current, ScreenAction::QualityMenu(ev.current))}>
						<i:sliders/><span class="lbl">{quality_text}</span><i:chev/>
					</button>
					<button class="btn sm quiet icon sc-full"
						title={full_title.clone()} aria-label={full_title}
						aria-pressed={if face.full { "true" } else { "false" }}
						on:click={ScreenAction::ToggleFull}>
						<Icon props={full_icon}/>
					</button>
				</div>
				<div class="sc-stage">
					<div ref={&mut state.canvas} class="sc-canvas" role="img"
						aria-label={tr!("widgets.screen.shared_screen")}
						on:pointerdown={move |doc, ev| input::press(doc, root, id, ev)}
						on:pointermove={move |doc, ev| input::motion(doc, id, grabbed, ev)}
						on:pointerup={move |doc, ev| input::lift(doc, id, grabbed || live, zoom, ev)}
						on:pointerleave={move |doc, _| super::defer_tracked(doc, move |app| input::pointer_left(app, id))}
						on:lostpointercapture={move |doc, _| super::defer_tracked(doc, move |app| input::lost(app, id))}
						on:pointercancel={move |doc, _| super::defer_tracked(doc, move |app| input::lost(app, id))}
						on:wheel={move |doc, ev| input::wheel(doc, id, grabbed, live, ev)}
						on:magnify={move |doc, ev| input::magnify(doc, id, ev)}/>
				</div>
				<textarea ref={&mut state.input} class={INPUT_CLASS} rows="1"
					aria-label={tr!("widgets.screen.keyboard_input_for_the_shared_screen")}
					spellcheck="false" autocomplete="off"
					on:keydown={|doc, ev| input::key_down(doc, ev)}
					on:keyup={move |doc, ev| input::key_up(doc, id, live, ev)}
					on:input={move |doc, ev| input::text(doc, id, ev.current)}
					on:blur={move |doc, _| super::defer_tracked(doc, move |app| input::blurred(app, id))}/>
				<div class="sc-banner" class:on={face.banner.is_some()} role="status">
					if let Some((reason, fixable)) = &face.banner {
						<div class="sc-pill" title={reason.as_str()}>
							<i:eye-off/>
							<span class="sc-pill-t">{tr!("widgets.screen.view_only")}</span>
							<span class="sc-pill-s">{reason.as_str()}</span>
							if *fixable {
								<button class="btn sm quiet"
									on:click={ScreenAction::OpenUrl(ACCESSIBILITY)}>
									{tr!("widgets.screen.open_accessibility_settings")}
								</button>
							}
						</div>
					}
				</div>
				<div class="sc-note">
					match &face.note {
						Note::None => {},
						Note::Connecting { host, portal } => {
							<div class="sc-card" role="status">
								<span class="sc-ring wait"><i:monitor/></span>
								<div class="sc-card-t">
									{tr!("widgets.screen.connecting_to", host = stencil_i18n::Arg::display(host))}
								</div>
								<div class="sc-card-s">
									{if *portal {
										tr!("widgets.screen.approve_on_host")
									} else {
										tr!("widgets.screen.the_screen_shows_once_its_first_frame_arrives")
									}}
								</div>
							</div>
						},
						Note::Lost { host, detail } => {
							<div class="sc-card" role="status">
								<span class="sc-ring"><i:plug/></span>
								<div class="sc-card-t">{
									if host == hosts::THIS_MACHINE_LABEL {
										tr!("widgets.screen.lost_the_session_daemon").into_owned()
									} else {
										tr!("widgets.screen.lost_the_connection_to", host = stencil_i18n::Arg::display(host))
									}
								}</div>
								if !detail.is_empty() {
									<div class="sc-card-s">{detail.as_str()}</div>
								}
							</div>
						},
						Note::Failed { failure, host, os, here, instead } => {
							<div class="sc-card" role="alert">
								<span class="sc-ring bad"><Icon props={match failure.kind {
									FailureKind::CapturePermission | FailureKind::InputPermission => Icon::Shield,
									FailureKind::Unsupported => Icon::SlashCircle,
									FailureKind::DisplayGone => Icon::Monitor,
									FailureKind::Other => Icon::Warn,
								}}/></span>
								<div class="sc-card-t">{failure_text(failure, host, *os, *here).0}</div>
								if !failure_text(failure, host, *os, *here).1.is_empty() {
									<div class="sc-card-s">{failure_text(failure, host, *os, *here).1}</div>
								}
								if !matches!(failure.kind, FailureKind::CapturePermission | FailureKind::InputPermission)
									&& !failure.message.is_empty()
								{
									<div class="sc-card-err">{failure.message.as_str()}</div>
								}
								<div class="sc-card-acts">
									if *here && cfg!(target_os = "macos") && os.is_none_or(|os| os == Os::Mac) {
										match failure.kind {
											FailureKind::CapturePermission => {
												<button class="btn sm" on:click={ScreenAction::OpenUrl(SCREEN_RECORDING)}>
													{tr!("widgets.screen.open_screen_recording_settings")}
												</button>
											},
											FailureKind::InputPermission => {
												<button class="btn sm" on:click={ScreenAction::OpenUrl(ACCESSIBILITY)}>
													{tr!("widgets.screen.open_accessibility_settings")}
												</button>
											},
											_ => {},
										}
									}
									match instead {
										Some(Instead::Main) => {
											<button class="btn sm quiet" on:click={ScreenAction::MainDisplay}>
												{tr!("widgets.screen.show_the_main_display")}
											</button>
										},
										Some(Instead::Virtual) => {
											<button class="btn sm quiet" on:click={ScreenAction::VirtualDisplay}>
												{tr!("widgets.screen.use_a_virtual_display")}
											</button>
										},
										None => {},
									}
									<button class="btn sm quiet" on:click={ScreenAction::Retry}>
										{tr!("widgets.screen.try_again")}
									</button>
								</div>
							</div>
						},
					}
				</div>
			</div>
		);
	}
}

/// What the window did for its screen blocks: the pointer lock and the
/// full screen it holds for them ([`host_sync`]).
#[derive(Debug, Default)]
pub struct WindowHold {
	/// The pointer is locked for a grab.
	pub locked:     bool,
	/// The window went full screen for a block (and leaves it with the
	/// block).
	pub fullscreen: bool,
}

/// One screen block's mounted view and its session.
pub struct ScreenView {
	/// The block.
	id:            u64,
	/// `.tn-screen` ([`ScreenPane`] root).
	root:          NodeId,
	/// What the painter draws.
	scene:         Rc<RefCell<Scene>>,
	/// The session, while the block shows.
	link:          Option<Link>,
	/// [`Request::Open`] went out on `link`.
	opened:        bool,
	/// The block as the session was last opened or changed for.
	applied:       Option<ScreenBlock>,
	/// Where the session stands.
	phase:         Phase,
	/// The host's operating system, once it said.
	os:            Option<Os>,
	/// What the host can share.
	displays:      Vec<Display>,
	/// What it shares.
	display:       Option<Display>,
	/// The frame's size.
	frame:         Option<[u32; 2]>,
	/// Frames shown since the view mounted.
	frames:        u64,
	/// When the last frame showed (scripts wait for frames to stop).
	shown_at:      Option<Instant>,
	/// Why the host refuses input, while it does.
	refused:       Option<Failure>,
	/// The frame size last asked for (`None`: the display's own).
	fit:           Option<[u32; 2]>,
	/// When it was asked (document ms).
	fit_at:        f64,
	/// Input state: physical keys and buttons sent, and the last pointer.
	held:          input::Held,
	/// Maps viewer key events to host shortcuts.
	translator:    Translator,
	/// The viewer and host conventions and whether translation is enabled.
	keymap:        Option<(Convention, Convention, bool)>,
	/// When the release chord last switched it to view only, while it may
	/// still be pressed again to go to the host.
	released:      Option<input::Released>,
	/// The grabbed pointer, while grabbed.
	grab:          Option<input::Grab>,
	/// Where a drag panning the display was last (viewport px).
	panning:       Option<Vec2>,
	/// The block covers the window.
	full:          bool,
	/// The codecs the host encodes (empty: an older host).
	codecs:        Vec<Codec>,
	/// The quality last asked of the host.
	asked:         Option<Quality>,
	/// Whether the host listed sound sharing.
	host_audio:    bool,
	/// The sound bitrate last asked of the host (`None`: off).
	asked_audio:   Option<NonZeroU32>,
	/// Why the host cannot share its sound, while it cannot.
	audio_failure: Option<Failure>,
}

impl ScreenView {
	/// Rebuilds shortcut translation if its conventions or mode changed.
	fn translate_keys(&mut self, viewer: Convention, keys: ScreenKeys) {
		let keymap = self
			.os
			.map(|os| (viewer, Convention::of(os), keys == ScreenKeys::Translate));
		if self.keymap == keymap {
			return;
		}
		input::release(self);
		self.translator = keymap.map_or_else(Translator::default, |(viewer, host, translate)| {
			Translator::new(viewer, host, translate)
		});
		self.keymap = keymap;
	}

	/// The viewer's shortcuts if they differ from the host's.
	fn foreign_keys(&self) -> Option<Convention> {
		let (viewer, host, _) = self.keymap?;
		(viewer != host).then_some(viewer)
	}

	/// Shows the block over the whole window (`full`) or back in its pane.
	/// A pane clips what it holds, so while full screen the block lives
	/// beside `panel` (`#panel`), under the document's root.
	fn cover(&mut self, ui: &mut Document, to: NodeId, full: bool) {
		if self.full != full {
			self.full = full;
			ui.append(to, self.root);
		}
	}

	fn canvas(&self, ui: &Document) -> NodeId {
		ui.component_slot::<ScreenPane>(self.root)
	}

	/// Whether keyboard focus is inside the block.
	pub fn holds_focus(&self, ui: &Document) -> bool {
		ui.focused()
			.is_some_and(|f| f == self.root || ui.ancestors(f).any(|a| a == self.root))
	}

	/// Gives the canvas's input keyboard focus.
	pub fn focus(&self, ui: &mut Document) {
		ScreenPane::focus(ui, self.root);
	}

	/// A full-screen root lives outside the retiring pane. In either case
	/// the canvas owns both images and retires them with its subtree.
	pub fn release(&self, ui: &mut Document) {
		if self.full {
			ui.remove(self.root);
		}
	}

	/// Whether its pointer and keys go to the host now: control is on and
	/// a session shares.
	fn live(&self, control: bool) -> bool {
		control && self.link.is_some() && self.phase == Phase::Live
	}

	/// How large the display shows.
	fn zoom(&self) -> Zoom {
		self.scene.borrow().zoom
	}

	/// Whether the pointer is grabbed.
	pub const fn grabbed(&self) -> bool {
		self.grab.is_some()
	}

	/// Asks the host for `quality` (here: it is this machine) when it lists
	/// codecs and was asked otherwise.
	fn ask_quality(&mut self, quality: ScreenQuality, here: bool) {
		let Some(wanted) = quality.negotiate(here, &self.codecs) else {
			return;
		};
		if self.asked == Some(wanted) {
			return;
		}
		if let Some(link) = &self.link {
			tracing::debug!(id = self.id, ?wanted, "screen quality asked");
			link.send(Request::Quality(wanted));
			self.asked = Some(wanted);
		}
	}

	/// Whether to offer sound; playing this machine's sound back through its
	/// daemon would echo.
	fn sound_offered(&self) -> bool {
		#[cfg(desktop)]
		let local = matches!(self.link, Some(Link::Local(_)));
		#[cfg(not(desktop))]
		let local = false;
		self.host_audio && (local || !hosts::on_this_machine(hosts::host_of(self.id)))
	}

	/// The sound bitrate this block wants, if sound is on and offered.
	fn wanted_audio(&self, block: &ScreenBlock) -> Option<NonZeroU32> {
		(block.sound && self.sound_offered()).then(|| block.quality.audio_kbps())
	}

	/// Changes sound on an opened link, without reopening the display.
	fn ask_audio(&mut self, block: &ScreenBlock) {
		let wanted = self.wanted_audio(block);
		if self.host_audio
			&& wanted != self.asked_audio
			&& let Some(link) = &self.link
		{
			link.send(Request::Audio(wanted));
			self.asked_audio = wanted;
			if wanted.is_none() {
				self.audio_failure = None;
			}
		}
	}

	/// Opens or restarts the display, with the current quality and sound
	/// settings.
	fn send_open(&mut self, block: &ScreenBlock, fit: Option<[u32; 2]>) {
		if let Some(link) = &self.link {
			let open = open_request(self.id, block, fit, self.wanted_audio(block));
			self.asked = Some(open.quality);
			self.asked_audio = open.audio;
			self.audio_failure = None;
			link.send(Request::Open(open));
		}
	}

	/// Clears link-specific state after a session closes.
	fn forget_link(&mut self, ui: &mut Document) {
		input::forget(ui, self);
		self.opened = false;
		self.applied = None;
		self.asked = None;
		self.host_audio = false;
		self.asked_audio = None;
		self.audio_failure = None;
		self.phase = Phase::Connecting;
	}
}

/// Mounts screen block `id`'s view into its pane body.
pub fn mount(ui: &mut Document, body: NodeId, id: u64, block: &ScreenBlock) -> ScreenView {
	let zoom = if block.actual {
		Zoom::Scale(1.0)
	} else {
		Zoom::Fit
	};
	let root = ui.mount_component::<ScreenPane>(body, Face::initial(id, zoom, block.control));
	let scene = Rc::new(RefCell::new(Scene { zoom, ..Scene::default() }));
	let canvas = ui.component_slot::<ScreenPane>(root);
	ui.on_action::<ScreenAction>(root, move |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| match action {
			ScreenAction::DisplayMenu(anchor) => display_menu(app, id, anchor),
			ScreenAction::ZoomStep(inward) => zoom_step(app, id, inward),
			ScreenAction::ZoomMenu(anchor) => zoom_menu(app, id, anchor),
			ScreenAction::ToggleControl => toggle_control(app, id),
			ScreenAction::ToggleGrab => toggle_grab(app, id),
			ScreenAction::KeysMenu(anchor) => keys_menu(app, id, anchor),
			ScreenAction::ToggleSound => toggle_sound(app, id),
			ScreenAction::QualityMenu(anchor) => quality_menu(app, id, anchor),
			ScreenAction::ToggleFull => toggle_full(app, id),
			ScreenAction::OpenUrl(url) => app.system.open_url(url),
			ScreenAction::MainDisplay => main_display(app, id),
			ScreenAction::VirtualDisplay => virtual_display(app, id),
			ScreenAction::Retry => retry(app, id),
		});
		true
	});
	ui.set_painted(canvas, paint::Canvas(Rc::clone(&scene)));
	ScreenView {
		id,
		root,
		scene,
		link: None,
		opened: false,
		applied: None,
		phase: Phase::Connecting,
		os: None,
		displays: Vec::new(),
		display: None,
		frame: None,
		frames: 0,
		shown_at: None,
		refused: None,
		fit: None,
		fit_at: f64::NEG_INFINITY,
		held: input::Held::default(),
		translator: Translator::default(),
		keymap: None,
		released: None,
		grab: None,
		panning: None,
		full: false,
		codecs: Vec::new(),
		asked: None,
		host_audio: false,
		asked_audio: None,
		audio_failure: None,
	}
}

/// Opens a screen block of the current host's display beside the focused
/// pane; it takes the keys.
pub fn open(app: &mut Tern) {
	tracing::debug!("screen block opening");
	app.session.new_screen();
	app.render();
}

/// Whether the focused pane is a screen block.
pub fn focused(app: &Tern) -> bool {
	app.session.focused().is_some_and(|p| p.screen().is_some())
}

/// Whether the focused pane is a screen block with control on.
pub fn controlled(app: &Tern) -> bool {
	app.session
		.focused()
		.and_then(Pane::screen)
		.is_some_and(|b| b.control)
}

/// The release chord: the focused screen block switches to view only and
/// lets go of everything it holds on its host. The chord pressed again
/// right away goes to the host instead ([`input::key_down`]).
pub fn release_control(app: &mut Tern) {
	let Some(id) = app.session.focus_id().filter(|_| controlled(app)) else {
		return;
	};
	tracing::debug!(id, "screen control released");
	app.session.set_screen_control(id, false);
	let at = app.ui.now;
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::screen::ScreenView>(id)
	{
		input::release(view);
		view.grab = None;
		view.released = Some(input::Released { at, lifted: false });
	}
	app.render();
}

/// Reads the input mode without cloning the display name on every move.
fn control_on(app: &Tern, id: u64) -> bool {
	app.session
		.pane(id)
		.and_then(Pane::screen)
		.map_or(ScreenBlock::new().control, |block| block.control)
}

/// Screen block `id`'s display and modes (the defaults once it is gone).
fn block_of(app: &Tern, id: u64) -> ScreenBlock {
	app.session
		.pane(id)
		.and_then(Pane::screen)
		.cloned()
		.unwrap_or_default()
}

/// How far a block's host is: whether a session can open, else the card
/// that says why not.
#[derive(Clone, Debug, PartialEq)]
enum Reach {
	/// A session can open: through the host's daemon, or in this process.
	Ready,
	/// The host's daemon is out of reach.
	Lost(String),
}

/// What the views call host `host`: this machine, or its name.
fn host_name(app: &Tern, host: HostId) -> String {
	match app.session.host(host) {
		Some(h) if !h.is_local() => h.name.clone(),
		_ => String::from(hosts::THIS_MACHINE_LABEL),
	}
}

/// Whether host `host`'s daemon can take a session now.
fn reach(app: &Tern, host: HostId) -> Reach {
	if app.session.screen_client(host).is_some() || hosts_here(app, host) {
		return match app.session.host(host).map(|h| &h.link.state) {
			Some(state @ (HostState::Reconnecting { .. } | HostState::Failed(_))) => {
				Reach::Lost(state.describe())
			},
			_ => Reach::Ready,
		};
	}
	match app.session.host(host).map(|h| &h.link.state) {
		Some(state) if host != hosts::LOCAL => Reach::Lost(state.describe()),
		_ => Reach::Lost(tr!("widgets.screen.reconnecting_to_the_session_daemon").into_owned()),
	}
}

/// Whether host `host`'s screen is shared from this process: headless
/// runs attach no daemon (and share the synthetic pattern).
const fn hosts_here(app: &Tern, host: HostId) -> bool {
	host == hosts::LOCAL && app.session.is_ephemeral() && stencil_screen::SUPPORTED
}

/// The screen block's stage registration.
pub(in crate::view) static FACTORY: super::block::Factory = super::block::Factory {
	accepts: |_, pane| pane.screen().is_some(),
	prepare: None,
	mount:   |mut cx| {
		cx.chrome(Icon::Monitor, "screen");
		let id = cx.pane.id;
		let block = cx.pane.screen().expect("a screen block");
		// A press on the display opens the pane's menu (secondary, hold).
		cx.ui
			.on(cx.slots.body, EventKind::PointerDown, move |doc, ev| {
				let secondary = ev.button == stencil_ui::PointerButton::Secondary
					|| (cfg!(target_os = "macos") && ev.mods.secondary);
				if !secondary || doc.closest(ev.target, "input").is_some() {
					return;
				}
				ev.prevent();
				ev.stop();
				let (x, y) = (ev.x, ev.y);
				crate::view::defer(doc, move |app| {
					menus::pane_menu(app, id, stencil_termview::GridMenu { x, y, ..Default::default() });
				});
			});
		let view = mount(cx.ui, cx.slots.body, id, block);
		let owner = view.root;
		services::subscribe_tracked(cx.ui, owner, &[Capability::Screen], move |app| {
			receive_host(app, id, owner);
		});
		Box::new(view)
	},
	sync:    Some(sync),
	detach:  Some(|app, id| {
		let Tern { ui, stage, .. } = app;
		if let Some(view) = stage.registered::<ScreenView>(id) {
			view.release(ui);
		}
	}),
	focus:   Some(|app, id| {
		super::block::take_keys(app, id, ScreenView::holds_focus, ScreenView::focus);
	}),
	fit:     None,
	head:    None,
	phone:   None,
};

/// Holds a session for screen block `id` while it shows and drops it
/// otherwise, carries it over to its host's new connection, follows the
/// block's display and mode, and brings its chrome up to date.
fn sync(app: &mut Tern, id: u64) {
	let _span = tracing::trace_span!("screen_sync").entered();
	let shown = app.session.tab().is_some_and(|t| t.visible().contains(&id));
	let viewer = input::convention(app.session.settings.keyboard());
	let block = block_of(app, id);
	let host = hosts::host_of(id);
	let reach = reach(app, host);
	connect(app, id, shown, &block, &reach);
	if let Some(view) = app.stage.registered_mut::<ScreenView>(id) {
		view.translate_keys(viewer, block.keys);
	}
	if let Some(view) = app.stage.registered::<ScreenView>(id) {
		let face = face(app, view, &block, &reach);
		app.ui.provide(view.root, Rc::new(face));
	}
}

/// Moves every screen session on `host` to its new connection `client`
/// ([`crate::view::reconnect`]).
pub(crate) fn reattach(app: &mut Tern, host: hosts::HostId, client: &Client) {
	for view in app
		.stage
		.registered_views_mut::<crate::view::screen::ScreenView>()
	{
		if hosts::host_of(view.id) == host
			&& let Some(Link::Daemon(link)) = &mut view.link
		{
			link.reattach(client);
		}
	}
}

/// Starts, keeps, moves or drops block `id`'s session as it shows or hides
/// and its host's link comes and goes; sends what changed in its block.
fn connect(app: &mut Tern, id: u64, shown: bool, block: &ScreenBlock, reach: &Reach) {
	let host = hosts::host_of(id);
	let here = hosts_here(app, host);
	let Tern { ui, session, stage, .. } = app;
	let Some((_, body)) = stage.native_body(id) else {
		return;
	};
	let Some(view) = stage.registered_mut::<crate::view::screen::ScreenView>(id) else {
		return;
	};
	if !shown {
		view.grab = None;
		view.cover(ui, body, false);
		if view.link.take().is_some() {
			tracing::debug!(id, "screen session closed: hidden");
			view.forget_link(ui);
		}
		return;
	}
	match (&mut view.link, session.screen_client(host)) {
		(Some(Link::Daemon(_)), Some(_)) => {},
		(None, Some(client)) if *reach == Reach::Ready => {
			tracing::debug!(id, host, "screen session opening");
			view.link = Some(Link::Daemon(client.screen_session()));
		},
		#[cfg(desktop)]
		(None, None) if here => {
			let wake = session.waker_for(Capability::Screen);
			tracing::debug!(id, "screen session opening in this process");
			match stencil_screen::Server::start(wake) {
				Ok(server) => {
					view.link = Some(Link::Local(Box::new(Local { server, mirror: Mirror::new() })));
				},
				Err(error) => {
					view.phase = Phase::Failed(Failure::new(
						FailureKind::Other,
						tr!("widgets.screen.cannot_start", error = stencil_i18n::Arg::display(&error),),
					));
					return;
				},
			}
		},
		_ => {},
	}
	#[cfg(not(desktop))]
	let _ = here;
	let Some(applied) = view
		.applied
		.clone()
		.filter(|_| view.opened && view.link.is_some())
	else {
		return;
	};
	if applied.display != block.display {
		// Another display: the session starts over on it, fitted as now.
		view.send_open(block, view.fit);
		view.phase = Phase::Connecting;
	}
	if applied.control && !block.control {
		input::release(view);
		view.grab = None;
	}
	if applied.actual != block.actual {
		let mut scene = view.scene.borrow_mut();
		scene.zoom = if block.actual {
			Zoom::Scale(1.0)
		} else {
			Zoom::Fit
		};
		scene.center = None;
		drop(scene);
		ui.mark_paint(view.canvas(ui));
	}
	if applied.quality != block.quality {
		view.ask_quality(block.quality, here || hosts::on_this_machine(host));
	}
	view.ask_audio(block);
	view.applied = Some(block.clone());
}

/// The [`Open`] block `id` sends, its frames fitting `fit` (device px;
/// `None`: the display's own size), at the block's quality (automatic:
/// frames from another machine may come lossy, photographic tiles as
/// JPEG) and with sound at `audio` kbit/s (`None`: off). A Linux host on
/// this machine shares the graphical session this window is in, which a
/// session daemon started before the compositor does not know.
fn open_request(
	id: u64,
	block: &ScreenBlock,
	fit: Option<[u32; 2]>,
	audio: Option<NonZeroU32>,
) -> Open {
	let here = hosts::on_this_machine(hosts::host_of(id));
	Open {
		display: block.display.clone(),
		fit,
		quality: block.quality.resolve(here),
		session: (here && cfg!(target_os = "linux")).then(SessionEnv::current),
		audio,
	}
}

/// The frame size a view at `zoom` asks for, its canvas `canvas` device px
/// and its display `display`: the canvas's when fitted; zoomed out, the
/// display at that zoom; else the display's own (`None`).
fn wanted_fit(zoom: Zoom, canvas: Option<[u32; 2]>, display: Option<&Display>) -> Option<[u32; 2]> {
	match zoom {
		Zoom::Fit => canvas,
		Zoom::Scale(s) if s < 1.0 => display.map(|d| {
			#[expect(
				clippy::cast_possible_truncation,
				clippy::cast_sign_loss,
				clippy::cast_precision_loss,
				reason = "display px, positive and far below 2^24"
			)]
			let px = |v: u32| (v as f32 * s).ceil().max(1.0) as u32;
			[px(d.width), px(d.height)]
		}),
		Zoom::Scale(_) => None,
	}
}

/// The canvas's box in device px (`None` before layout).
fn canvas_px(ui: &Document, view: &ScreenView) -> Option<[u32; 2]> {
	let gfx::Size { w, h } = ui.box_size(view.canvas(ui));
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "a box's device px, rounded and positive"
	)]
	let px = |v: f32| (v * ui.scale).round().max(0.0) as u32;
	let size = [px(w), px(h)];
	(size[0] > 0 && size[1] > 0).then_some(size)
}

/// Opens each shown block's session once layout sizes its canvas, then asks
/// the host to fit frames again as the canvas resizes (at most every
/// [`FIT_MS`]); whether a fit still waits (frames needed).
pub fn fit(app: &mut Tern) -> bool {
	let now = app.ui.now;
	let blocks: Vec<(u64, ScreenBlock)> = app
		.stage
		.registered_views::<crate::view::screen::ScreenView>()
		.filter(|v| v.link.is_some())
		.map(|v| (v.id, block_of(app, v.id)))
		.collect();
	let Tern { ui, stage, .. } = app;
	let mut waiting = false;
	for (id, block) in blocks {
		let Some(view) = stage.registered_mut::<crate::view::screen::ScreenView>(id) else {
			continue;
		};
		let canvas = canvas_px(ui, view);
		let zoom = view.zoom();
		let Some(link) = &view.link else {
			continue;
		};
		if !view.opened {
			// Fitted frames want the canvas's size first.
			if zoom != Zoom::Fit || canvas.is_some() {
				let fit = wanted_fit(zoom, canvas, view.display.as_ref());
				view.send_open(&block, fit);
				view.opened = true;
				view.fit = fit;
				view.fit_at = now;
				view.applied = Some(block);
			}
			continue;
		}
		let want = wanted_fit(zoom, canvas.or(view.fit), view.display.as_ref());
		if want == view.fit {
			continue;
		}
		if now - view.fit_at < FIT_MS {
			waiting = true;
			continue;
		}
		link.send(Request::Fit(want));
		view.fit = want;
		view.fit_at = now;
	}
	waiting
}

/// Apply host events, upload changed regions and acknowledge frames. Only
/// changes to this block's chrome need a sync; drawing needs no app render.
fn receive_host(app: &mut Tern, id: u64, owner: NodeId) {
	if app
		.stage
		.registered::<ScreenView>(id)
		.is_none_or(|v| v.root != owner || v.link.is_none())
	{
		return;
	}
	let host = hosts::host_of(id);
	let here = hosts::on_this_machine(host) || hosts_here(app, host);
	let block = block_of(app, id);
	let viewer = input::convention(app.session.settings.keyboard());
	let Tern { ui, stage, system, .. } = app;
	let changed = stage
		.registered_mut::<ScreenView>(id)
		.is_some_and(|view| receive(ui, system, view, &block, here, viewer));
	if changed {
		sync(app, id);
	}
}

/// Takes `view`'s events and frames (its block `block`, on this machine
/// when `here`); whether its chrome may have changed.
fn receive(
	ui: &mut Document,
	system: &mut stencil_window::system::System,
	view: &mut ScreenView,
	block: &ScreenBlock,
	here: bool,
	viewer: Convention,
) -> bool {
	let control = block.control;
	let _span = tracing::trace_span!("screen_receive", id = view.id).entered();
	let Some(link) = &view.link else {
		return false;
	};
	let mut changed = false;
	let mut failed = false;
	let mut listed = false;
	while let Some(event) = link.try_recv() {
		// Pointer moves change only the canvas; sound packets never change the
		// chrome.
		changed |= !matches!(event, Event::CursorAt { .. } | Event::Audio { .. });
		match event {
			Event::Host { os, displays, codecs, audio } => {
				view.os = Some(os);
				view.displays = displays;
				view.codecs = codecs;
				view.host_audio = audio;
				listed = true;
			},
			Event::Started { display, width, height } => {
				tracing::debug!(id = view.id, width, height, "screen sharing started");
				let mut scene = view.scene.borrow_mut();
				scene.display = [display.width, display.height];
				drop(scene);
				view.display = Some(display);
				view.frame = Some([width, height]);
				if matches!(view.phase, Phase::Failed(_)) {
					view.phase = Phase::Connecting;
				}
			},
			// Frames decode into the mirror; none come here.
			Event::Frame { .. } => {},
			Event::Cursor(shape) => {
				set_shape(ui, view, shape);
				ui.mark_paint(view.canvas(ui));
			},
			Event::CursorAt { x, y } => {
				view.scene.borrow_mut().at = Some(Vec2::new(x, y));
				ui.mark_paint(view.canvas(ui));
			},
			Event::Clipboard(text) => {
				// Only a session the user drives brings the host's
				// clipboard here.
				if control {
					system.set_clipboard(stencil_window::ClipboardData {
						text: Some(text),
						..stencil_window::ClipboardData::default()
					});
				}
			},
			Event::Input(refusal) => view.refused = refusal,
			Event::Audio { .. } => {},
			Event::AudioStatus(failure) => view.audio_failure = failure,
			Event::Failed(failure) => {
				tracing::debug!(id = view.id, kind = ?failure.kind, "screen sharing failed");
				view.phase = Phase::Failed(failure);
				failed = true;
			},
		}
	}
	if failed {
		// The session released everything it held.
		input::forget(ui, view);
		view.grab = None;
	}
	if listed {
		view.translate_keys(viewer, block.keys);
		// A host without the codec asked for gets one it has.
		view.ask_quality(block.quality, here);
	}
	let Some(link) = &view.link else {
		return changed;
	};
	let canvas = view.canvas(ui);
	let shown = link
		.mirror()
		.drain(|size, region| upload(ui, &view.scene, canvas, size, region));
	if let Some(seq) = shown {
		link.send(Request::Ack(seq));
		view.frames += 1;
		view.shown_at = Some(Instant::now());
		if view.phase == Phase::Connecting {
			view.phase = Phase::Live;
			changed = true;
		}
	}
	changed
}

/// Writes `region` of a `size` frame into the canvas's image, making a new
/// image when the frame's size changed.
fn upload(
	ui: &mut Document,
	scene: &RefCell<Scene>,
	canvas: NodeId,
	size: [u32; 2],
	region: Region<'_>,
) {
	let rect = region.rect;
	let mut scene = scene.borrow_mut();
	let key = match scene.image {
		Some(key) if scene.frame == size => key,
		old => {
			let whole = rect.x == 0 && rect.y == 0 && [rect.width, rect.height] == size;
			let pixels = if whole {
				tight(region)
			} else {
				// Opaque black until the rest arrives.
				[0, 0, 0, 255].repeat(size[0] as usize * size[1] as usize)
			};
			let data = gfx::ImageData {
				width:  size[0],
				height: size[1],
				format: gfx::ImageFormat::Rgba8Premul,
				bytes:  pixels,
			};
			let key = if let Some(old_key) = old {
				ui.replace_image_for(canvas, old_key, data)
			} else {
				ui.add_image_for(canvas, data)
			};
			scene.image = Some(key);
			scene.frame = size;
			ui.mark_paint(canvas);
			if whole {
				return;
			}
			key
		},
	};
	let at =
		gfx::ImageRegion { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
	ui.update_image(key, at, region.pixels, region.stride);
}

/// `region`'s rows packed tightly.
fn tight(region: Region<'_>) -> Vec<u8> {
	let row = region.rect.width as usize * 4;
	let rows = region.rect.height as usize;
	if region.stride == row {
		return region.pixels[..row * rows].to_vec();
	}
	let mut out = Vec::with_capacity(row * rows);
	for y in 0..rows {
		let at = y * region.stride;
		out.extend_from_slice(&region.pixels[at..at + row]);
	}
	out
}

/// Uploads the host's pointer shape (`None`: the frames draw it).
fn set_shape(ui: &mut Document, view: &ScreenView, cursor: Option<Cursor>) {
	let canvas = view.canvas(ui);
	let mut scene = view.scene.borrow_mut();
	let old = scene.shape.take();
	let Some(cursor) = cursor.filter(|c| c.width > 0 && c.height > 0) else {
		if let Some(old) = old {
			ui.release_image_for(canvas, old.key);
		}
		return;
	};
	let mut rgba = cursor.rgba;
	// Straight alpha to premultiplied.
	for px in rgba.as_chunks_mut::<4>().0 {
		let a = u16::from(px[3]);
		for c in &mut px[..3] {
			#[expect(clippy::cast_possible_truncation, reason = "a channel times alpha over 255")]
			let premul = ((u16::from(*c) * a + 127) / 255) as u8;
			*c = premul;
		}
	}
	let data = gfx::ImageData {
		width:  cursor.width,
		height: cursor.height,
		format: gfx::ImageFormat::Rgba8Premul,
		bytes:  rgba,
	};
	let key = if let Some(old) = old {
		ui.replace_image_for(canvas, old.key, data)
	} else {
		ui.add_image_for(canvas, data)
	};
	scene.shape = Some(Shape { key, size: [cursor.width, cursor.height], hotspot: cursor.hotspot });
}

/// What this block's chrome shows now.
fn face(app: &Tern, view: &ScreenView, block: &ScreenBlock, reach: &Reach) -> Face {
	let id = view.id;
	let host = hosts::host_of(id);
	let name = host_name(app, host);
	let selected = view.display.as_ref().or_else(|| {
		view.displays.iter().find(|d| match &block.display {
			Some(wanted) => d.id == *wanted,
			None => d.primary,
		})
	});
	let portal =
		selected.is_some_and(|d| matches!(&*d.id, Display::PORTAL_ID | Display::VIRTUAL_ID));
	let display =
		selected.map_or_else(|| tr!("widgets.screen.display").into_owned(), |d| d.name.clone());
	let mut status = name.clone();
	if let Some(d) = &view.display {
		status.push_str(" · ");
		status.push_str(&d.name);
	}
	if let Some([w, h]) = view.frame.filter(|_| view.phase == Phase::Live) {
		let _ = write!(status, " · {w}×{h}");
	}
	let here = hosts::on_this_machine(host) || hosts_here(app, host);
	let note = match (reach, &view.phase) {
		(Reach::Lost(detail), _) if !hosts_here(app, host) => {
			Note::Lost { host: name, detail: detail.clone() }
		},
		(_, Phase::Failed(failure)) => {
			let instead = instead(block.display.as_deref(), &view.displays, failure.kind);
			Note::Failed { failure: failure.clone(), host: name, os: view.os, here, instead }
		},
		// A frame from before stays while the session comes back.
		(_, Phase::Connecting) if portal || view.scene.borrow().image.is_none() => {
			Note::Connecting { host: name, portal }
		},
		_ => Note::None,
	};
	let banner = view
		.refused
		.as_ref()
		.filter(|_| block.control && view.phase == Phase::Live)
		.map(|refusal| {
			let fixable =
				here && cfg!(target_os = "macos") && refusal.kind == FailureKind::InputPermission;
			(refusal.message.clone(), fixable)
		});
	let sound = view.sound_offered().then_some(block.sound);
	let sound_failure = view
		.audio_failure
		.as_ref()
		.filter(|_| sound == Some(true))
		.map(|failure| failure.message.clone());
	Face {
		id,
		compact: !view.full && app.session.tab().is_some_and(|tab| tab.pip(id).is_some()),
		display,
		zoom: view.zoom(),
		control: block.control,
		drives: view.live(block.control),
		grab: view.grabbed(),
		full: view.full,
		keys: view.foreign_keys().is_some(),
		sound,
		sound_failure,
		quality: (!view.codecs.is_empty()).then_some(block.quality),
		status,
		note,
		banner,
		release: keymap::shown_label(&Action::Run(Command::ReleaseScreen)),
	}
}

/// The display to offer when sharing `chosen` (`None`: the main one) of the
/// host's `displays` failed: a virtual one when the host makes them, else the
/// main one if the shared one went away. A failed virtual one leads back to
/// the main one.
fn instead(chosen: Option<&str>, displays: &[Display], failure: FailureKind) -> Option<Instead> {
	if chosen == Some(Display::VIRTUAL_ID) {
		Some(Instead::Main)
	} else if displays.iter().any(|d| d.id == Display::VIRTUAL_ID) {
		Some(Instead::Virtual)
	} else {
		(failure == FailureKind::DisplayGone).then_some(Instead::Main)
	}
}

/// What the zoom menu and button call `zoom`.
fn zoom_label(zoom: Zoom) -> String {
	match zoom {
		Zoom::Fit => tr!("widgets.screen.fit").into_owned(),
		Zoom::Scale(s) => format!("{:.0}%", s * 100.0),
	}
}

/// What the quality menu and button call `quality`.
fn quality_label(quality: ScreenQuality) -> String {
	match quality {
		ScreenQuality::Auto => tr!("widgets.screen.quality_auto"),
		ScreenQuality::Lossless => tr!("widgets.screen.quality_lossless"),
		ScreenQuality::High => tr!("widgets.screen.quality_high"),
		ScreenQuality::Balanced => tr!("widgets.screen.quality_balanced"),
		ScreenQuality::Low => tr!("widgets.screen.quality_low"),
		ScreenQuality::Custom { .. } => tr!("widgets.screen.quality_custom"),
	}
	.into_owned()
}

/// A failure's title and explanation for people, as host `host` (this
/// machine when `here`, on `os` once known) can fix it.
fn failure_text(failure: &Failure, host: &str, os: Option<Os>, here: bool) -> (String, String) {
	// "On box, allow …" there; "Allow …" here.
	let fix = |what: &str| {
		if here {
			let mut chars = what.chars();
			chars
				.next()
				.map_or_default(|c| c.to_uppercase().chain(chars).collect())
		} else {
			tr!(
				"widgets.screen.on",
				host = stencil_i18n::Arg::display(&host),
				what = stencil_i18n::Arg::display(&what),
			)
		}
	};
	let mac = os.is_none_or(|os| os == Os::Mac) && (!here || cfg!(target_os = "macos"));
	match failure.kind {
		FailureKind::CapturePermission if mac => (
			tr!("widgets.screen.screen_recording_is_off_for_tern").into_owned(),
			fix(&tr!("widgets.screen.allow_tern_in_system_settings_privacy_security_screen_s")),
		),
		FailureKind::CapturePermission => (
			if os == Some(Os::Linux) && !failure.message.is_empty() {
				// The host distinguishes an unanswered portal dialog from a
				// refusal.
				failure.message.clone()
			} else {
				tr!(
					"widgets.screen.declined_to_share_its_screen",
					host = stencil_i18n::Arg::display(&host)
				)
			},
			fix(&tr!("widgets.screen.accept_the_screen_sharing_request_or_allow_screen_captu")),
		),
		FailureKind::InputPermission if mac => (
			tr!("widgets.screen.tern_can_t_control_this_screen").into_owned(),
			fix(&tr!("widgets.screen.allow_tern_in_system_settings_privacy_security_accessib")),
		),
		FailureKind::InputPermission => (
			tr!("widgets.screen.tern_can_t_control_this_screen").into_owned(),
			fix(&tr!("widgets.screen.allow_remote_control_in_the_screen_sharing_request_then")),
		),
		FailureKind::Unsupported => (
			tr!("widgets.screen.can_t_share_its_screen", host = stencil_i18n::Arg::display(&host)),
			tr!("widgets.screen.it_has_no_graphical_session_tern_can_capture").into_owned(),
		),
		FailureKind::DisplayGone => (
			tr!("widgets.screen.the_display_went_away").into_owned(),
			tr!("widgets.screen.it_was_unplugged_or_the_session_on_it_locked_or_ended").into_owned(),
		),
		FailureKind::Other => {
			(tr!("widgets.screen.screen_sharing_stopped").into_owned(), String::new())
		},
	}
}

/// Tries block `id`'s session again: the same display and fit.
fn retry(app: &mut Tern, id: u64) {
	let block = block_of(app, id);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::screen::ScreenView>(id)
	{
		view.phase = Phase::Connecting;
		if view.opened {
			view.send_open(&block, view.fit);
		}
	}
	app.render();
}

/// Ends block `id`'s session and opens a fresh one (the pane menu's
/// Reconnect).
fn reconnect(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::screen::ScreenView>(id)
		&& view.link.take().is_some()
	{
		tracing::debug!(id, "screen session reconnecting");
		view.forget_link(&mut app.ui);
	}
	app.render();
}

/// Shows the host's main display in block `id`.
fn main_display(app: &mut Tern, id: u64) {
	let block = block_of(app, id);
	app.session.set_screen_display(id, None);
	if block.display.is_none() {
		retry(app, id);
	}
	app.render();
}

/// Shows a virtual display the host makes in block `id`.
fn virtual_display(app: &mut Tern, id: u64) {
	app.session
		.set_screen_display(id, Some(Display::VIRTUAL_ID.to_owned()));
	app.render();
}

/// Switches block `id` between control and view only.
fn toggle_control(app: &mut Tern, id: u64) {
	let on = control_on(app, id);
	app.session.set_screen_control(id, !on);
	app.render();
}

/// Switches playback of block `id`'s host sound on or off.
fn toggle_sound(app: &mut Tern, id: u64) {
	let Some(block) = app.session.pane(id).and_then(Pane::screen) else {
		return;
	};
	let on = !block.sound;
	app.session.set_screen_sound(id, on);
	app.render();
}

/// The canvas's size (CSS px), the shared display's size and the device
/// px per CSS px of block `id`'s view.
fn geometry(app: &Tern, id: u64) -> Option<(stencil_math::Size, [u32; 2], f32)> {
	let view = app
		.stage
		.registered::<crate::view::screen::ScreenView>(id)?;
	let size = app.ui.box_size(view.canvas(&app.ui));
	Some((size, view.scene.borrow().display, app.ui.scale))
}

/// Shows block `id`'s display at `zoom`, keeping the display point under
/// canvas point `at` (CSS px; `None`: the middle) in place. Fit and actual
/// size are the block's modes (every window follows); other zooms this
/// window's.
pub(super) fn set_zoom(app: &mut Tern, id: u64, zoom: Zoom, at: Option<Vec2>) {
	let Some((size, display, scale)) = geometry(app, id) else {
		return;
	};
	if let Some(view) = app.stage.registered::<crate::view::screen::ScreenView>(id) {
		let mut scene = view.scene.borrow_mut();
		if let Zoom::Scale(to) = zoom {
			let at = at.unwrap_or_else(|| Vec2::new(size.w / 2.0, size.h / 2.0));
			scene.center =
				Some(paint::zoom_at(size, display, scene.zoom, scene.center, scale, to, at));
		} else {
			scene.center = None;
		}
		scene.zoom = zoom;
		drop(scene);
		app.ui.mark_paint(view.canvas(&app.ui));
	}
	match zoom {
		Zoom::Fit => app.session.set_screen_actual(id, false),
		Zoom::Scale(s) if (s - 1.0).abs() < f32::EPSILON => app.session.set_screen_actual(id, true),
		Zoom::Scale(_) => {},
	}
	app.render();
}

/// Zooms block `id` one step in or out.
pub(super) fn zoom_step(app: &mut Tern, id: u64, inward: bool) {
	let Some((size, display, scale)) = geometry(app, id) else {
		return;
	};
	let Some(zoom) = app
		.stage
		.registered::<crate::view::screen::ScreenView>(id)
		.map(ScreenView::zoom)
	else {
		return;
	};
	let fit = paint::fit_scale(size, display, scale);
	if fit <= 0.0 {
		return;
	}
	set_zoom(app, id, paint::step(zoom, fit, inward), None);
}

/// The zoom menu under `anchor`: fit, then the usual zooms, the current
/// one checked.
fn zoom_menu(app: &mut Tern, id: u64, anchor: NodeId) {
	let Some(now) = app
		.stage
		.registered::<crate::view::screen::ScreenView>(id)
		.map(ScreenView::zoom)
	else {
		return;
	};
	let mut items = vec![
		MenuItem::new(tr!("widgets.screen.fit_to_block"))
			.radio(now == Zoom::Fit)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| set_zoom(app, id, Zoom::Fit, None));
			}),
	];
	for scale in [0.5, 1.0, 1.5, 2.0, 4.0] {
		let zoom = Zoom::Scale(scale);
		let label = if (scale - 1.0_f32).abs() < f32::EPSILON {
			tr!(
				"widgets.screen.actual_size_value",
				value = stencil_i18n::Arg::display(&zoom_label(zoom))
			)
		} else {
			zoom_label(zoom)
		};
		items.push(
			MenuItem::new(label)
				.radio(now == zoom)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| set_zoom(app, id, zoom, None));
				}),
		);
	}
	items.push(MenuItem::separator());
	items.push(
		MenuItem::new(tr!("widgets.screen.zoom_in"))
			.lead(Icon::ZoomIn)
			.keep_open()
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| zoom_step(app, id, true));
			}),
	);
	items.push(
		MenuItem::new(tr!("widgets.screen.zoom_out"))
			.lead(Icon::ZoomOut)
			.keep_open()
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| zoom_step(app, id, false));
			}),
	);
	menus::toggle_below(app, anchor, items);
}

/// Grabs block `id`'s pointer (`on`, while it drives its host) or lets
/// it go. The host's pointer starts where it was last sent, or in the
/// display's middle.
pub fn grab(app: &mut Tern, id: u64, on: bool) {
	let control = control_on(app, id);
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::screen::ScreenView>(id)
	else {
		return;
	};
	if on && view.live(control) {
		let display = view.scene.borrow().display;
		tracing::debug!(id, "screen pointer grabbed");
		view.grab = Some(input::Grab::start(view.held.at, display));
		view.focus(&mut app.ui);
	} else if view.grab.take().is_some() {
		tracing::debug!(id, "screen pointer let go");
	}
	app.render();
}

/// Grabs block `id`'s pointer or lets it go.
fn toggle_grab(app: &mut Tern, id: u64) {
	let on = app
		.stage
		.registered::<crate::view::screen::ScreenView>(id)
		.is_some_and(ScreenView::grabbed);
	grab(app, id, !on);
}

/// Shows block `id` over the whole window, the window full screen, or
/// back in its place.
pub fn set_full(app: &mut Tern, id: u64, on: bool) {
	let to = if on {
		app.ui
			.parent(app.regions.panel)
			.unwrap_or(app.regions.panel)
	} else {
		let Some((_, body)) = app.stage.native_body(id) else {
			return;
		};
		body
	};
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::screen::ScreenView>(id)
	{
		tracing::debug!(id, on, "screen block full screen");
		view.cover(&mut app.ui, to, on);
		view.focus(&mut app.ui);
	}
	app.render();
}

/// Shows block `id` full screen or leaves.
fn toggle_full(app: &mut Tern, id: u64) {
	let on = app
		.stage
		.registered::<crate::view::screen::ScreenView>(id)
		.is_some_and(|v| v.full);
	set_full(app, id, !on);
}

/// The focused screen block, its pointer and keys driving its host or
/// not.
fn focused_id(app: &Tern) -> Option<u64> {
	app.session.focus_id().filter(|_| focused(app))
}

/// Full screen for the focused screen block (on or off).
pub fn toggle_focused_full(app: &mut Tern) {
	if let Some(id) = focused_id(app) {
		toggle_full(app, id);
	}
}

/// Grabs the focused screen block's pointer or lets it go.
pub fn toggle_focused_grab(app: &mut Tern) {
	if let Some(id) = focused_id(app) {
		toggle_grab(app, id);
	}
}

/// Whether the focused screen block drives its host (its pointer may be
/// grabbed).
pub fn drives(app: &Tern) -> bool {
	focused_id(app).is_some_and(|id| {
		let control = control_on(app, id);
		app.stage
			.registered::<crate::view::screen::ScreenView>(id)
			.is_some_and(|v| v.live(control))
	})
}

/// The quality rows for block `id` at `quality` (`here`: its host is this
/// machine; `codecs`: those its host lists): the presets the codecs allow,
/// then the codec, JPEG quality and bitrate cap one by one (Custom).
fn quality_items(id: u64, quality: ScreenQuality, here: bool, codecs: &[Codec]) -> Vec<MenuItem> {
	let mut items: Vec<MenuItem> = ScreenQuality::PRESETS
		.into_iter()
		.filter(|p| codecs.contains(&p.resolve(here).codec))
		.map(|preset| {
			MenuItem::new(quality_label(preset))
				.detail(quality_detail(preset.resolve(here)))
				.radio(quality == preset)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						app.session.set_screen_quality(id, preset);
						app.render();
					});
				})
		})
		.collect();
	items.push(MenuItem::section(tr!("widgets.screen.quality_custom")));
	let ScreenQuality::Custom { codec, jpeg, bitrate } = quality.custom(here) else {
		return items;
	};
	let custom = matches!(quality, ScreenQuality::Custom { .. });
	for (choice, label) in [
		(ScreenCodec::Lossless, tr!("widgets.screen.codec_lossless")),
		(ScreenCodec::Jpeg, tr!("widgets.screen.codec_jpeg")),
	] {
		if !codecs.contains(&choice.codec()) {
			continue;
		}
		items.push(
			MenuItem::new(label)
				.radio(custom && codec == choice)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| customize(app, id, here, |c, _, _| *c = choice));
				}),
		);
	}
	let paired = codecs.contains(&Codec::Jpeg);
	if paired {
		let at = JPEG_STEPS.iter().rposition(|&q| q <= jpeg).unwrap_or(0);
		let slider = Slider::new(
			tr!("widgets.screen.jpeg_quality"),
			JPEG_STEPS.iter().map(u8::to_string).collect(),
		)
		.value(at)
		.disabled(codec != ScreenCodec::Jpeg);
		let child = MenuChild::new(move |doc: &mut Document, slot: NodeId| {
			let root = doc.mount_component::<Slider>(slot, slider);
			doc.add_class(root, "sc-quality-slider");
			doc.on_action::<SliderAction>(root, move |doc, act| {
				if let SliderAction::Commit(i) = *act {
					let q = JPEG_STEPS[i.min(JPEG_STEPS.len() - 1)];
					crate::view::defer(doc, move |app| customize(app, id, here, |_, jpeg, _| *jpeg = q));
				}
				true
			});
		});
		items.push(MenuItem::row(tr!("widgets.screen.jpeg_quality"), child).lead(Icon::Image));
	}
	let kbps = bitrate.map_or(0, std::num::NonZeroU32::get);
	let at = BITRATE_STEPS.iter().rposition(|&s| s <= kbps).unwrap_or(0);
	let slider = Slider::new(
		tr!("widgets.screen.bitrate"),
		BITRATE_STEPS
			.iter()
			.map(|&kbps| bitrate_text(kbps))
			.collect(),
	)
	.value(at);
	let child = MenuChild::new(move |doc: &mut Document, slot: NodeId| {
		let root = doc.mount_component::<Slider>(slot, slider);
		if paired {
			doc.add_class(root, "sc-quality-slider");
		}
		doc.on_action::<SliderAction>(root, move |doc, act| {
			if let SliderAction::Commit(i) = *act {
				let cap = std::num::NonZeroU32::new(BITRATE_STEPS[i.min(BITRATE_STEPS.len() - 1)]);
				crate::view::defer(doc, move |app| {
					customize(app, id, here, |_, _, bitrate| *bitrate = cap)
				});
			}
			true
		});
	});
	items.push(MenuItem::row(tr!("widgets.screen.bitrate"), child).lead(Icon::Gauge));
	items
}

/// Changes one part of block `id`'s custom quality with `change` (the
/// codec, JPEG quality or bitrate cap), starting from what it asks now
/// (`here`: its host is this machine).
fn customize(
	app: &mut Tern,
	id: u64,
	here: bool,
	change: impl FnOnce(&mut ScreenCodec, &mut u8, &mut Option<std::num::NonZeroU32>),
) {
	let ScreenQuality::Custom { mut codec, mut jpeg, mut bitrate } =
		block_of(app, id).quality.custom(here)
	else {
		return;
	};
	change(&mut codec, &mut jpeg, &mut bitrate);
	app.session
		.set_screen_quality(id, ScreenQuality::Custom { codec, jpeg, bitrate });
	app.render();
}

/// The JPEG qualities the Custom slider goes through.
const JPEG_STEPS: [u8; 10] = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100];
/// The bitrate caps (kbit/s) the Custom slider goes through; 0: no cap.
const BITRATE_STEPS: [u32; 11] =
	[0, 500, 1_000, 2_000, 4_000, 8_000, 12_000, 20_000, 30_000, 50_000, 100_000];

/// A bitrate cap's text: `4 Mbit/s`, `500 kbit/s`, or none.
fn bitrate_text(kbps: u32) -> String {
	match kbps {
		0 => tr!("widgets.screen.no_cap").into_owned(),
		k if k % 1_000 == 0 => tr!("widgets.screen.mbps", value = stencil_i18n::Arg::from(k / 1_000)),
		k => tr!("widgets.screen.kbps", value = stencil_i18n::Arg::from(k)),
	}
}

/// What a quality asks, for its menu row: codec, JPEG quality, cap.
fn quality_detail(q: Quality) -> String {
	let codec = match q.codec {
		Codec::Lossless => tr!("widgets.screen.codec_lossless").into_owned(),
		Codec::Jpeg => format!("{} {}", tr!("widgets.screen.codec_jpeg"), q.jpeg),
	};
	let cap = bitrate_text(q.bitrate.map_or(0, std::num::NonZeroU32::get));
	format!("{codec} · {cap}")
}

/// The shortcut mode menu under `anchor` for keyboards with different
/// conventions.
fn keys_menu(app: &mut Tern, id: u64, anchor: NodeId) {
	let Some(viewer) = app
		.stage
		.registered::<crate::view::screen::ScreenView>(id)
		.and_then(ScreenView::foreign_keys)
	else {
		return;
	};
	let current = block_of(app, id).keys;
	let detail = match viewer {
		Convention::Mac => tr!("widgets.screen.command_as_ctrl"),
		Convention::Pc => tr!("widgets.screen.ctrl_as_command"),
	};
	let select = move |mode| {
		move |doc: &mut Document| {
			crate::view::defer(doc, move |app| {
				app.session.set_screen_keys(id, mode);
				app.render();
			});
		}
	};
	let items = vec![
		MenuItem::new(tr!("widgets.screen.translate_shortcuts"))
			.detail(detail)
			.radio(current == ScreenKeys::Translate)
			.on_click(select(ScreenKeys::Translate)),
		MenuItem::new(tr!("widgets.screen.keys_as_pressed"))
			.radio(current == ScreenKeys::AsPressed)
			.on_click(select(ScreenKeys::AsPressed)),
	];
	menus::toggle_below(app, anchor, items);
}

/// The quality menu under `anchor`.
fn quality_menu(app: &mut Tern, id: u64, anchor: NodeId) {
	let Some(view) = app.stage.registered::<crate::view::screen::ScreenView>(id) else {
		return;
	};
	let host = hosts::host_of(id);
	let here = hosts::on_this_machine(host) || hosts_here(app, host);
	let items = quality_items(id, block_of(app, id).quality, here, &view.codecs);
	menus::toggle_below(app, anchor, items);
}

/// The display menu under `anchor`: the host's displays, the shared one
/// checked.
fn display_menu(app: &mut Tern, id: u64, anchor: NodeId) {
	let Some(view) = app.stage.registered::<crate::view::screen::ScreenView>(id) else {
		return;
	};
	let current = view.display.as_ref().map(|d| d.id.clone());
	let mut items: Vec<MenuItem> = view
		.displays
		.iter()
		.map(|d| {
			// A portal's displays have no size until first shared.
			let label = if d.width == 0 {
				d.name.clone()
			} else {
				format!("{}  {}×{}", d.name, d.width, d.height)
			};
			let display = d.id.clone();
			let item = MenuItem::new(label).on_click(move |doc: &mut Document| {
				let display = display.clone();
				crate::view::defer(doc, move |app| {
					app.session.set_screen_display(id, Some(display));
					app.render();
				});
			});
			if current.as_deref() == Some(d.id.as_str()) {
				item.lead(Icon::Check)
			} else {
				item
			}
		})
		.collect();
	if items.is_empty() {
		items.push(MenuItem::new(tr!("widgets.screen.waiting_for_the_host_s_displays")));
	}
	menus::toggle_below(app, anchor, items);
}

/// The pane menu's screen items for block `id`: the zoom on one row (fit,
/// actual size, out, in) and full screen; control or view only, the
/// pointer grab while it drives, quality; reconnect. None for other blocks.
pub fn pane_items(app: &Tern, id: u64) -> Vec<MenuItem> {
	let Some(block) = app.session.pane(id).and_then(Pane::screen) else {
		return Vec::new();
	};
	let (mode, control) = if block.control {
		(tr!("widgets.screen.view_only"), false)
	} else {
		(tr!("widgets.screen.control"), true)
	};
	let view = app.stage.registered::<crate::view::screen::ScreenView>(id);
	let now = view.map_or(
		if block.actual {
			Zoom::Scale(1.0)
		} else {
			Zoom::Fit
		},
		ScreenView::zoom,
	);
	let zoom_to = |icon: Icon, title: std::borrow::Cow<'static, str>, to: Zoom| menus::RowButton {
		icon,
		title: title.into_owned(),
		on: now == to,
		run: Rc::new(move |app: &mut Tern| set_zoom(app, id, to, None)),
	};
	let step = |icon: Icon, title: std::borrow::Cow<'static, str>, inward: bool| menus::RowButton {
		icon,
		title: title.into_owned(),
		on: false,
		run: Rc::new(move |app: &mut Tern| zoom_step(app, id, inward)),
	};
	// "Scale": the pane menu's own Zoom (the block) follows below.
	let zoom = menus::icon_row(tr!("widgets.screen.scale"), Icon::ZoomIn, vec![
		zoom_to(Icon::Shrink, tr!("widgets.screen.fit_to_block"), Zoom::Fit),
		zoom_to(Icon::Expand, tr!("widgets.screen.actual_size"), Zoom::Scale(1.0)),
		step(Icon::ZoomOut, tr!("widgets.screen.zoom_out"), false),
		step(Icon::ZoomIn, tr!("widgets.screen.zoom_in"), true),
	]);
	let full = view.is_some_and(|v| v.full);
	let grabbed = view.is_some_and(ScreenView::grabbed);
	let drives = view.is_some_and(|v| v.live(block.control));
	let mut toggle = MenuItem::new(mode)
		.lead(if control { Icon::Cursor } else { Icon::Eye })
		.on_click(move |doc: &mut Document| {
			crate::view::defer(doc, move |app| {
				app.session.set_screen_control(id, control);
				app.render();
			});
		});
	let chord = |command: Command| keymap::shown_label(&Action::Run(command));
	let full_item = MenuItem::new(if full {
		tr!("widgets.screen.exit_full_screen")
	} else {
		tr!("widgets.screen.full_screen")
	})
	.lead(if full {
		Icon::Minimize
	} else {
		Icon::FullScreen
	})
	.keys(&chord(Command::ScreenFullScreen))
	.on_click(move |doc: &mut Document| {
		crate::view::defer(doc, move |app| set_full(app, id, !full));
	});
	let grab_item = MenuItem::new(tr!("widgets.screen.grab_pointer"))
		.lead(Icon::Lock)
		.checked(grabbed)
		.keys(&chord(Command::ScreenGrab))
		.on_click(move |doc: &mut Document| {
			crate::view::defer(doc, move |app| grab(app, id, !grabbed));
		});
	let quality = view.filter(|v| !v.codecs.is_empty()).map(|v| {
		let host = hosts::host_of(id);
		let here = hosts::on_this_machine(host) || hosts_here(app, host);
		MenuItem::submenu(
			tr!("widgets.screen.quality"),
			quality_items(id, block.quality, here, &v.codecs),
		)
		.lead(Icon::Sliders)
	});
	// The release chord switches to view only from the keyboard.
	if !control {
		let keys = keymap::shown_caps(&Action::Run(Command::ReleaseScreen));
		if !keys.is_empty() {
			toggle = toggle.sub(crate::view::menus::chord(&keys));
		}
	}
	let mut items = vec![zoom, full_item, MenuItem::separator(), toggle];
	// The grab drives the host: offered while the block does (or holds it).
	if drives || grabbed {
		items.push(grab_item);
	}
	items.extend(quality);
	items.push(MenuItem::separator());
	items.push(
		MenuItem::new(tr!("widgets.screen.reconnect"))
			.lead(Icon::Repeat)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| reconnect(app, id));
			}),
	);
	items.push(MenuItem::separator());
	items
}

/// Whether a grabbed pointer holds the window's pointer events: a block's
/// pointer is grabbed.
pub fn grabbing(app: &Tern) -> bool {
	app.stage
		.registered_views::<crate::view::screen::ScreenView>()
		.any(ScreenView::grabbed)
}

/// The grabbed block's id.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn grabbed_id(app: &Tern) -> Option<u64> {
	app.stage
		.registered_views::<crate::view::screen::ScreenView>()
		.find(|v| v.grabbed())
		.map(|v| v.id)
}

/// A pointer event of the window while the pointer is locked for a grab.
///
/// Motion moves the host's pointer, presses, releases and scrolls go to
/// the host where it is; whether it was the grab's. The lock ending lets
/// go of the grab.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[expect(clippy::cast_possible_truncation, reason = "pointer travel in points")]
pub fn locked_event(app: &mut Tern, event: &stencil_platform::Event) -> bool {
	use stencil_platform::Event as E;
	if matches!(event, E::PointerUnlocked) {
		app.screen_hold.locked = false;
		if let Some(id) = grabbed_id(app) {
			grab(app, id, false);
		}
		return true;
	}
	if !app.screen_hold.locked {
		return false;
	}
	let Some(id) = grabbed_id(app) else {
		return false;
	};
	match event {
		E::PointerDelta { dx, dy, mods } => {
			input::grab_motion(app, id, Vec2::new(*dx as f32, *dy as f32), *mods);
		},
		E::PointerMove { .. } => {},
		E::PointerDown { button, mods, .. } => input::grab_button(app, id, *button, true, *mods),
		E::PointerUp { button, mods, .. } => input::grab_button(app, id, *button, false, *mods),
		E::Scroll { dx, dy, precise, mods, .. } => {
			input::grab_wheel(app, id, Vec2::new(*dx as f32, *dy as f32), *precise, *mods);
		},
		_ => return false,
	}
	true
}

/// Brings the window to what its screen blocks want: the pointer locked
/// while one grabs it, full screen while one covers the window (left
/// again with it, unless the window was full screen before).
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn host_sync(app: &mut Tern, host: &mut stencil_platform::Host) {
	let lock = grabbing(app) && app.session.window_focused;
	if app.screen_hold.locked != lock {
		app.screen_hold.locked = lock;
		host.set_pointer_lock(lock);
	}
	let full = app
		.stage
		.registered_views::<crate::view::screen::ScreenView>()
		.any(|v| v.full);
	if full && !app.screen_hold.fullscreen && !host.is_fullscreen() {
		app.screen_hold.fullscreen = true;
		host.toggle_fullscreen();
	} else if !full && std::mem::take(&mut app.screen_hold.fullscreen) && host.is_fullscreen() {
		host.toggle_fullscreen();
	}
}

/// Copy with screen block `id` focused: the host's copy chord (what it
/// copies comes back to this clipboard); false for other blocks and while
/// the host isn't driven.
pub fn copy(app: &mut Tern, id: u64) -> bool {
	let control = control_on(app, id);
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::screen::ScreenView>(id)
		.filter(|v| v.live(control))
	else {
		return false;
	};
	input::chord(view, stencil_screen::keys::Code(input::HID_C));
	true
}

/// Paste with a screen block focused: `text` (unless empty) onto the
/// host's clipboard, then its paste chord; false when no driven screen
/// block has focus.
pub fn paste(app: &mut Tern, text: &str) -> bool {
	let Some(id) = app.session.focus_id().filter(|_| focused(app)) else {
		return false;
	};
	let control = control_on(app, id);
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::screen::ScreenView>(id)
		.filter(|v| v.live(control))
	else {
		return false;
	};
	if let Some(link) = &view.link
		&& !text.is_empty()
	{
		link.send(Request::Clipboard(text.to_owned()));
	}
	input::chord(view, stencil_screen::keys::Code(input::HID_V));
	true
}

/// The window lost focus: every block lets go of what it holds on its
/// host.
pub fn window_blurred(app: &mut Tern) {
	for view in app
		.stage
		.registered_views_mut::<crate::view::screen::ScreenView>()
	{
		input::release(view);
		view.grab = None;
	}
}

/// Reads connection and frame facts; the shared picture itself is not text.
pub fn read(app: &Tern, id: u64, caps: &super::read::Caps) -> serde_json::Value {
	use serde_json::json;
	let Some(v) = app.stage.registered::<crate::view::screen::ScreenView>(id) else {
		return json!({ "phase": "connecting", "host": host_name(app, hosts::host_of(id)) });
	};
	let block = block_of(app, id);
	json!({
		"host": host_name(app, hosts::host_of(id)),
		"display": v.display.as_ref().map(|d| &d.id),
		"phase": match &v.phase {
			Phase::Connecting => "connecting", Phase::Live => "live", Phase::Failed(_) => "failed",
		},
		"failure": match &v.phase {
			Phase::Failed(f) => Some(json!({
				"kind": format!("{:?}", f.kind),
				"message": super::read::prefix(&f.message, caps.chars),
			})),
			_ => None,
		},
		"control": block.control,
		"frame": v.frame.map(|[w, h]| json!({ "w": w, "h": h })),
	})
}

/// Every screen block's view for `state.screen_blocks`.
pub fn state(app: &Tern) -> serde_json::Value {
	let blocks: Vec<serde_json::Value> = app
		.stage
		.registered_views::<crate::view::screen::ScreenView>()
		.map(|v| {
			let block = block_of(app, v.id);
			let failure = match &v.phase {
				Phase::Failed(f) => {
					serde_json::json!({ "kind": format!("{:?}", f.kind), "message": f.message })
				},
				_ => serde_json::Value::Null,
			};
			serde_json::json!({
				"id": v.id,
				"host": host_name(app, hosts::host_of(v.id)),
				"display": v.display.as_ref().map(|d| d.id.clone()),
				"display_name": v.display.as_ref().map(|d| d.name.clone()),
				"displays": v.displays.iter().map(|d| d.id.clone()).collect::<Vec<_>>(),
				"chosen": block.display,
				"actual": block.actual,
				"control": block.control,
				"sound": block.sound,
				"sound_offered": v.sound_offered(),
				"sound_kbps": v.asked_audio.map(NonZeroU32::get),
				"sound_failure": v.audio_failure.as_ref().map(|f| &f.message),
				"zoom": match v.zoom() {
					Zoom::Fit => serde_json::Value::from("fit"),
					Zoom::Scale(s) => serde_json::Value::from(f64::from(s)),
				},
				"center": v.scene.borrow().center.map(|c| [c.x, c.y]),
				"grab": v.grab.map(|g| [g.at.x, g.at.y]),
				"full": v.full,
				"quality": serde_json::to_value(block.quality).unwrap_or_default(),
				"asked": v.asked.map(|q| serde_json::json!({
					"codec": format!("{:?}", q.codec),
					"jpeg": q.jpeg,
					"kbps": q.bitrate.map(std::num::NonZeroU32::get),
				})),
				"codecs": v.codecs.iter().map(|c| format!("{c:?}")).collect::<Vec<_>>(),
				"frame": v.frame,
				"fit": v.fit,
				"frames": v.frames,
				"connected": v.link.is_some() && v.phase == Phase::Live,
				"failure": failure,
				"input_refused": v.refused.as_ref().map(|r| r.message.clone()),
				"cursor": v.scene.borrow().shape.is_some(),
			})
		})
		.collect();
	serde_json::json!(blocks)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	#[cfg(native)]
	fn single_sliders_keep_their_full_track_on_a_narrow_phone() {
		use crate::{session::Session, settings::Settings, view::phone};

		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		app.ui.set_viewport(320.0, 693.0, 1.0);
		phone::Script::Phone(None).run(&mut app).expect("phone");
		app.render();
		app.ui.update(0.0);
		let single = MenuChild::new(|doc: &mut Document, slot: NodeId| {
			doc.mount_component::<Slider>(slot, Slider::new("Scale", vec!["1".into(), "2".into()]));
		});
		let bitrate = quality_items(1, ScreenQuality::Auto, true, &[Codec::Lossless]);
		for items in [bitrate, vec![MenuItem::row("Scale", single)]] {
			let menu = menus::open_at(&mut app, 8.0, 10.0, items);
			let ui = &mut app.ui;
			ui.update(1000.0);
			let tracks = ui.query_all_in(menu.root, ".sld-track").expect("tracks");
			let &[track] = tracks.as_slice() else {
				panic!("expected one slider")
			};
			assert_eq!(ui.box_size(track).w, 112.0);
			let row = ui.closest(track, ".mi-row").expect("row");
			assert_eq!(ui.box_size(row).h, 32.0);
			menus::close(&mut app);
		}
	}

	#[test]
	fn a_failure_card_offers_another_display_to_show() {
		let display = |id: &str| Display { id: id.to_owned(), ..Display::default() };
		let plain = [display("1"), display("2")];
		let makes = [display(Display::PORTAL_ID), display(Display::VIRTUAL_ID)];
		let (gone, other) = (FailureKind::DisplayGone, FailureKind::Other);
		// A host that makes no virtual display: only a display gone has another.
		assert_eq!(instead(Some("2"), &plain, gone), Some(Instead::Main));
		assert_eq!(instead(None, &plain, other), None);
		// One that does offers it however the screen failed, and the way back.
		for kind in [gone, other, FailureKind::CapturePermission] {
			assert_eq!(instead(None, &makes, kind), Some(Instead::Virtual));
			assert_eq!(instead(Some(Display::VIRTUAL_ID), &makes, kind), Some(Instead::Main));
		}
		// The host no longer lists the one that failed.
		assert_eq!(instead(Some(Display::VIRTUAL_ID), &plain, gone), Some(Instead::Main));
	}
}
