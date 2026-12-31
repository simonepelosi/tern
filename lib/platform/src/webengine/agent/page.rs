//! A page that is a block of the host process.
//!
//! The block opens with the page and its id arrives later, so what is
//! asked of the page before that waits its turn. From then on the page
//! long-polls the block's `events` and reports them as the in-process
//! engines report theirs. A visible page is presented: on macOS to the
//! host's Mach service, its frames shown on its web view's screen as the
//! buffers arrive (by the frame thread, `frames`, else through its sink); on
//! Windows into its window ([`Page::present_into`]), drawn there by its web
//! process. Once a navigation's first frame is on screen, the web view hears
//! [`WebViewEvent::Painted`] (Windows: at the commit).
//!
//! The user's input goes in as the host's trusted `input` steps, live: a
//! step a request, which the host sends the page as it comes, with no round
//! trips through the page in between.
//!
//! A page nobody drives answers JavaScript dialogs as the engines do on
//! their own (dismissed) and holds the keyboard only while its view does;
//! a driven one ([`Page::call`]) is the host's to drive. Where the host's
//! clipboard is not the system's (Windows), the system clipboard is carried
//! to and from the host's own around the Edit commands.
//!
//! A block may open before its web view and outlive it: the host keeps
//! blocks ready for the pages to come and parks the pages whose web views
//! went ([`Host::page`]). Such a page has no [`View`]: what it reports goes
//! nowhere, and it is neither shown nor presented, until a web view takes
//! it up.

#[cfg(target_os = "macos")]
use std::time::Instant;
use std::{
	cell::{Cell, RefCell},
	rc::Rc,
	sync::Arc,
};

#[cfg(target_os = "macos")]
use objc2_core_foundation::CFRetained;
use serde_json::{Value as Json, json};
#[cfg(windows)]
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_input::Held;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::super::engine::{Format, Frame, Shm, Sink};
#[cfg(feature = "webview-drive")]
use super::calls::{self, Answers};
#[cfg(target_os = "macos")]
use super::{
	super::engine::IoSurface,
	frames::{Frames, key},
	mach,
};
use super::{
	super::{
		Clipboard, SCALES,
		engine::{Input, WheelStep, second_end},
		keys,
		webkit::Report,
	},
	Answered, Edit, Host, shm,
	wire::{self, Answer, Event, Fault, FaultKind},
};
use crate::{ClipboardData, Code, Cursor, PointerButton, WebNav, WebViewEvent, keycodes};
#[cfg(feature = "webview-drive")]
use crate::{WebAnswer, WebCall};

#[cfg(target_os = "macos")]
mod offstage;

/// What pauses the media of a page as it parks ([`Inner::silence`]).
const PAUSE_MEDIA: &str =
	"() => { for (const media of document.querySelectorAll('video, audio')) media.pause(); }";

/// A page of the host process. Dropped, it closes, or waits parked for
/// another web view ([`Inner::retire`]).
pub struct Page {
	/// Its state, which its requests' answers reach while it lives.
	inner: Rc<Inner>,
}

/// The web view a page belongs to: where it reports, draws and shows its
/// cursor.
pub(super) struct View {
	/// Where the page reports.
	report: Report,
	/// Where its frames go.
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	sink:   Sink,
	/// Where its cursor goes.
	cursor: Box<dyn Fn(Cursor)>,
}

impl View {
	/// A web view the page reports to through `report`, handing its cursor
	/// to `cursor`; macOS and Linux: its frames go to `sink`.
	pub(super) fn new(
		report: Report,
		#[cfg(any(target_os = "macos", target_os = "linux"))] sink: Sink,
		cursor: impl Fn(Cursor) + 'static,
	) -> Self {
		Self {
			report,
			#[cfg(any(target_os = "macos", target_os = "linux"))]
			sink,
			cursor: Box::new(cursor),
		}
	}
}

/// What a page's reports said of where it is, for parking it
/// ([`Inner::parkable`]) and finding it again ([`Inner::shows`]).
#[derive(Default)]
struct Seen {
	/// The address it shows.
	url:    String,
	/// The address it was last asked to load.
	asked:  String,
	/// Its last navigation failed, or its web process ended, since.
	failed: bool,
}

/// Where a page's block is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Block {
	/// Asked for: its id is on its way.
	Opening,
	/// Open, with this id.
	Open(u64),
	/// Closed, never opened, or gone with the host.
	Closed,
}

/// The JavaScript dialog a driven page reported.
#[cfg(feature = "webview-drive")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Dialog {
	/// None.
	#[default]
	None,
	/// One the host holds for the app's answer.
	Held,
	/// One the host answered itself (an alert, a `beforeunload`): the
	/// app's answer has nothing left to do.
	Answered,
}

/// What driving a page keeps.
#[cfg(feature = "webview-drive")]
#[derive(Default)]
struct Drive {
	/// Driven (from its first call on): it reports what driven pages do.
	driven:  Cell<bool>,
	/// The app hears of JavaScript dialogs and answers them.
	dialogs: Cell<bool>,
	/// The dialog reported last, until the app answers it.
	dialog:  Cell<Dialog>,
	/// The host holds a file chooser for the app's answer.
	chooser: Cell<bool>,
}

/// A page's state.
pub(super) struct Inner {
	/// The host.
	host:     Rc<Host>,
	/// Its block.
	block:    Cell<Block>,
	/// What was asked of the block before it opened, in order: an op's
	/// name, its fields and what hears its answer.
	queued:   RefCell<Vec<(&'static str, Json, Option<Answered>)>>,
	/// The web view it belongs to; `None` while it is ready or parked.
	view:     RefCell<Option<Rc<View>>>,
	/// The profile it keeps its data in; `None`: a store of its own.
	profile:  Option<String>,
	/// Where it is, as its reports said.
	seen:     RefCell<Seen>,
	/// Taken up from parking, showing the address asked for
	/// ([`Page::resumed`]).
	resumed:  Cell<bool>,
	/// Where the menus of its own items go (a Web Inspector's,
	/// [`Inspected::page`]); `None`: nowhere.
	#[cfg(target_os = "macos")]
	menus:    Option<Menus>,
	/// Device px of its frames per CSS px, as its host laid it out.
	scale:    Cell<f64>,
	/// Shown: presented to the app.
	shown:    Cell<bool>,
	/// The window it presents into (an `HWND` as an address), once given.
	#[cfg(windows)]
	window:   Cell<Option<usize>>,
	/// Its view holds the keyboard.
	focused:  Cell<bool>,
	/// Its presentation's buffers and where they show, as the frame
	/// thread shows them.
	#[cfg(target_os = "macos")]
	frames:   Arc<Frames>,
	/// A driven page running without a screen, and any still asked of it.
	#[cfg(target_os = "macos")]
	offstage: offstage::Offstage,
	/// Optional shared-memory arena for low-latency
	/// frames/input/ticks/cursor/audio, one per presentation.
	shm:      RefCell<Option<Arc<shm::ShmArena>>>,
	/// Counts the presentations asked for and stopped: what the host answers
	/// to one that is not the last says nothing of the page any more.
	presents: Cell<u32>,
	/// Whether a navigation committed whose first shm frame has not painted yet.
	#[cfg(target_os = "linux")]
	painting: Cell<bool>,
	/// What driving it keeps.
	#[cfg(feature = "webview-drive")]
	drive:    Drive,
}

/// What shows a menu of a page's own items ([`wire::Event::Menu`]), whose
/// item chosen goes to [`Page::choose`].
#[cfg(target_os = "macos")]
pub type Menus = Box<dyn Fn(Vec<wire::MenuEntry>)>;

/// The host's `wheel` inputs for `step` at `(x, y)` by `(dx, dy)` CSS px:
/// one, or a gesture's two ends ([`second_end`]).
fn wheel(step: WheelStep, x: f64, y: f64, dx: f64, dy: f64, held: Held) -> Vec<Json> {
	match step {
		WheelStep::Gesture => {
			vec![json!({ "type": "wheel", "x": x, "y": y, "dx": dx, "dy": dy, "mods": mods(held) })]
		},
		WheelStep::End => [held, second_end(held)]
			.map(|held| json!({ "type": "wheel", "x": x, "y": y, "stop": true, "mods": mods(held) }))
			.into(),
		WheelStep::Notch => vec![
			json!({ "type": "wheel", "x": x, "y": y, "dx": dx, "dy": dy, "precise": false, "mods": mods(held) }),
		],
	}
}

/// The names of the modifiers `held` holds.
fn mods(held: Held) -> Vec<&'static str> {
	[(held.shift, "shift"), (held.ctrl, "ctrl"), (held.alt, "alt"), (held.meta, "meta")]
		.into_iter()
		.filter_map(|(held, name)| held.then_some(name))
		.collect()
}

