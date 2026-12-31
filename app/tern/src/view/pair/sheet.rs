//! The Connect from mobile sheet (`#pairdlg`, `styles/pair.css`): this
//! machine's pairing code as a QR code the phone's camera scans.
//!
//! Opening it checks off the UI thread that this user's own remote service
//! runs ([`pair::remote_access_on`]); if not, the sheet explains and offers
//! one button that installs and starts it, as `tern remote install --user`
//! would ([`pair::allow_connections`]). One that runs a build an update
//! replaced since it started restarts as the installed build
//! ([`pair::restart_replaced_service`]). Then it mints an offer and shows
//! its link ([`Link`]) as a QR code: dark modules on a white card with a
//! quiet zone in both themes (phones read no inverted codes), drawn by a
//! painter on whole device pixels. Under it the host's name and a
//! countdown to the code's expiry (and, with the relay setting off, where
//! the phone has to be); New code replaces it (the old one is
//! withdrawn), Close or Esc withdraws it. Every second while it shows, the
//! sheet looks at the offers file: once the phone used the code, the sheet
//! turns into "Connected" with a check and closes a beat later.
//!
//! Headless windows never touch the service or the files: their code is a
//! fixed one (a fixed host key, secret and expiry, the countdown counted in
//! the harness's time), so its screenshot is stable.

use std::{path::PathBuf, sync::Arc};

use flume::Receiver;
use stencil_encoding::base64::{Engine as _, URL_SAFE_NO_PAD};
use stencil_harness::{CommandError, Settle};
use stencil_kit::{Dialog, DialogHandle, DialogSize, Kbd};
use stencil_ui::{Key, NodeId, PaintCx, Painted, color::Rgba, gfx, ui};
use stencil_window::grammar::Grammar;
use tern_icons::Icon;

use super::super::{Tern, defer, hosts, palette, services::Capability};
use crate::daemon::remote::pair::{self, LIFETIME, Link, SECRET_LEN};

const PAIR: stencil_ui::Sheet = stencil_ui::sheet!("../../../styles/pair.css");

/// How often the countdown and the offers file are looked at (ms).
const TICK_MS: f64 = 1000.0;
/// How long "Connected" shows before the sheet closes (ms).
const DONE_MS: f64 = 1600.0;
/// The Unix time headless windows count their fixed code's expiry from.
const HEADLESS_NOW: i64 = 1_791_000_000;

/// The sheet's state.
#[derive(Default)]
pub struct Sheet {
	/// What it shows.
	phase:  Phase,
	/// The code shown (or last shown).
	code:   Option<Code>,
	/// The worker preparing a code, while one runs.
	job:    Option<Receiver<Prepared>>,
	/// Ticks since the code showed (a headless window's clock).
	ticks:  i64,
	/// The mounted dialog, while open.
	dialog: Option<DialogHandle>,
}

/// What the sheet shows.
#[derive(Debug, Default, PartialEq, Eq)]
enum Phase {
	/// Checking the service and minting a code.
	#[default]
	Preparing,
	/// Remote access is off, with the reason if enabling it failed.
	Off(Option<String>),
	/// Turning remote access on.
	Allowing,
	/// The code, waiting to be scanned.
	Showing,
	/// The code's time ran out.
	Expired,
	/// The phone used the code. Keep only the displayed host name.
	Paired(String),
	/// Something failed, why.
	Failed(String),
}

impl Phase {
	/// Its name in `state`.
	const fn name(&self) -> &'static str {
		match self {
			Self::Preparing => "preparing",
			Self::Off(_) => "off",
			Self::Allowing => "allowing",
			Self::Showing => "showing",
			Self::Expired => "expired",
			Self::Paired(_) => "paired",
			Self::Failed(_) => "failed",
		}
	}
}

