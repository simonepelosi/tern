//! Background profiling: Tern profiles itself now and then while you use it.
//!
//! With Settings › Advanced › Background profiling on
//! ([`crate::settings::Settings::background_profiling`], overridden by
//! `TERN_BACKGROUND_PROFILING=0|1`), Tern profiles itself in short random
//! windows while the user is active and keeps compact aggregates in
//! `perf.db` in the logs folder ([`store`]); `tern perf [DAYS]` prints a
//! Markdown report of where the time went ([`report`]). With an endpoint and
//! its token set, a digest of that report goes there every 12 hours
//! ([`digest`]).
//!
//! Windows open after exponentially distributed gaps of *active* time (mean
//! [`MEAN_GAP`]), a Poisson process, so every active moment is equally likely
//! to be sampled; each lasts a uniform [`SHORTEST`]–[`LONGEST`]. The user is
//! active while the system saw input in the last [`IDLE_AFTER`]. Going idle or
//! switching the setting off ends a window early; a partial window of at least
//! [`KEPT`] is kept.
//!
//! A window is a [`stencil_trace::profile::start_summary`] recording: an
//! error (the user records a performance report, say) skips it, and a trace
//! started meanwhile takes it over, which discards it.
//!
//! The scheduler is a thread of its own started by the first real window
//! ([`start`]); while the setting is off it parks and does nothing else.

pub mod digest;
pub mod report;
pub mod store;

use std::{
	sync::{
		OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	thread::Thread,
	time::{Duration, Instant, SystemTime},
};

use parking_lot::Mutex;
use stencil_trace::profile;
use url::Url;

/// The environment variable that overrides the setting (`0` or `1`).
pub const ENV: &str = "TERN_BACKGROUND_PROFILING";
/// Mean active time between two windows.
const MEAN_GAP: Duration = Duration::from_secs(120);
/// The shortest window.
const SHORTEST: Duration = Duration::from_secs(5);
/// The longest window.
const LONGEST: Duration = Duration::from_secs(20);
/// Input this long ago makes the user idle.
const IDLE_AFTER: Duration = Duration::from_secs(60);
/// A window cut short is kept when it recorded at least this long.
const KEPT: Duration = Duration::from_secs(1);
/// How often a waiting scheduler looks at the user's activity.
const TICK: Duration = Duration::from_secs(1);
/// How often at most the scheduler looks whether a digest is due.
const DIGEST_CHECK: Duration = Duration::from_mins(15);

/// Whether profiling is on (setting and override applied).
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Where digests go, while the setting names a usable URL.
static ENDPOINT: Mutex<Option<Url>> = Mutex::new(None);
/// The scheduler thread, once [`start`]ed.
static SCHEDULER: OnceLock<Thread> = OnceLock::new();

/// The setting's value with [`ENV`] applied.
pub fn effective(setting: bool) -> bool {
	crate::service::forced(std::env::var(ENV).ok().as_deref()).unwrap_or(setting)
}

/// Follows the settings: turning profiling on lets a started scheduler
/// sample, turning it off ends a window early and parks the scheduler;
/// digests go to `digest_url`.
pub fn apply(setting: bool, digest_url: &str) {
	*ENDPOINT.lock() = digest::endpoint(digest_url);
	let on = effective(setting);
	if ENABLED.swap(on, Ordering::Relaxed) != on
		&& let Some(thread) = SCHEDULER.get()
	{
		thread.unpark();
	}
}

/// Starts the scheduler (once per process) following the settings
/// ([`apply`]).
pub fn start(setting: bool, digest_url: &str) {
	apply(setting, digest_url);
	if SCHEDULER.get().is_some() {
		return;
	}
	match stencil_thread::Builder::new("tern-bgprof", stencil_thread::Qos::Background).spawn(run) {
		Ok(handle) => {
			let _ = SCHEDULER.set(handle.thread().clone());
		},
		Err(error) => tracing::warn!(%error, "cannot start the background profiler"),
	}
}

/// Whether sampling is on now.
fn enabled() -> bool {
	ENABLED.load(Ordering::Relaxed)
}

/// Whether the user is active (no idle time known counts as active).
fn active() -> bool {
	stencil_platform::user_idle().is_none_or(|idle| idle < IDLE_AFTER)
}

/// A uniform random number in `[0, 1)`.
fn uniform() -> f64 {
	let mut bytes = [0; 8];
	if getrandom::fill(&mut bytes).is_err() {
		return 0.5;
	}
	#[expect(clippy::cast_precision_loss, reason = "53 random bits")]
	let value = (u64::from_le_bytes(bytes) >> 11) as f64 / (1_u64 << 53) as f64;
	value
}

/// The scheduler's loop.
fn run() {
	let mut store: Option<store::Store> = None;
	let mut digest_at = Instant::now();
	loop {
		if !enabled() {
			std::thread::park();
			continue;
		}
		// Exponential gap of active time.
		let mut gap = MEAN_GAP.mul_f64(-(1.0 - uniform()).ln());
		while !gap.is_zero() && enabled() {
			let step = gap.min(TICK);
			let at = Instant::now();
			std::thread::park_timeout(step);
			if active() {
				gap = gap.saturating_sub(at.elapsed());
			}
		}
		if !enabled() || !active() {
			continue;
		}
		window(&mut store);
		if let Some(store) = store.as_mut()
			&& enabled()
		{
			send_digest(store, &mut digest_at);
		}
	}
}

/// Sends the digest if one is due, looking no sooner than `next`.
fn send_digest(store: &mut store::Store, next: &mut Instant) {
	if Instant::now() < *next {
		return;
	}
	let Some(endpoint) = ENDPOINT.lock().clone() else {
		return;
	};
	if let Err(error) = digest::send(
		store,
		&endpoint,
		|| digest::token(&endpoint),
		store::epoch_ms(SystemTime::now()),
	) {
		tracing::warn!(%error, "cannot prepare the profile digest");
	}
	*next = Instant::now() + DIGEST_CHECK;
}

/// Records one window and stores it.
fn window(store: &mut Option<store::Store>) {
	let length = SHORTEST + LONGEST.saturating_sub(SHORTEST).mul_f64(uniform());
	if let Err(error) = profile::start_summary() {
		tracing::debug!(%error, "background profile window skipped");
		return;
	}
	let started = Instant::now();
	let at = SystemTime::now();
	loop {
		let left = length.saturating_sub(started.elapsed());
		if left.is_zero() || !enabled() || !active() {
			break;
		}
		std::thread::park_timeout(left.min(TICK));
	}
	let frames = stencil_window::perf::profiled_frames();
	let Some(summarizing) = profile::stop_summary() else {
		tracing::debug!("a trace took the background profile window over");
		return;
	};
	let kept = started.elapsed() >= KEPT;
	let Some(summary) = summarizing.wait() else {
		return;
	};
	if !kept {
		return;
	}
	if store.is_none() {
		let Some(path) = store::path() else {
			return;
		};
		match store::Store::open(&path) {
			Ok(opened) => *store = Some(opened),
			Err(error) => {
				tracing::warn!(%error, path = %path.display(), "cannot open the profile store");
				return;
			},
		}
	}
	if let Some(store) = store.as_mut()
		&& let Err(error) =
			store.record(store::epoch_ms(at), &crate::this_build(), &summary, frames.as_ref())
	{
		tracing::warn!(%error, "cannot store a background profile window");
	}
}