/// What a request of a page that is gone answers.
fn gone() -> Fault {
	Fault::failed("the page is gone")
}

/// Logs a refusal of op `name`, whose answer says nothing more than that it
/// took effect. That its block is gone is no news.
fn told(name: &str, answer: &Answer) {
	if let Err(fault) = answer
		&& fault.kind != FaultKind::NotFound
	{
		tracing::debug!(op = name, error = %fault.message, "the web host refused an op");
	}
}

impl Page {
	/// Opens a block of `host` keeping its data in `profile` (`None`: a
	/// store of its own), drawn at `scale` until its host lays it out, as
	/// web view `view`'s page.
	pub(super) fn open(host: &Rc<Host>, profile: Option<&str>, scale: f64, view: View) -> Self {
		Self::take_up(Inner::open(host, profile, scale), view)
	}

	/// Web view `view`'s page in `inner`, a block opened ahead of it
	/// ([`Inner::open`]): it reports to the view, and its frames are on
	/// screen.
	pub(super) fn take_up(inner: Rc<Inner>, view: View) -> Self {
		inner.bind(view);
		inner.show(true);
		Self { inner }
	}

	/// Web view `view`'s page in `inner`, parked ([`Inner::retire`]) and
	/// showing the address the view is to load: presented again as it is,
	/// its history kept, and the view hears where it is ([`Inner::replay`]).
	pub(super) fn resume(inner: Rc<Inner>, view: View) -> Self {
		inner.resumed.set(true);
		inner.tell("muted", json!({ "value": false }));
		// No navigation commits: its first frame presented again is the
		// one the view waits for (Windows: no frame says, see
		// [`Inner::committed`]).
		#[cfg(target_os = "macos")]
		inner.frames.committed(Instant::now());
		#[cfg(target_os = "linux")]
		inner.painting.set(true);
		let page = Self::take_up(inner, view);
		page.inner.replay();
		#[cfg(windows)]
		page.inner.report(WebViewEvent::Painted);
		page
	}

	/// Whether it was a parked page taken up showing the address its web
	/// view was made for ([`Host::page`]): it is there already, and
	/// loading it again would reload it.
	pub fn resumed(&self) -> bool {
		self.inner.resumed.get()
	}

	/// The page of `host`'s block `block`, which is open already: a page's
	/// Web Inspector ([`Page::inspect`]), shown, sized and given input as
	/// any page is. Dropping it closes the inspector.
	#[cfg(target_os = "macos")]
	pub(super) fn adopt(
		host: &Rc<Host>,
		block: u64,
		scale: f64,
		report: Report,
		sink: Sink,
		cursor: impl Fn(Cursor) + 'static,
		menus: impl Fn(Vec<wire::MenuEntry>) + 'static,
	) -> Self {
		let inner = Inner::new(host, None, scale, Some(Box::new(menus)));
		inner.bind(View::new(report, sink, cursor));
		inner.opened(Ok(block));
		inner.tell("focus", json!({ "value": false }));
		inner.show(true);
		Self { inner }
	}

	/// Whether its host opens its Web Inspector ([`Page::inspect`]).
	#[cfg(target_os = "macos")]
	pub fn inspectable(&self) -> bool {
		self.inner.host.inspects()
	}

	/// The item `item` of the menu of the page's own items it asked for
	/// ([`Menus`]) was chosen.
	#[cfg(target_os = "macos")]
	pub fn choose(&self, item: u32) {
		self.inner.tell("menu", json!({ "item": item }));
	}

	/// Opens the page's Web Inspector, whose page is a block of the host's
	/// own; `then` hears it (the one open already, when it is), or why it
	/// did not open.
	#[cfg(target_os = "macos")]
	pub fn inspect(&self, then: impl FnOnce(Result<Inspected, String>) + 'static) {
		let host = Rc::clone(&self.inner.host);
		let opened: Answered = Box::new(move |answer: Answer| {
			then(answer.map_err(|fault| fault.message).and_then(|opened| {
				let block = opened.get("block").and_then(Json::as_u64);
				let block = block.ok_or_else(|| String::from("inspect: the host named no block"))?;
				Ok(Inspected { host, block })
			}));
		});
		self.inner.send("inspect", json!({}), Some(opened));
	}

	/// Whether its host is gone: the page does nothing more, and a page
	/// opened in its place starts another host.
	#[cfg(not(target_os = "linux"))]
	pub fn ended(&self) -> bool {
		self.inner.host.ended()
	}

	/// Loads `url`.
	pub fn load(&self, url: &str) {
		#[cfg(target_os = "macos")]
		self.inner.offstage.invalidate();
		{
			let mut seen = self.inner.seen.borrow_mut();
			url.clone_into(&mut seen.asked);
			seen.failed = false;
		}
		self.inner.tell("goto", json!({ "url": url }));
	}

	/// Moves through history, reloads or stops.
	pub fn go(&self, nav: WebNav) {
		if nav != WebNav::Stop {
			#[cfg(target_os = "macos")]
			self.inner.offstage.invalidate();
			self.inner.seen.borrow_mut().failed = false;
		}
		let go = match nav {
			WebNav::Back => "back",
			WebNav::Forward => "forward",
			WebNav::Reload => "reload",
			WebNav::Stop => "stop",
		};
		self.inner.tell("nav", json!({ "go": go }));
	}

	/// Lays the page out at `width` × `height` CSS px, drawn at `scale`
	/// device px per CSS px (as near as the host draws).
	pub fn resize(&self, width: u32, height: u32, scale: f64) {
		self.inner.host.laid_out(width, height, scale);
		self.inner.lay_out(width, height, scale);
	}