/// A code shown.
#[derive(Clone)]
struct Code {
	/// The link it encodes.
	link:    Link,
	/// Its offer's id.
	offer:   String,
	/// When it expires (Unix seconds).
	expires: i64,
	/// Where its offer is kept (`None`: a headless window's, kept nowhere).
	dir:     Option<PathBuf>,
	/// The QR code.
	qr:      Arc<Qr>,
}

/// A QR code's modules.
struct Qr {
	/// Modules a side.
	size: usize,
	/// Dark modules, row by row.
	dark: Vec<bool>,
}

impl Qr {
	/// `text` as a QR code (medium error correction).
	fn encode(text: &str) -> Result<Self, String> {
		let code =
			qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).map_err(|e| {
				stencil_i18n::tr!(
					"files_carly.pair_sheet.the_code_does_not_fit_a_qr_code_error",
					error = format!("{e:?}")
				)
			})?;
		let side = code.size();
		let size = usize::try_from(side).map_err(|e| e.to_string())?;
		let dark = (0..side)
			.flat_map(|y| (0..side).map(move |x| (x, y)))
			.map(|(x, y)| code.get_module(x, y))
			.collect();
		Ok(Self { size, dark })
	}

	/// Whether the module at column `x`, row `y` is dark.
	fn at(&self, x: usize, y: usize) -> bool {
		self.dark[y * self.size + x]
	}
}

/// What a worker made of a request.
enum Prepared {
	/// Remote access is off.
	Off,
	/// A fresh code.
	Code(Box<Code>),
	/// Turning remote access on failed, why.
	NotAllowed(String),
	/// Making the code failed, why.
	Failed(String),
}

/// What a worker is asked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
	/// Check the service, then mint a code if it runs.
	Check,
	/// Turn remote access on, then mint a code.
	Allow,
	/// Mint a code (the service runs).
	Renew,
}

#[derive(Clone, Copy)]
enum Action {
	Close,
	Allow,
	Renew,
	Tick,
	Done,
}

fn mount_dialog(app: &mut Tern) {
	let scope = app.ui.body();
	let dialog = Dialog::new(stencil_i18n::tr!("files_carly.pair_sheet.connect_from_mobile"))
		.icon(Icon::Smartphone)
		.size(DialogSize::Sm)
		.no_cancel()
		.dismiss_on_backdrop()
		.on_close(|doc| defer(doc, dismissed))
		.open(&mut app.ui, scope);
	app.ui.set_attr(dialog.layer, "id", "pairdlg");
	app.ui.add_class(dialog.layer, "tn-host-layer");
	app.ui.add_class(dialog.card, "tn-pq-dialog");
	app.ui
		.attach_component_sheets(dialog.layer, stencil_kit::DIALOG_HOST, &[hosts::HOSTS, PAIR]);
	app.ui
		.on_action::<Action>(dialog.body, move |doc, &action| {
			defer(doc, move |app| {
				if app.desktop.pair.dialog != Some(dialog) {
					return;
				}
				match action {
					Action::Close => close(app),
					Action::Allow => allow(app),
					Action::Renew => renew(app),
					Action::Tick => tick(app),
					Action::Done if matches!(app.desktop.pair.phase, Phase::Paired(_)) => close(app),
					Action::Done => {},
				}
			});
			true
		});
	app.desktop.pair.dialog = Some(dialog);
}

/// Whether the sheet shows.
pub const fn is_open(app: &Tern) -> bool {
	app.desktop.pair.dialog.is_some()
}

/// Opens the sheet: a code for this machine, or first the offer to turn
/// remote access on.
pub fn open(app: &mut Tern) {
	palette::close(app);
	if !is_open(app) {
		mount_dialog(app);
	}
	if app.session.is_ephemeral() {
		show(app, headless_code());
	} else {
		app.desktop.pair.phase = Phase::Preparing;
		start(app, Job::Check);
	}
	present(app, true);
}

/// Closes the sheet, withdrawing a code not used yet.
fn close(app: &mut Tern) {
	if let Some(dialog) = app.desktop.pair.dialog {
		dialog.close(&mut app.ui);
	}
	dismissed(app);
}

/// Cleans up the pairing offer after the dialog has closed.
fn dismissed(app: &mut Tern) {
	if app.desktop.pair.dialog.take().is_none() {
		return;
	}
	if let Some(code) = app.desktop.pair.code.take() {
		withdraw(&code);
	}
	app.render();
}

/// Withdraws `code`'s offer off the UI thread (a headless code has none).
fn withdraw(code: &Code) {
	let Some(dir) = code.dir.clone() else {
		return;
	};
	let offer = code.offer.clone();
	let spawned = stencil_thread::Builder::new("tern-pair-revoke", stencil_thread::Qos::Background)
		.spawn(move || {
			let now = jiff::Timestamp::now().as_second();
			if let Err(error) = pair::revoke(&dir, &offer, now) {
				tracing::warn!(error = %error, "cannot withdraw the pairing code");
			}
		});
	if let Err(error) = spawned {
		tracing::warn!(error = %error, "cannot withdraw the pairing code");
	}
}

/// Allow connections from your devices: sharing on, the service installed
/// and started, then a code.
fn allow(app: &mut Tern) {
	if !matches!(app.desktop.pair.phase, Phase::Off(_)) {
		return;
	}
	if !app.session.settings.share_sessions {
		app.session.settings.share_sessions = true;
		app.session.save_settings();
	}
	app.desktop.pair.phase = Phase::Allowing;
	start(app, Job::Allow);
	present(app, false);
}

/// New code: the shown one is withdrawn, a fresh one replaces it.
fn renew(app: &mut Tern) {
	if !matches!(app.desktop.pair.phase, Phase::Showing | Phase::Expired | Phase::Failed(_)) {
		return;
	}
	if let Some(code) = app.desktop.pair.code.take() {
		withdraw(&code);
	}
	if app.session.is_ephemeral() {
		show(app, headless_code());
	} else {
		app.desktop.pair.phase = Phase::Preparing;
		start(app, Job::Renew);
	}
	present(app, false);
}

/// Starts a worker on `job`; [`poll`] takes its answer.
fn start(app: &mut Tern, job: Job) {
	let (tx, rx) = flume::bounded(1);
	app.desktop.pair.job = Some(rx);
	let wake = app.service_wake(Capability::Pair);
	let spawned =
		stencil_thread::Builder::new("tern-pair", stencil_thread::Qos::User).spawn(move || {
			let _span = tracing::debug_span!("pair_prepare").entered();
			let _ = tx.send(prepare(job));
			wake.wake();
		});
	if let Err(error) = spawned {
		app.desktop.pair.job = None;
		app.desktop.pair.phase = Phase::Failed(error.to_string());
	}
}

/// What a worker makes of `job`. Blocks.
fn prepare(job: Job) -> Prepared {
	if job == Job::Allow {
		// The service refuses to start while the setting it reads is off:
		// the window's save lands on its own thread.
		for _ in 0..30 {
			if crate::settings::Settings::load().share_sessions {
				break;
			}
			std::thread::sleep(std::time::Duration::from_millis(100));
		}
		if let Err(error) = pair::allow_connections() {
			return Prepared::NotAllowed(error);
		}
	} else if job == Job::Check && !pair::remote_access_on() {
		return Prepared::Off;
	}
	if job != Job::Renew {
		pair::restart_replaced_service();
	}
	let Some(dir) = pair::service_dir() else {
		return Prepared::Failed(
			stencil_i18n::tr!("files_carly.pair_sheet.there_is_no_config_directory_for_tern_s_state")
				.into_owned(),
		);
	};
	match mint(dir) {
		Ok(code) => Prepared::Code(Box::new(code)),
		Err(error) => Prepared::Failed(error),
	}
}