	/// Shows (`true`: it renders, and its frames come) or hides the page.
	pub fn set_visible(&self, visible: bool) {
		#[cfg(target_os = "macos")]
		if self.inner.offstage.defer_visibility(visible) {
			return;
		}
		self.inner.show(visible);
	}

	/// Keep a driven page running offstage without playing its audio.
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	pub fn set_muted(&self, muted: bool) {
		if let Some(shm) = self.inner.active_shm() {
			shm.set_muted(muted);
			return;
		}
		self.inner.tell("muted", json!({ "value": muted }));
	}

	/// Gives the page keyboard focus (`true`) or takes it away.
	pub fn set_focused(&self, focused: bool) {
		if self.inner.focused.replace(focused) != focused {
			if let Some(shm) = self.inner.active_shm() {
				shm.set_focus(focused);
				return;
			}
			self.inner.tell("focus", json!({ "value": focused }));
		}
	}

	/// Feeds `input` to the page; through the shared-memory input ring when
	/// upgraded, else as the host's `input` op.
	pub fn input(&self, input: &Input) {
		self.inner.input(input);
	}

	/// Types `text` where the page edits, as an input method commits it:
	/// no key events.
	#[cfg(target_os = "macos")]
	pub fn commit(&self, text: &str) {
		if let Some(shm) = self.inner.active_shm()
			&& shm.push_text(text)
		{
			return;
		}
		self.inner.play(json!({ "type": "text", "text": text }));
	}

	/// Runs the function body `body` in the page's isolated world and calls
	/// `then` with the string it returns; `None` for another value, or when
	/// the page cannot run it.
	#[cfg(target_os = "macos")]
	pub fn eval_text(&self, body: &str, then: impl FnOnce(Option<String>) + 'static) {
		let heard: Answered = Box::new(move |answer: Answer| {
			let text = answer
				.ok()
				.and_then(|ok| ok.get("value").and_then(Json::as_str).map(str::to_owned));
			then(text);
		});
		let function = format!("() => {{ {body} }}");
		self.inner.send(
			"eval",
			json!({ "function": function, "args": [], "world": "isolated" }),
			Some(heard),
		);
	}

	/// Whether the page's clipboard is the system's: a key that copies or
	/// pastes may go to it as any key does (macOS: its engine runs the
	/// Mac's key bindings, ⌘C included).
	#[cfg(target_os = "macos")]
	pub fn system_clipboard(&self) -> bool {
		self.inner.host.system_clipboard()
	}

	/// The presenter is done with GPU buffer `key` (a buffer of this
	/// page's block): the host may draw into it again.
	#[cfg(target_os = "macos")]
	pub fn release(&self, key: usize) {
		let (block, buffer) = ((key >> 32) as u32, key as u32);
		if self.inner.block() == Some(u64::from(block)) && !mach::released(block, buffer) {
			tracing::debug!("a web page's buffer was not handed back: the host is not listening");
		}
	}

	/// Has the page's web process draw it straight into `window` (an
	/// `HWND` as an address) while it is shown, or (`None`) stops. Always
	/// `true`: a host that cannot is outdated and goes ([`Host::outdated`]).
	#[cfg(windows)]
	pub fn present_into(&self, window: Option<usize>) -> bool {
		let inner = &self.inner;
		if inner.window.replace(window) != window && inner.shown.get() {
			match window {
				Some(_) => inner.present(),
				None => inner.stop(),
			}
		}
		true
	}

	/// Takes a still of the page as it shows, at its own scale, handed to
	/// `then` as PNG bytes (`None` when the host took none: the block went,
	/// or nothing drew in time). Its web process draws into the page's
	/// window itself and hands no frame back to take one from: the host
	/// captures it.
	#[cfg(windows)]
	pub fn still(&self, then: impl FnOnce(Option<Vec<u8>>) + 'static) {
		let captured: Answered = Box::new(move |answer: Answer| {
			let png = answer
				.inspect_err(|fault| {
					tracing::debug!(error = %fault.message, "a web page's still was not taken");
				})
				.ok()
				.and_then(|value| {
					let data = value.get("data")?.as_str()?;
					STANDARD.decode(data).ok()
				});
			then(png);
		});
		let fields = json!({ "format": "png", "scale": self.inner.scale.get() });
		self.inner.send("capture", fields, Some(captured));
	}

	/// Carries out `edit` on the page's selection, `clipboard` (the
	/// system's) standing in for the host's own.
	pub fn edit(&self, edit: Edit, clipboard: impl Clipboard + 'static) {
		let done: Answered = Box::new(move |answer: Answer| {
			if let Err(fault) = answer {
				tracing::debug!(?edit, error = %fault.message, "a web page's edit did nothing");
			}
		});
		self.inner.edit(edit, clipboard, done);
	}

	/// Runs `op` on the page (driven from its first call on) with the
	/// host's own op for it; `None` when the answer follows as
	/// [`WebViewEvent::Answer`]. `clipboard` is the system's, for the Edit
	/// commands.
	#[cfg(feature = "webview-drive")]
	pub fn call(
		&self,
		call: u64,
		op: WebCall,
		clipboard: impl Clipboard + 'static,
	) -> Option<Result<WebAnswer, String>> {
		self.inner.call(call, op, clipboard)
	}
}

/// A page's Web Inspector its host opened ([`Page::inspect`]): a block of
/// the host's, to show as a page ([`Inspected::page`]).
#[cfg(target_os = "macos")]
pub struct Inspected {
	/// The host.
	host:  Rc<Host>,
	/// The inspector's block.
	block: u64,
}

#[cfg(target_os = "macos")]
impl Inspected {
	/// The inspector's page, reporting through `report`, handing its cursor
	/// to `cursor` and its context menus to `menus`; its frames go to
	/// `sink`. Dropping it closes the inspector.
	pub fn page(
		self,
		report: Report,
		sink: Sink,
		cursor: impl Fn(Cursor) + 'static,
		menus: impl Fn(Vec<wire::MenuEntry>) + 'static,
	) -> Page {
		let scale = self.host.clock.map_or(1.0, |clock| clock.scale);
		Page::adopt(&self.host, self.block, scale, report, sink, cursor, menus)
	}
}

impl Drop for Page {
	fn drop(&mut self) {
		self.inner.retire();
	}
}

impl Inner {
	/// The state of a page of `host` keeping its data in `profile` whose
	/// block is not open yet, drawn at `scale` until its host lays it out,
	/// kept among the host's pages; of no web view yet.
	fn new(
		host: &Rc<Host>,
		profile: Option<&str>,
		scale: f64,
		#[cfg(target_os = "macos")] menus: Option<Menus>,
	) -> Rc<Self> {
		let inner = Rc::new(Self {
			host: Rc::clone(host),
			block: Cell::new(Block::Opening),
			queued: RefCell::default(),
			view: RefCell::new(None),
			profile: profile.map(str::to_owned),
			seen: RefCell::default(),
			resumed: Cell::new(false),
			#[cfg(target_os = "macos")]
			menus,
			scale: Cell::new(scale),
			shown: Cell::new(false),
			#[cfg(windows)]
			window: Cell::new(None),
			focused: Cell::new(false),
			#[cfg(target_os = "macos")]
			frames: Arc::default(),
			#[cfg(target_os = "macos")]
			offstage: offstage::Offstage::default(),
			shm: RefCell::new(None),
			presents: Cell::new(0),
			#[cfg(target_os = "linux")]
			painting: Cell::new(false),
			#[cfg(feature = "webview-drive")]
			drive: Drive::default(),
		});
		host.adopt(&inner);
		inner
	}