/// A fresh offer in `dir` and the code showing it. Blocks.
fn mint(dir: PathBuf) -> Result<Code, String> {
	let addrs = pair::own_addrs()?;
	let (link, offer) = pair::code(&dir, jiff::Timestamp::now().as_second(), addrs)?;
	let qr = Arc::new(Qr::encode(&link.to_url())?);
	Ok(Code { link, offer: offer.id, expires: offer.expires, dir: Some(dir), qr })
}

/// A headless window's code: a fixed host, user, secret and expiry.
fn headless_code() -> Code {
	let (id, fingerprint) = pair::sample_host();
	let link = Link {
		id,
		fingerprint,
		name: String::from("studio"),
		user: String::from("you"),
		secret: URL_SAFE_NO_PAD.encode([42; SECRET_LEN]),
		expires: None,
		addrs: vec![std::net::SocketAddr::from(([100, 101, 102, 103], 8376))],
	};
	let qr = Arc::new(Qr::encode(&link.to_url()).unwrap_or(Qr { size: 0, dark: Vec::new() }));
	Code { link, offer: String::from("00000000"), expires: HEADLESS_NOW + LIFETIME, dir: None, qr }
}

/// Applies a worker's answer.
pub(super) fn poll(app: &mut Tern) {
	let Some(prepared) = app
		.desktop
		.pair
		.job
		.as_ref()
		.and_then(|rx| rx.try_recv().ok())
	else {
		return;
	};
	app.desktop.pair.job = None;
	if !is_open(app) {
		if let Prepared::Code(code) = prepared {
			withdraw(&code);
		}
		return;
	}
	// Allowing's button goes away with any answer but its own failure.
	let focus = matches!(prepared, Prepared::Off)
		|| (app.desktop.pair.phase == Phase::Allowing
			&& !matches!(prepared, Prepared::NotAllowed(_)));
	match prepared {
		Prepared::Off => app.desktop.pair.phase = Phase::Off(None),
		Prepared::Code(code) => show(app, *code),
		Prepared::NotAllowed(why) => {
			tracing::warn!(error = %why, "remote access not turned on");
			app.desktop.pair.phase = Phase::Off(Some(why));
		},
		Prepared::Failed(why) => {
			tracing::warn!(error = %why, "no pairing code");
			app.desktop.pair.phase = Phase::Failed(why);
		},
	}
	present(app, focus);
}

/// Starts a fresh code's countdown.
fn show(app: &mut Tern, code: Code) {
	app.desktop.pair.code = Some(code);
	app.desktop.pair.phase = Phase::Showing;
	app.desktop.pair.ticks = 0;
}

/// The pairing code drawn in its box.
struct QrPaint(Arc<Qr>);

impl Painted for QrPaint {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		paint(cx, &self.0);
	}
}

/// Paints `qr`'s dark modules centered in the content box, each module a
/// whole number of device pixels and every edge on one, so the code stays
/// crisp at any scale.
fn paint(cx: &mut PaintCx<'_>, qr: &Qr) {
	if qr.size == 0 {
		return;
	}
	let scale = cx.scale.max(1.0);
	let modules = f32::from(u16::try_from(qr.size).unwrap_or(u16::MAX));
	let side = cx.content.raw().w.min(cx.content.raw().h);
	let module = ((side * scale / modules).floor().max(1.0)) / scale;
	let total = module * modules;
	let snap = |v: f32| (v * scale).round() / scale;
	let x0 = snap(cx.content.raw().x + (cx.content.raw().w - total) / 2.0);
	let y0 = snap(cx.content.raw().y + (cx.content.raw().h - total) / 2.0);
	let ink = gfx::Paint::Solid(Rgba::new(0.035, 0.035, 0.04, 1.0));
	let at = |i: usize| f32::from(u16::try_from(i).unwrap_or(u16::MAX)) * module;
	for y in 0..qr.size {
		let mut x = 0;
		while x < qr.size {
			if !qr.at(x, y) {
				x += 1;
				continue;
			}
			let run = x;
			while x < qr.size && qr.at(x, y) {
				x += 1;
			}
			let rect = gfx::Rect { x: x0 + at(run), y: y0 + at(y), w: at(x - run), h: module };
			cx.scene.fill(rect, gfx::Radii::ZERO, &ink);
		}
	}
}