	/// Opens a block of `host` keeping its data in `profile` (`None`: a
	/// store of its own), drawn at `scale` until its host lays it out: a
	/// page nobody drives, its dialogs answered as the engine would and the
	/// keyboard not its own, of no web view and not shown until one takes
	/// it up ([`Page::take_up`]).
	pub(super) fn open(host: &Rc<Host>, profile: Option<&str>, scale: f64) -> Rc<Self> {
		#[cfg(target_os = "macos")]
		let inner = Self::new(host, profile, scale, None);
		#[cfg(not(target_os = "macos"))]
		let inner = Self::new(host, profile, scale);
		let (this, back) = (Rc::downgrade(&inner), Rc::downgrade(host));
		let scale = scale.clamp(SCALES.0, SCALES.1);
		// Blocks can open ahead of the welcome. Older hosts ignore the
		// optional audio field and keep playing silently.
		#[cfg(any(target_os = "macos", target_os = "linux"))]
		let fields = json!({ "profile": profile, "scale": scale, "audio": "system" });
		#[cfg(windows)]
		let fields = json!({ "profile": profile, "scale": scale });
		let open = wire::op("open", None, fields);
		let opened: Answered = Box::new(move |answer: Answer| {
			let block = answer.and_then(|opened| {
				let block = opened.get("block").and_then(Json::as_u64);
				block.ok_or_else(|| Fault::failed("open: the host named no block"))
			});
			match this
				.upgrade()
				.filter(|inner| inner.block.get() == Block::Opening)
			{
				Some(inner) => inner.opened(block),
				// Closed meanwhile: the block has no page.
				None => {
					if let (Ok(block), Some(host)) = (block, back.upgrade()) {
						host.request(wire::op("close", Some(block), json!({})), None);
					}
				},
			}
		});
		host.request(open, Some(opened));
		inner.tell("dialogs", json!({ "policy": "dismiss" }));
		inner.tell("focus", json!({ "value": false }));
		inner
	}

	/// The page now belongs to web view `view`.
	fn bind(&self, view: View) {
		#[cfg(target_os = "macos")]
		self.frames.bind(Some(Arc::clone(&view.sink.screen)));
		self.view.replace(Some(Rc::new(view)));
	}

	/// The page belongs to no web view any more.
	fn unbind(&self) {
		#[cfg(target_os = "macos")]
		self.frames.bind(None);
		self.view.take();
	}

	/// The web view it belongs to, while it has one.
	fn view(&self) -> Option<Rc<View>> {
		self.view.borrow().clone()
	}

	/// Reports `event` to the page's web view, while it has one.
	fn report(&self, event: WebViewEvent) {
		if let Some(view) = self.view() {
			(view.report)(event);
		}
	}

	/// Whether it keeps its data in `profile` and shows `url`, or was last
	/// asked to load it.
	pub(super) fn shows(&self, profile: &str, url: &str) -> bool {
		let seen = self.seen.borrow();
		self.profile.as_deref() == Some(profile) && (seen.url == url || seen.asked == url)
	}

	/// Whether it keeps its data in `profile`.
	pub(super) fn keeps(&self, profile: &str) -> bool {
		self.profile.as_deref() == Some(profile)
	}

	/// Whether its block closed, never opened, or went with its host.
	pub(super) fn closed(&self) -> bool {
		self.block.get() == Block::Closed
	}

	/// The active shared-memory arena for this page, if connected and alive.
	fn active_shm(&self) -> Option<Arc<shm::ShmArena>> {
		self
			.shm
			.borrow()
			.as_ref()
			.filter(|shm| shm.alive())
			.cloned()
	}

	/// Closes this page's shared-memory arena, if any, and returns it.
	fn close_shm(&self) -> Option<Arc<shm::ShmArena>> {
		let shm = self.shm.borrow_mut().take()?;
		shm.close();
		Some(shm)
	}

	/// Closes this page's shared-memory arena, if any, while the page goes
	/// on. The host ignores what it had not read of the arena by then, so
	/// the state last set through it goes again as ops.
	fn detach_shm(&self) {
		let Some(shm) = self.close_shm() else {
			return;
		};
		let staged = shm.staged();
		if let Some((width, height, scale)) = staged.viewport {
			self.tell("viewport", json!({ "width": width, "height": height, "scale": scale }));
		}
		if let Some(focused) = staged.focused {
			self.tell("focus", json!({ "value": focused }));
		}
		if let Some(muted) = staged.muted {
			self.tell("muted", json!({ "value": muted }));
		}
	}

	/// The presentation asked for last is over: its arena goes, and so does
	/// what the host has yet to say of it.
	fn leave(&self) {
		self.presents.set(self.presents.get().wrapping_add(1));
		self.detach_shm();
	}

	/// The current arena's id.
	#[cfg(all(test, target_os = "macos"))]
	pub(super) fn arena(&self) -> Option<u64> {
		self.shm.borrow().as_ref().map(|shm| shm.id())
	}

	/// Lays the page out at `width` × `height` CSS px, drawn at `scale`
	/// device px per CSS px (as near as the host draws).
	pub(super) fn lay_out(&self, width: u32, height: u32, scale: f64) {
		#[cfg(target_os = "macos")]
		self.offstage.invalidate();
		let scale = if scale > 0.0 { scale } else { 1.0 };
		self.scale.set(scale);
		let scale = scale.clamp(SCALES.0, SCALES.1);
		if let Some(shm) = self.active_shm() {
			shm.set_viewport(width, height, scale);
			return;
		}
		self.tell("viewport", json!({ "width": width, "height": height, "scale": scale }));
	}

	/// Whether the page may wait parked for another web view once its own
	/// went: an open block of a persistent profile (a private store's data
	/// goes with its page) showing a web address it did not fail to load,
	/// neither driven nor a Web Inspector's, its host running.
	fn parkable(&self) -> bool {
		#[cfg(target_os = "macos")]
		if self.menus.is_some() {
			return false;
		}
		#[cfg(feature = "webview-drive")]
		if self.drive.driven.get() {
			return false;
		}
		let seen = self.seen.borrow();
		self.profile.is_some()
			&& self.block().is_some()
			&& !self.host.ended()
			&& !seen.failed
			&& (seen.url.starts_with("https://") || seen.url.starts_with("http://"))
	}

	/// Its page was dropped: the block waits parked with its host, hidden,
	/// not presented and of no web view ([`Host::park`]), when it may
	/// ([`parkable`](Self::parkable)), else closes.
	fn retire(self: &Rc<Self>) {
		#[cfg(target_os = "macos")]
		self.offstage.reset();
		if !self.parkable() {
			self.close();
			return;
		}
		self.show(false);
		if self.focused.replace(false) {
			self.tell("focus", json!({ "value": false }));
		}
		// The window goes with the web view.
		#[cfg(windows)]
		self.window.set(None);
		self.unbind();
		tracing::debug!(block = self.block(), "web page parked");
		self.silence();
		self.host.park(Rc::clone(self));
	}