/// A second passed: the countdown, and whether the phone used the code.
fn tick(app: &mut Tern) {
	if !is_open(app) || app.desktop.pair.phase != Phase::Showing {
		return;
	}
	app.desktop.pair.ticks += 1;
	let Some(code) = &app.desktop.pair.code else {
		return;
	};
	let now = now(app);
	if now >= code.expires {
		app.desktop.pair.phase = Phase::Expired;
	} else if let Some(dir) = &code.dir
		&& !pair::pending(dir, &code.offer, now)
	{
		paired(app);
		return;
	}
	present(app, false);
}

/// The phone used the code: "Connected", then the sheet closes.
fn paired(app: &mut Tern) {
	tracing::info!("a device paired with this machine's code");
	let name = app
		.desktop
		.pair
		.code
		.take()
		.map_or_default(|code| code.link.name);
	app.desktop.pair.phase = Phase::Paired(name);
	present(app, false);
}

/// The time the countdown counts from: the clock, or in a headless window
/// the fixed start and the ticks since.
fn now(app: &Tern) -> i64 {
	if app.session.is_ephemeral() {
		HEADLESS_NOW + app.desktop.pair.ticks
	} else {
		jiff::Timestamp::now().as_second()
	}
}

/// What is left of `code`'s time at `now`, as `m:ss`.
fn left(code: &Code, now: i64) -> String {
	let left = (code.expires - now).max(0);
	format!("{}:{:02}", left / 60, left % 60)
}

/// Remote access is opt-in. The explanation names the device and how the
/// service starts on this platform.
fn off_text() -> String {
	let device = if cfg!(target_os = "macos") {
		stencil_i18n::tr!("files_carly.pair_sheet.this_mac")
	} else {
		stencil_i18n::tr!("files_carly.pair_sheet.this_computer")
	};
	let starts = if cfg!(windows) {
		stencil_i18n::tr!("files_carly.pair_sheet.it_starts_whenever_you_sign_in")
	} else {
		std::borrow::Cow::Borrowed("")
	};
	stencil_i18n::tr!(
		"files_carly.pair_sheet.your_iphone_reaches_device_through_tern_s_remote_servic",
		device = device,
		starts = starts
	)
}