	/// Silences the page as it parks: its user closed it. Its main frame's
	/// media pause, and every frame's audio is muted until a web view takes
	/// it up ([`Page::resume`]); a host that cannot mute it has it close
	/// ([`Host::evict`]).
	fn silence(self: &Rc<Self>) {
		self.tell("eval", json!({ "function": PAUSE_MEDIA, "args": [], "world": "isolated" }));
		let this = Rc::downgrade(self);
		let muted: Answered = Box::new(move |answer: Answer| {
			if let (Err(fault), Some(inner)) = (answer, this.upgrade()) {
				tracing::debug!(error = %fault.message, "a parked web page cannot be muted");
				inner.host.evict(&inner);
			}
		});
		self.send("muted", json!({ "value": true }), Some(muted));
	}

	/// Reports to the page's web view where the page is: the address,
	/// title, history and progress its host says it shows, as a web view
	/// that loaded it would have heard (once taken up from parking).
	fn replay(self: &Rc<Self>) {
		let this = Rc::downgrade(self);
		let stated: Answered = Box::new(move |answer: Answer| {
			let (Ok(state), Some(inner)) = (answer, this.upgrade()) else {
				return;
			};
			let text = |key: &str| {
				let text = state.get(key).and_then(Json::as_str);
				text.unwrap_or_default().to_owned()
			};
			let flag = |key: &str| state.get(key).and_then(Json::as_bool).unwrap_or(false);
			let progress = if flag("loading") {
				state.get("progress").and_then(Json::as_f64).unwrap_or(0.0)
			} else {
				1.0
			};
			let events = [
				WebViewEvent::Url(text("url")),
				WebViewEvent::Title(text("title")),
				WebViewEvent::History { back: flag("back"), forward: flag("forward") },
				WebViewEvent::Progress(progress),
			];
			for event in events {
				// A report may have closed the page.
				if inner.block().is_none() {
					return;
				}
				inner.report(event);
			}
		});
		self.send("state", json!({}), Some(stated));
	}

	/// Notes where `event` says the page is.
	fn note(&self, event: &WebViewEvent) {
		#[cfg(target_os = "macos")]
		match event {
			WebViewEvent::Url(_) => self.offstage.invalidate(),
			WebViewEvent::Gone(_) | WebViewEvent::Failed(_) => self.drop_still(),
			_ => {},
		}
		match event {
			WebViewEvent::Url(url) if !url.is_empty() => {
				let mut seen = self.seen.borrow_mut();
				url.clone_into(&mut seen.url);
				seen.failed = false;
			},
			WebViewEvent::Failed(_) | WebViewEvent::Gone(_) => self.seen.borrow_mut().failed = true,
			_ => {},
		}
	}

	/// The block's id, while it is open.
	pub(super) const fn block(&self) -> Option<u64> {
		match self.block.get() {
			Block::Open(block) => Some(block),
			Block::Opening | Block::Closed => None,
		}
	}

	/// Asks the block for op `name` with `fields`, once it is open; `then`
	/// hears the answer.
	fn send(&self, name: &'static str, fields: Json, then: Option<Answered>) {
		match self.block.get() {
			Block::Open(block) => self.host.request(wire::op(name, Some(block), fields), then),
			Block::Opening => self.queued.borrow_mut().push((name, fields, then)),
			Block::Closed => {
				if let Some(then) = then {
					self.host.refuse(then, gone());
				}
			},
		}
	}

	/// Asks the block for op `name` with `fields`, whose answer says
	/// nothing more than that it took effect.
	fn tell(&self, name: &'static str, fields: Json) {
		self.send(name, fields, Some(Box::new(move |answer: Answer| told(name, &answer))));
	}

	/// The host answered the page's `open`.
	fn opened(self: &Rc<Self>, block: Result<u64, Fault>) {
		let queued = self.queued.take();
		match block {
			Ok(block) => {
				tracing::debug!(block, "web page opened in the host");
				self.block.set(Block::Open(block));
				// Before it is presented: the frame thread finds its frames.
				#[cfg(target_os = "macos")]
				self
					.host
					.frames()
					.lock()
					.insert(block as u32, Arc::clone(&self.frames));
				for (name, fields, then) in queued {
					self.host.request(wire::op(name, Some(block), fields), then);
				}
				if self.shown.get() {
					self.present();
				}
				self.poll(0);
			},
			Err(fault) => {
				tracing::warn!(error = %fault.message, "the web host opened no page");
				self.block.set(Block::Closed);
				for then in queued.into_iter().filter_map(|(.., then)| then) {
					then(Err(fault.clone()));
				}
				self.report(WebViewEvent::Failed(fault.message));
			},
		}
	}

	/// Waits for the block's events after number `after`, reports them and
	/// waits again, until the block closes.
	fn poll(self: &Rc<Self>, after: u64) {
		let this = Rc::downgrade(self);
		let heard: Answered = Box::new(move |answer: Answer| {
			let Some(inner) = this.upgrade() else {
				return;
			};
			let answer = match answer {
				Ok(answer) => answer,
				Err(fault) => {
					if fault.kind != FaultKind::NotFound && inner.block().is_some() {
						tracing::warn!(error = %fault.message, "a web page reports no more");
					}
					return;
				},
			};
			if answer.get("dropped").and_then(Json::as_u64).unwrap_or(0) > 0 {
				tracing::warn!("a web page's reports were dropped: the app fell behind");
			}
			let events = answer.get("events").and_then(Json::as_array);
			for event in events.into_iter().flatten().filter_map(wire::event) {
				// A report may have closed the page.
				if inner.block().is_none() {
					return;
				}
				inner.event(event);
			}
			if inner.block().is_some() {
				inner.poll(answer.get("next").and_then(Json::as_u64).unwrap_or(after));
			}
		});
		self.send("events", json!({ "after": after, "wait": true }), Some(heard));
	}

	/// Reports `event` of the block.
	fn event(&self, event: Event) {
		match event {
			Event::View(event) => {
				self.note(&event);
				self.report(event);
			},
			Event::Committed(url) => self.committed(url),
			Event::Cursor(name) => {
				if let Some(view) = self.view() {
					(view.cursor)(super::cursor(&name));
				}
			},
			#[cfg(target_os = "macos")]
			Event::Menu(entries) => {
				if let Some(menus) = &self.menus {
					menus(entries);
				}
			},
			// Only a Web Inspector's page brings items of its own: Windows
			// and Linux open none.
			#[cfg(not(target_os = "macos"))]
			Event::Menu(_) => {},
			#[cfg(feature = "webview-drive")]
			Event::Page(event) => {
				if self.drive.driven.get() {
					self.report(WebViewEvent::Page(event));
				}
			},
			#[cfg(feature = "webview-drive")]
			Event::Dialog { event, held } => {
				if self.drive.driven.get() && self.drive.dialogs.get() {
					self
						.drive
						.dialog
						.set(if held { Dialog::Held } else { Dialog::Answered });
					self.report(WebViewEvent::Page(event));
				}
			},
			#[cfg(feature = "webview-drive")]
			Event::Chooser(event) => {
				self.drive.chooser.set(true);
				if self.drive.driven.get() {
					self.report(WebViewEvent::Page(event));
				}
			},
		}
	}