/// Patches the dialog's body. The card owns its countdown or delayed
/// dismissal, so neither can survive the dialog that displayed the offer.
fn present(app: &mut Tern, focus: bool) {
	let relay_off = !app.session.settings.relay;
	let sheet = &app.desktop.pair;
	let Some(dialog) = sheet.dialog else {
		return;
	};
	let phase = &sheet.phase;
	let allowing = *phase == Phase::Allowing;
	let enter = match phase {
		Phase::Off(_) => Some(Action::Allow),
		Phase::Expired | Phase::Failed(_) => Some(Action::Renew),
		_ => None,
	};
	let code = sheet
		.code
		.as_ref()
		.filter(|_| matches!(phase, Phase::Showing | Phase::Expired));
	let host = match phase {
		Phase::Paired(name) => name.as_str(),
		_ => code.map_or("", |c| c.link.name.as_str()),
	};
	let remaining = match (phase, code) {
		(Phase::Showing, Some(code)) => {
			stencil_i18n::tr!("files_carly.pair_sheet.expires_in_time", time = left(code, now(app)))
		},
		(Phase::Expired, _) => stencil_i18n::tr!("files_carly.pair_sheet.expired").into_owned(),
		(Phase::Paired(_), _) => stencil_i18n::tr!("files_carly.pair_sheet.paired").into_owned(),
		_ => String::new(),
	};
	let mut primary = NodeId::default();
	let mut card = NodeId::default();
	let mut qr = NodeId::default();
	let ui = &mut app.ui;
	ui!(retain ui, dialog.body =>
		<div class="tn-pq" on:keydown={move |doc, ev| {
			if let Some(action) = enter
				&& ev.key == Some(Key::Enter)
				&& doc.closest(ev.target, "button") != Some(ev.target)
			{
				doc.emit(ev.current, action);
				ev.prevent();
				ev.stop();
			}
		}}>
			if matches!(phase, Phase::Off(_) | Phase::Allowing) {
				<div class="tn-hd-step">
					<div class="tn-hd-s">{off_text()}</div>
					if let Phase::Off(Some(error)) = phase {
						<div class="tn-hd-err" role="alert">{error.as_str()}</div>
					}
					<div class="tn-hd-foot">
						<span class="grow"/>
						<button class="btn sm quiet" on:click={Action::Close}>{stencil_i18n::tr!("files_carly.pair_sheet.cancel")}<Kbd key="esc"/></button>
						<button ref={&mut primary} class="btn sm" class:busy={allowing} aria-busy={allowing}
							on:click={Action::Allow}>{stencil_i18n::tr!("files_carly.pair_sheet.allow_connections_from_your_devices")}<Kbd key="↵"/></button>
					</div>
				</div>
			} else {
				<div class="tn-hd-step">
					<div class="tn-hd-s">{stencil_i18n::tr!("files_carly.pair_sheet.scan_with_your_phone_s_camera")}</div>
					<div ref={&mut card} class="tn-pq-card" class:busy={matches!(phase, Phase::Preparing | Phase::Failed(_))}
						class:expired={*phase == Phase::Expired} class:done={matches!(phase, Phase::Paired(_))}>
						if code.is_some() {
							<div ref={&mut qr} class="tn-pq-qr" role="img" aria-label={stencil_i18n::tr!("files_carly.pair_sheet.pairing_code")}/>
						}
						<div class="tn-pq-busy">{if matches!(phase, Phase::Failed(_)) {
							stencil_i18n::tr!("files_carly.pair_sheet.no_code")
						} else {
							stencil_i18n::tr!("files_carly.pair_sheet.preparing_a_code")
						}}</div>
						<div class="tn-pq-gone">{stencil_i18n::tr!("files_carly.pair_sheet.expired")}</div>
						<div class="tn-pq-done"><span class="tn-pq-ok" aria-hidden="true"><i:check/></span>{stencil_i18n::tr!("files_carly.pair_sheet.connected")}</div>
					</div>
					<div class="tn-pq-meta">
						<span class="tn-pq-host"><i:laptop/><span>{host}</span></span>
						<span class="grow"/>
						<span class="tn-pq-left" class:gone={*phase == Phase::Expired}>{remaining}</span>
					</div>
					if relay_off && code.is_some() {
						<div class="tn-pq-note">{stencil_i18n::tr!("files_carly.pair_sheet.relay_off")}</div>
					}
					<div class="tn-pq-note">{stencil_i18n::tr!("files_carly.pair_sheet.no_tern_on_your_phone_yet_get_it_at_build_stencil_so_te")}</div>
					if let Phase::Failed(error) = phase {
						<div class="tn-hd-err" role="alert">{error.as_str()}</div>
					}
					<div class="tn-hd-foot">
						<span class="tn-pq-note">{stencil_i18n::tr!("files_carly.pair_sheet.works_once_for_10_minutes")}</span>
						<span class="grow"/>
						<button ref={&mut primary} class="btn sm quiet" on:click={Action::Close}>{stencil_i18n::tr!("files_carly.pair_sheet.close")}<Kbd key="esc"/></button>
						<button class="btn sm" class:quiet={*phase == Phase::Showing}
							disabled={!matches!(phase, Phase::Showing | Phase::Expired | Phase::Failed(_))}
							on:click={Action::Renew}>{stencil_i18n::tr!("files_carly.pair_sheet.new_code")}</button>
					</div>
				</div>
			}
		</div>
	);
	if let Some(code) = code
		&& ui
			.painted::<QrPaint>(qr)
			.is_none_or(|paint| !Arc::ptr_eq(&paint.0, &code.qr))
	{
		ui.set_painted(qr, QrPaint(Arc::clone(&code.qr)));
	}
	if focus {
		ui.focus(primary);
	}
	let (delay, action) = match phase {
		Phase::Showing => (TICK_MS, Action::Tick),
		Phase::Paired(_) => (DONE_MS, Action::Done),
		_ => return,
	};
	ui.debounce(card, delay, move |doc| {
		doc.emit(card, action);
	});
}

/// The sheet for `state`: whether it is open, its phase, the host and the
/// countdown (never the code).
pub fn state(app: &Tern) -> serde_json::Value {
	let sheet = &app.desktop.pair;
	serde_json::json!({
		"open": is_open(app),
		"phase": sheet.phase.name(),
		"host": sheet.code.as_ref().map(|c| c.link.name.clone()),
		"left": sheet.code.as_ref().map(|c| left(c, now(app))),
		"modules": sheet.code.as_ref().map(|c| c.qr.size),
	})
}

/// What `connect-mobile` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Step {
	/// Remote access is off: the explanation and its button.
	#[op("off")]
	Off,
	/// The phone used the code.
	#[op("paired")]
	Paired,
	/// The code's time ran out.
	#[op("expired")]
	Expired,
	/// The relay is off and this computer has no address a phone could
	/// reach.
	#[op("no-address")]
	NoAddress,
}

/// The sheet's world commands.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Opens Connect from mobile (headless: a fixed code), or shows it in
	/// a step.
	///
	/// `off`: remote access is off; `paired`: the phone used the code (the
	/// sheet closes 1.6 s later); `expired`: its time ran out; `no-address`:
	/// no code, the relay off and no address to offer.
	#[op("connect-mobile [{step}]")]
	Open(Option<Step>),
}

impl Script {
	/// Runs it and settles.
	///
	/// # Errors
	/// Never; the signature is the world's.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let Self::Open(step) = self;
		if !is_open(app) || step.is_none() {
			open(app);
		}
		match step {
			None => {},
			Some(Step::Off) => {
				app.desktop.pair.phase = Phase::Off(None);
				present(app, true);
			},
			Some(Step::Paired) => paired(app),
			Some(Step::Expired) => {
				app.desktop.pair.phase = Phase::Expired;
				present(app, false);
			},
			Some(Step::NoAddress) => {
				app.desktop.pair.phase =
					Phase::Failed(stencil_i18n::tr!("daemon.remote_pair.no_address").into_owned());
				present(app, false);
			},
		}
		Ok(Settle::After(450.0))
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::{session::Session, settings::Settings};

	/// After Allow connections, a code that cannot be made (with the relay
	/// off, no address to offer) is the sheet's failure: only turning remote
	/// access on failing leaves it saying remote access is off.
	#[test]
	fn a_code_that_fails_once_remote_access_is_on_shows_as_the_failure() {
		for (answer, phase) in [
			(Prepared::Failed(String::from("no address")), "failed"),
			(Prepared::NotAllowed(String::from("no service manager")), "off"),
		] {
			let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
			open(&mut app);
			let (tx, rx) = flume::bounded(1);
			app.desktop.pair.phase = Phase::Allowing;
			app.desktop.pair.job = Some(rx);
			assert!(tx.send(answer).is_ok(), "the sheet waits for the answer");
			poll(&mut app);
			assert_eq!(state(&app)["phase"], phase);
		}
	}
}