	/// A navigation of the page's main frame committed, to `url`: the view
	/// hears when its first frame is on screen
	/// ([`WebViewEvent::Painted`]), which macOS's frame thread says
	/// ([`Frames::painted`]). Windows' web processes present into the
	/// page's window themselves, saying nothing of their frames: the view
	/// hears it at the commit. The initial `about:blank` paints nothing.
	fn committed(&self, url: String) {
		#[cfg(target_os = "macos")]
		self.offstage.invalidate();
		if url != "about:blank" {
			#[cfg(target_os = "macos")]
			self.frames.committed(Instant::now());
			#[cfg(target_os = "linux")]
			self.painting.set(true);
			#[cfg(windows)]
			self.report(WebViewEvent::Painted);
		}
		#[cfg(feature = "webview-drive")]
		if self.drive.driven.get() {
			self.report(WebViewEvent::Page(crate::WebPageEvent::Committed(url)));
		}
		#[cfg(not(feature = "webview-drive"))]
		drop(url);
	}

	/// Presents the page to the app (`true`) or stops.
	fn show(self: &Rc<Self>, shown: bool) {
		if self.shown.replace(shown) == shown {
			return;
		}
		self.host.showing(shown);
		#[cfg(target_os = "macos")]
		self.frames.set_shown(shown);
		if shown {
			self.present();
		} else {
			self.stop();
		}
	}

	/// Has the host stop presenting the page.
	#[cfg(not(target_os = "macos"))]
	fn stop(&self) {
		self.leave();
		self.tell("present", json!({ "to": null }));
	}

	/// Has the host stop presenting the page, and lets go of the
	/// presentation's buffers. Its last frames are still on their way: the
	/// page is presented again only once it ended ([`ended`](Self::ended)).
	#[cfg(target_os = "macos")]
	fn stop(self: &Rc<Self>) {
		let Some(stop) = self.frames.stop() else {
			return;
		};
		tracing::debug!(block = self.block(), stop, "web page no longer presented");
		self.leave();
		self.forget();
		let this = Rc::downgrade(self);
		let stopped: Answered = Box::new(move |answer: Answer| {
			told("present", &answer);
			if let Some(inner) = this.upgrade() {
				inner.stopped(stop);
			}
		});
		self.send("present", json!({ "to": null }), Some(stopped));
	}

	/// The host answered stop `stop`. It says `bye` before it answers, but
	/// none for a presentation that never started or whose channel it lost.
	/// Either way all it sent of that presentation is in the channel by now:
	/// a fence behind it ends the presentation if no `bye` does.
	#[cfg(target_os = "macos")]
	fn stopped(self: &Rc<Self>, stop: u32) {
		let Some(block) = self.block() else {
			return;
		};
		// A host that is gone takes its pages with it.
		if self.host.ended() || !self.frames.ending(stop) {
			return;
		}
		if !self.host.fence(block as u32, stop) && self.frames.end(stop) {
			tracing::warn!(block, "the web host's frame channel takes no fence");
			self.ended();
		}
	}

	/// The presentation the host was told to end did, and nothing of it is
	/// still to arrive: a page shown again meanwhile is presented now.
	#[cfg(target_os = "macos")]
	pub(super) fn ended(self: &Rc<Self>) {
		tracing::debug!(
			block = self.block(),
			again = self.shown.get(),
			"a web page's presentation ended"
		);
		if self.shown.get() {
			self.present();
		}
	}

	/// Asks the host to present the page: using zero-copy GPU textures where
	/// supported (macOS Mach `IOSurface`, Windows HWND, once the page has a
	/// window), upgraded optionally with the shared-memory arena (`"shm"`)
	/// when the host advertises it, or pure shared-memory presentation on
	/// Linux (and when `STENCIL_WEBKIT_SHM=only`). A host that cannot present
	/// that way (it answers `unsupported`) is outdated; any other refusal
	/// fails the page. macOS: waits for the presentation before to end.
	///
	/// Every presentation has an arena of its own, so nothing left of the
	/// one before can pass for its frames ([`shm_event`](Self::shm_event)).
	fn present(self: &Rc<Self>) {
		// If the block has not opened yet, defer creating OS shm objects until
		// `opened()` fires, when `self.host.has_shm()` is already settled from
		// `welcome`.
		let Some(block) = self.block() else {
			return;
		};
		#[cfg(target_os = "macos")]
		if !self.frames.start() {
			return;
		}
		#[cfg(target_os = "macos")]
		tracing::debug!(block, "web page presented");
		self.leave();
		let nth = self.presents.get();

		#[cfg(target_os = "macos")]
		let shm_only =
			std::env::var_os("STENCIL_WEBKIT_SHM").is_some_and(|v| v == "only" || v == "1");
		#[cfg(target_os = "macos")]
		let mut to = if shm_only && self.host.has_shm() {
			json!({})
		} else {
			self.host.target()
		};
		#[cfg(windows)]
		let Some(mut to) = self.window.get().map(|window| json!({ "hwnd": window })) else {
			return;
		};
		#[cfg(target_os = "linux")]
		let mut to = json!({});

		if self.host.has_shm() {
			#[cfg(target_os = "macos")]
			let flags = if shm_only {
				shm::FLAG_FRAMEBUFFER | shm::FLAG_PIXEL_RGBA8 | shm::FLAG_INPUT | shm::FLAG_AUDIO
			} else {
				shm::FLAG_INPUT | shm::FLAG_AUDIO
			};
			#[cfg(windows)]
			let flags = shm::FLAG_INPUT | shm::FLAG_AUDIO;
			#[cfg(target_os = "linux")]
			let flags = shm::FLAG_FRAMEBUFFER | shm::FLAG_INPUT | shm::FLAG_AUDIO;

			let (heard, wake) = self.host.shm_waker();
			match shm::ShmArena::create(block, flags, self.host.target_fps(), heard, wake) {
				Ok(arena) => {
					to["shm"] = arena.spec();
					self.shm.replace(Some(arena));
				},
				Err(why) => {
					tracing::warn!(block, error = %why, "cannot create shared-memory arena");
					#[cfg(target_os = "linux")]
					{
						self.report(WebViewEvent::Failed(why));
						return;
					}
					#[cfg(target_os = "macos")]
					if shm_only {
						to = self.host.target();
					}
				},
			}
		} else {
			#[cfg(target_os = "linux")]
			{
				self
					.host
					.outdated("This ABHost lacks shared-memory presentation (`shm`)");
				return;
			}
		}

		let this = Rc::downgrade(self);
		let presented: Answered = Box::new(move |answer: Answer| {
			let (Err(fault), Some(inner)) = (answer, this.upgrade()) else {
				return;
			};
			// The host refuses a presentation whose arena closed before it got
			// to it: no news once the page left it.
			if inner.presents.get() != nth {
				return;
			}
			inner.detach_shm();
			if !inner.shown.get() || inner.block.get() == Block::Closed {
				return;
			}
			if fault.kind == FaultKind::Unsupported {
				inner.host.outdated(&fault.message);
				return;
			}
			tracing::error!(error = %fault.message, "a web page cannot be presented");
			inner.report(WebViewEvent::Failed(fault.message));
		});
		self.send("present", json!({ "to": to }), Some(presented));
	}

	/// Handles an update the consumer thread of arena `arena` delivered. One
	/// of an arena the page left is dropped: it was still queued here as its
	/// presentation ended.
	pub(super) fn shm_event(&self, arena: u64, event: shm::ShmEvent) {
		if self
			.shm
			.borrow()
			.as_ref()
			.is_none_or(|shm| shm.id() != arena)
		{
			return;
		}
		match event {
			shm::ShmEvent::Frame(frame) => {
				#[cfg(any(target_os = "macos", target_os = "linux"))]
				{
					// The screen of a page going offstage is retired already. A
					// frame missed here leaves no gap: the next presentation's
					// arena starts with a whole one.
					#[cfg(target_os = "macos")]
					if self.offstage.active() {
						return;
					}
					let Some(view) = self.view().filter(|_| self.shown.get()) else {
						return;
					};
					#[cfg(target_os = "macos")]
					let shows = !view.sink.screen.grabbing();
					match frame {
						shm::ShmFrame::Full { width, height, stride, rgba, data } => {
							let format = if rgba {
								Format::Rgba8888
							} else {
								Format::Argb8888
							};
							(view.sink.frame)(Frame::Shm(Shm {
								width,
								height,
								stride,
								format,
								data: &data,
							}));
						},
						shm::ShmFrame::Patch(patch) => {
							(view.sink.frame)(Frame::Patch(patch));
						},
					}
					#[cfg(target_os = "macos")]
					if shows
						&& let Some(block) = self.block()
						&& self.frames.painted(block as u32, Instant::now())
					{
						self.painted();
					}
					#[cfg(target_os = "linux")]
					if self.painting.replace(false) {
						self.report(WebViewEvent::Painted);
					}
				}
				#[cfg(windows)]
				drop(frame);
			},
			shm::ShmEvent::Cursor(name) => {
				if let Some(view) = self.view() {
					(view.cursor)(super::cursor(&name));
				}
			},
			shm::ShmEvent::Closed => {
				self.detach_shm();
			},
		}
	}

	/// A frame of the page, in buffer `buffer`, that arrived at `at` and
	/// that the frame thread left to the main thread
	/// ([`Left::Frame`](super::frames::Left::Frame)): it goes to the sink,
	/// which hands the buffer back once it shows another. A frame of a
	/// page no longer shown goes back at once. If its binding ended, the
	/// host already has it back: never release a newer use of that id.
	#[cfg(target_os = "macos")]
	pub(super) fn frame(&self, buffer: u32, at: Instant) {
		let Some(block) = self.block() else {
			return;
		};
		let Some((surface, width, height)) = self.frames.buffer(buffer, at) else {
			return;
		};
		let Some(view) = self
			.view()
			.filter(|_| self.shown.get() && !self.offstage.active())
		else {
			// Blocks are numbered in 32 bits on the frame channel.
			mach::released(block as u32, buffer);
			return;
		};
		let shows = !view.sink.screen.grabbing();
		(view.sink.frame)(Frame::IoSurface(IoSurface {
			key: key(block, buffer),
			width,
			height,
			surface: CFRetained::as_ptr(&surface.0).as_ptr().cast(),
		}));
		if shows && self.frames.painted(block as u32, at) {
			self.painted();
		}
	}

	/// The first frame of the page's last committed navigation is on
	/// screen.
	#[cfg(target_os = "macos")]
	pub(super) fn painted(&self) {
		self.report(WebViewEvent::Painted);
	}

	/// The page's presentation ended: its buffers are gone.
	#[cfg(target_os = "macos")]
	pub(super) fn forget(&self) {
		if let Some(block) = self.block() {
			self.frames.forget(block);
		}
	}

	/// The host is gone: the page reports `why` and does nothing more.
	pub(super) fn lost(&self, why: &str) {
		self.close_shm();
		#[cfg(target_os = "macos")]
		self.drop_still();
		#[cfg(target_os = "macos")]
		self.forget();
		let block = self.block.replace(Block::Closed);
		#[cfg(target_os = "macos")]
		if let Block::Open(block) = block {
			self.host.frames().lock().remove(&(block as u32));
		}
		if block == Block::Closed {
			return;
		}
		self.shown.set(false);
		for then in self.queued.take().into_iter().filter_map(|(.., then)| then) {
			then(Err(Fault::failed(why)));
		}
		self.report(WebViewEvent::Failed(why.to_owned()));
	}

	/// Closes the block with its page.
	pub(super) fn close(&self) {
		self.close_shm();
		let block = self.block.replace(Block::Closed);
		if self.shown.replace(false) {
			self.host.showing(false);
		}
		// Nobody is left to hear what was asked of it.
		self.queued.take();
		if let Block::Open(block) = block {
			#[cfg(target_os = "macos")]
			{
				self.host.frames().lock().remove(&(block as u32));
				self.frames.forget(block);
			}
			tracing::debug!(block, "web page closed in the host");
			self
				.host
				.request(wire::op("close", Some(block), json!({})), None);
		}
	}

	/// Feeds `input` to the page: through the lock-free shared-memory ring
	/// when upgraded, else as JSON `input` ops over standard input.
	fn input(&self, input: &Input) {
		let scale = self.scale.get();
		if let Some(shm) = self.active_shm()
			&& shm.push_input(input, scale)
		{
			return;
		}
		match input {
			Input::Motion { x, y, held, .. } => self.play(json!({
				"type": "mouse", "action": "move", "x": x / scale, "y": y / scale,
				"mods": mods(*held),
			})),
			Input::Button { x, y, button, pressed, clicks, held, .. } => {
				let button = match button {
					PointerButton::Primary => "left",
					PointerButton::Secondary => "right",
					PointerButton::Auxiliary => "middle",
					PointerButton::Back | PointerButton::Forward => {
						tracing::debug!("a mouse button the web host has no name for");
						return;
					},
				};
				self.play(json!({
					"type": "mouse", "action": if *pressed { "down" } else { "up" },
					"x": x / scale, "y": y / scale, "button": button, "clicks": clicks,
					"mods": mods(*held),
				}));
			},
			// The host's pointer cannot leave its view: it goes where no
			// element is.
			Input::Leave => self.play(json!({ "type": "mouse", "action": "move", "x": -1, "y": -1 })),
			Input::Scroll { x, y, dx, dy, held, step } => {
				self.play_all(wheel(*step, x / scale, y / scale, dx / scale, dy / scale, *held));
			},
			Input::Key { code, sym, pressed, text, held } => {
				// More than a character is no key's: it is typed as an input
				// method commits it.
				if let Some(text) = text.as_deref().filter(|text| text.chars().nth(1).is_some()) {
					if *pressed {
						self.play(json!({ "type": "text", "text": text }));
					}
					return;
				}
				let Some(key) = keys::dom_key(*sym) else {
					tracing::debug!(sym, "a key the web host has no name for");
					return;
				};
				let mut step = json!({
					"type": "key", "action": if *pressed { "down" } else { "up" }, "key": key,
					"mods": mods(*held),
				});
				let code = keycodes::from_evdev(*code);
				if code != Code::Unidentified {
					step["code"] = json!(code.name());
				}
				self.play(step);
			},
			// The host's pages take no touches.
			Input::Touch { .. } => {},
		}
	}

	/// Plays the user's `step`: the host sends it to the page as it comes
	/// (`live`), behind the steps before it.
	fn play(&self, step: Json) {
		self.play_all(vec![step]);
	}

	/// Plays the user's `steps` as [`play`](Self::play) does one, with
	/// nothing between them.
	fn play_all(&self, steps: Vec<Json>) {
		self.tell("input", json!({ "events": steps, "live": true }));
	}

	/// Reads the host's own clipboard (`None`) or puts `text` on it.
	fn clipboard(&self, text: Option<&str>, then: impl FnOnce(Answer) + 'static) {
		let fields = text.map_or_else(|| json!({}), |text| json!({ "text": text }));
		self
			.host
			.request(wire::op("clipboard", None, fields), Some(Box::new(then)));
	}

	/// Carries out `edit`. A host whose clipboard is not the system's has
	/// the system's (`clipboard`) stand in for its own: a paste puts its
	/// text there first; a copy or a cut empties the host's, then carries
	/// what the page put there to the system's (nothing, with nothing
	/// selected). `then` hears how the last step went.
	fn edit(self: &Rc<Self>, edit: Edit, clipboard: impl Clipboard + 'static, then: Answered) {
		let action = json!({ "action": edit.action() });
		if self.host.system_clipboard() {
			self.send("edit", action, Some(then));
			return;
		}
		let this = Rc::downgrade(self);
		match edit {
			Edit::Paste => {
				let text = clipboard.read().text.unwrap_or_default();
				self.clipboard(Some(&text), move |staged: Answer| match (staged, this.upgrade()) {
					(Ok(_), Some(inner)) => inner.send("edit", action, Some(then)),
					(Ok(_), None) => then(Err(gone())),
					(Err(fault), _) => then(Err(fault)),
				});
			},
			Edit::Copy | Edit::Cut => {
				let carried = move |read: Answer| {
					if let Ok(read) = &read
						&& let Some(text) = read.get("text").and_then(Json::as_str)
						&& !text.is_empty()
					{
						let text = Some(text.to_owned());
						clipboard.write(&ClipboardData { text, ..ClipboardData::default() });
					}
					then(read);
				};
				let back = this.clone();
				let edited: Answered = Box::new(move |edited: Answer| match (edited, back.upgrade()) {
					(Ok(_), Some(inner)) => inner.clipboard(None, carried),
					(Ok(_), None) => carried(Err(gone())),
					(Err(fault), _) => carried(Err(fault)),
				});
				self.clipboard(Some(""), move |emptied: Answer| match (emptied, this.upgrade()) {
					(Ok(_), Some(inner)) => inner.send("edit", action, Some(edited)),
					(Ok(_), None) => edited(Err(gone())),
					(Err(fault), _) => edited(Err(fault)),
				});
			},
			_ => self.send("edit", action, Some(then)),
		}
	}
}

#[cfg(feature = "webview-drive")]
impl Inner {
	/// Answers call `call`.
	fn answer(&self, call: u64, result: Result<WebAnswer, String>) {
		tracing::debug!(call, ok = result.is_ok(), "web call answered");
		self.report(WebViewEvent::Answer { call, result });
	}

	/// What turns the host's answer to an op into call `call`'s answer,
	/// then runs `after`.
	fn answering(
		self: &Rc<Self>,
		call: u64,
		answers: Answers,
		after: impl FnOnce(&Self) + 'static,
	) -> Answered {
		let this = Rc::downgrade(self);
		Box::new(move |answer: Answer| {
			let Some(inner) = this.upgrade() else {
				return;
			};
			after(inner.as_ref());
			let result = answer
				.map_err(|fault| fault.message)
				.and_then(|value| calls::answer(answers, &value));
			inner.answer(call, result);
		})
	}

	/// Runs `op` as call `call`.
	fn call(
		self: &Rc<Self>,
		call: u64,
		op: WebCall,
		clipboard: impl Clipboard + 'static,
	) -> Option<Result<WebAnswer, String>> {
		let _span = tracing::debug_span!("web_call", call).entered();
		// Said here, not reported: the caller may still hold the page.
		if self.block.get() == Block::Closed {
			return Some(Err(stencil_i18n::tr!("web_error.page_gone").into_owned()));
		}
		self.drive.driven.set(true);
		let mut typing = false;
		match &op {
			WebCall::Edit(edit) => {
				let then = self.answering(call, Answers::Done, |_| {});
				self.edit(Edit::from(*edit), clipboard, then);
				return None;
			},
			WebCall::Dialogs(report) => {
				self.drive.dialogs.set(*report);
				// The dialog the host still holds gets the engine's answer.
				if !report && self.drive.dialog.take() == Dialog::Held {
					self.tell("dialog", json!({ "accept": false }));
				}
			},
			WebCall::Dialog { .. } => match self.drive.dialog.take() {
				Dialog::None => {
					return Some(Err(stencil_i18n::tr!("web_error.no_open_dialog").into_owned()));
				},
				Dialog::Answered => return Some(Ok(WebAnswer::Done)),
				Dialog::Held => {},
			},
			WebCall::Files(_) => {
				if !self.drive.chooser.replace(false) {
					return Some(Err(stencil_i18n::tr!("web_error.no_file_chooser").into_owned()));
				}
			},
			// Keys reach only a page that holds the keyboard: one that does
			// not holds it while they play.
			WebCall::Input(steps) => typing = calls::types(steps) && !self.focused.get(),
			_ => {},
		}
		let (name, fields, answers) = match calls::op(op) {
			Ok(op) => op,
			Err(why) => return Some(Err(why)),
		};
		if typing {
			self.tell("focus", json!({ "value": true }));
		}
		let then = self.answering(call, answers, move |inner| {
			if typing && !inner.focused.get() {
				inner.tell("focus", json!({ "value": false }));
			}
		});
		self.send(name, fields, Some(then));
		None
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{Held, WheelStep, wheel};

	#[test]
	fn wheel_steps_follow_the_host_contract() {
		let shift = Held { shift: true, ..Held::default() };
		assert_eq!(wheel(WheelStep::Gesture, 1.0, 2.0, 3.0, -4.0, shift), [
			json!({ "type": "wheel", "x": 1.0, "y": 2.0, "dx": 3.0, "dy": -4.0, "mods": ["shift"] })
		]);
		// Two ends the engine cannot merge.
		assert_eq!(wheel(WheelStep::End, 1.0, 2.0, 3.0, -4.0, shift), [
			json!({ "type": "wheel", "x": 1.0, "y": 2.0, "stop": true, "mods": ["shift"] }),
			json!({ "type": "wheel", "x": 1.0, "y": 2.0, "stop": true, "mods": ["shift", "alt"] }),
		]);
		assert_eq!(wheel(WheelStep::Notch, 1.0, 2.0, 0.0, 40.0, Held::default()), [
			json!({ "type": "wheel", "x": 1.0, "y": 2.0, "dx": 0.0, "dy": 40.0, "precise": false, "mods": [] })
		]);
	}
}
