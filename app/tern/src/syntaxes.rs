//! The syntax grammars beyond the built-in ones, kept live.
//!
//! Sublime syntaxes dropped into Tern's syntax folder ([`folder`]) and
//! those enabled plugins ship (their manifest's `syntaxes`) highlight the
//! languages they describe in code, diffs and Markdown code blocks, beside
//! the built-in ones.
//!
//! A `NAME.sublime-syntax` file lists the `file_extensions` it highlights
//! (compound ones too: `blade.php` beats `php` for `view.blade.php`) and
//! names its `scope`s (`keyword.control`, `string.quoted`, `comment.line`, …);
//! Tern colors them with the theme as it does the built-in grammars. One that
//! lists an extension or takes a name a built-in grammar has replaces it, and
//! the folder's replace the plugins' (plugins in id order, a later one
//! winning).
//!
//! The grammars are live: [`install`] records them as Tern starts, and a
//! worker thread watches the folder and hears of every plugin load
//! ([`plugins`]). When the grammars it reads differ from the loaded ones it
//! swaps the new set in and wakes every window ([`Listener`]), whose open
//! code re-highlights ([`poll`]).

use std::{
	path::{Path, PathBuf},
	sync::{
		OnceLock,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant, SystemTime},
};

use parking_lot::Mutex;
use stencil_thread::Wake;
use tern_plugins::manifest::{Installed, Switches};

use crate::{settings::Settings, view::Tern};

/// How long the folder must stay still before its grammars load.
const SETTLE: Duration = Duration::from_millis(400);

/// How often the worker reads the folder's listing while an OS watch
/// reports its changes (a safety net), and while none does (mobile, a
/// network volume, Linux out of watches).
const POLL: (Duration, Duration) = (Duration::from_secs(30), Duration::from_secs(2));

/// The worker's inbox for the enabled plugins' grammars ([`plugins`]); set
/// by [`install`], so headless runs (which never install) keep the built-in
/// grammars alone.
static WORKER: OnceLock<flume::Sender<Vec<PathBuf>>> = OnceLock::new();

/// The open windows' wakes by [`Listener`] slot.
static LISTENERS: Mutex<Vec<(u64, Wake)>> = Mutex::new(Vec::new());

/// The last [`Listener`] slot given.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// Tern's syntax folder, or `None` without a suitable directory.
///
/// It is `syntaxes/` beside `settings.json`, or on iOS and Android
/// `<home>/Documents/Syntaxes` (the Files app's "On My iPhone › Tern
/// › Syntaxes", beside Themes and Plugins).
pub fn folder() -> Option<PathBuf> {
	if cfg!(not(hosts)) {
		return stencil_os::user::home().map(|home| home.join("Documents").join("Syntaxes"));
	}
	crate::settings::config_dir().map(|dir| dir.join("syntaxes"))
}

/// The grammars of the packages in `installed` that `switches` allow:
/// packages in id order, each one's in manifest order.
pub fn enabled(installed: &Installed, switches: &Switches) -> Vec<PathBuf> {
	installed
		.packages
		.iter()
		.filter(|package| switches.allows(package.id()))
		.flat_map(|package| package.syntaxes.iter().cloned())
		.collect()
}

/// Makes the grammars of the plugins `settings` allow and of [`folder`] part
/// of this process's highlighting, and starts the worker that keeps them
/// current.
///
/// Runs before the first highlight, as Tern starts: the first use of the
/// grammars loads these. Returns what it read of the plugins directory, for
/// the window to load the plugins from ([`crate::plugins::load`]).
pub fn install(settings: &Settings) -> Option<Installed> {
	let switches = crate::plugins::switches(settings);
	let installed = crate::plugins::dir()
		.filter(|_| switches.enabled)
		.map(|dir| tern_plugins::manifest::load(&dir));
	let plugins = installed
		.as_ref()
		.map_or_default(|installed| enabled(installed, &switches));
	let folder = folder();
	stencil_highlight::user_syntaxes(sources(&plugins, folder.as_deref()));
	let (send, inbox) = flume::unbounded();
	let spawned = stencil_thread::Builder::new("tern-syntaxes", stencil_thread::Qos::Utility)
		.spawn(move || run(folder, plugins, &inbox));
	match spawned {
		Ok(_) => {
			let _ = WORKER.set(send);
		},
		Err(error) => tracing::error!(%error, "cannot start the syntax worker"),
	}
	installed
}

/// The enabled plugins' grammars ([`enabled`]) as a window just loaded its
/// plugins: the worker loads them unless they are the grammars it has. Does
/// nothing before [`install`] (headless runs).
pub fn plugins(sources: Vec<PathBuf>) {
	if let Some(worker) = WORKER.get() {
		let _ = worker.send(sources);
	}
}

/// The grammar sources, lowest priority first: the plugins', then the
/// user's folder.
fn sources(plugins: &[PathBuf], folder: Option<&Path>) -> Vec<PathBuf> {
	plugins
		.iter()
		.cloned()
		.chain(folder.map(Path::to_path_buf))
		.collect()
}

/// Loads `plugins` and `folder` and wakes every window when the grammar
/// set changed.
fn load(plugins: &[PathBuf], folder: Option<&Path>) {
	if !stencil_highlight::user_syntaxes(sources(plugins, folder)) {
		return;
	}
	tracing::info!(generation = stencil_highlight::generation(), "syntax grammars reloaded");
	let wakes: Vec<Wake> = LISTENERS
		.lock()
		.iter()
		.map(|(_, wake)| wake.clone())
		.collect();
	for wake in wakes {
		wake.wake();
	}
}

/// The worker: loads the grammars as they are once it watches the folder,
/// then the plugins' as windows send them, and the folder's once a change
/// has settled for [`SETTLE`].
fn run(folder: Option<PathBuf>, mut plugins: Vec<PathBuf>, inbox: &flume::Receiver<Vec<PathBuf>>) {
	/// What woke the worker.
	enum Woke {
		/// A window's plugins loaded.
		Plugins(Vec<PathBuf>),
		/// The folder changed.
		Folder,
		/// A settle or poll is due.
		Time,
		/// The process is ending.
		Gone,
	}
	let (signal, events) = flume::bounded::<()>(1);
	let mut watch = Watch::default();
	let mut live = watch.sync(folder.as_deref(), &signal);
	let mut last = stamp(folder.as_deref());
	// A change since the caller loaded and before this stamp shows in neither
	// the watch nor the next listing: load it now. Later ones reach both.
	load(&plugins, folder.as_deref());
	let mut settle: Option<Instant> = None;
	let mut poll = Instant::now() + if live { POLL.0 } else { POLL.1 };
	loop {
		let due = settle.map_or(poll, |at| at.min(poll));
		let woke = flume::Selector::new()
			.recv(inbox, |sent| sent.map_or(Woke::Gone, Woke::Plugins))
			.recv(&events, |_| Woke::Folder)
			.wait_deadline(due)
			.unwrap_or(Woke::Time);
		let changed = match woke {
			Woke::Gone => return,
			Woke::Plugins(mut sent) => {
				// Every window sends them as it loads: the last word counts.
				while let Ok(newer) = inbox.try_recv() {
					sent = newer;
				}
				plugins = sent;
				load(&plugins, folder.as_deref());
				continue;
			},
			Woke::Folder => true,
			Woke::Time => false,
		};
		let now = Instant::now();
		let listed = if changed || now >= poll {
			live = watch.sync(folder.as_deref(), &signal);
			poll = now + if live { POLL.0 } else { POLL.1 };
			let listed = stamp(folder.as_deref());
			let moved = listed != last;
			last = listed;
			moved
		} else {
			false
		};
		if changed || listed {
			settle = Some(now + SETTLE);
		} else if settle.is_some_and(|at| now >= at) {
			settle = None;
			load(&plugins, folder.as_deref());
		}
	}
}

/// The folder's entries with their modification times and lengths, sorted;
/// empty without the folder.
fn stamp(folder: Option<&Path>) -> Vec<(PathBuf, Option<SystemTime>, u64)> {
	let Some(entries) = folder.and_then(|dir| std::fs::read_dir(dir).ok()) else {
		return Vec::new();
	};
	let mut listed: Vec<_> = entries
		.filter_map(Result::ok)
		.map(|entry| {
			let meta = entry.metadata().ok();
			let modified = meta.as_ref().and_then(|m| m.modified().ok());
			(entry.path(), modified, meta.map_or(0, |m| m.len()))
		})
		.collect();
	listed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
	listed
}

/// The OS watch on the folder: its tree while it exists, its creation while
/// it doesn't.
#[derive(Default)]
struct Watch {
	/// The folder's tree.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	tree:    Option<stencil_os::watch::TreeWatch>,
	/// The missing folder's path, for its creation.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	created: Option<stencil_os::watch::FileWatch>,
}

impl Watch {
	/// Watches `folder` as it is now (its tree, or its creation), signalling
	/// `signal` on change; whether the OS watch is live (no watch: the
	/// worker polls).
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	fn sync(&mut self, folder: Option<&Path>, signal: &flume::Sender<()>) -> bool {
		let Some(folder) = folder else {
			return true;
		};
		let notify = signal.clone();
		let sink = move |_: Vec<stencil_os::watch::Event>| {
			let _ = notify.try_send(());
		};
		if folder.is_dir() {
			self.created = None;
			if self.tree.is_none() {
				self.tree = stencil_os::watch::tree(folder, Duration::from_millis(50), sink)
					.map_err(|error| {
						tracing::debug!(dir = %folder.display(), %error, "syntax folder watch unavailable");
					})
					.ok();
			}
			self
				.tree
				.as_ref()
				.is_some_and(stencil_os::watch::TreeWatch::live)
		} else {
			self.tree = None;
			if self.created.is_none() {
				self.created = stencil_os::watch::files(Duration::from_millis(50), sink)
					.map_err(|error| tracing::debug!(%error, "syntax folder watch unavailable"))
					.ok();
				if let Some(created) = &self.created {
					created.add(folder);
				}
			}
			self.created.is_some()
		}
	}

	/// No OS watches here: the worker polls.
	#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
	fn sync(&mut self, _folder: Option<&Path>, _signal: &flume::Sender<()>) -> bool {
		false
	}
}

/// A window among those woken when the grammars change (a [`Tern`] field):
/// it keeps its wake in the list until it goes.
#[derive(Default)]
pub struct Listener {
	/// Its entry in the list, once it has a wake.
	slot: Option<u64>,
	/// The grammar set its open code was highlighted with
	/// ([`stencil_highlight::generation`]).
	seen: u64,
}

impl Listener {
	/// Wakes the window through `wake` when the grammars change, replacing
	/// the wake it had.
	pub fn listen(&mut self, wake: Wake) {
		let slot = *self
			.slot
			.get_or_insert_with(|| NEXT.fetch_add(1, Ordering::Relaxed) + 1);
		let mut listeners = LISTENERS.lock();
		match listeners.iter_mut().find(|(at, _)| *at == slot) {
			Some((_, old)) => *old = wake,
			None => listeners.push((slot, wake)),
		}
	}
}

impl Drop for Listener {
	fn drop(&mut self) {
		if let Some(slot) = self.slot {
			LISTENERS.lock().retain(|(at, _)| *at != slot);
		}
	}
}

/// Re-highlights `app`'s open code when the grammars changed since it last
/// looked.
pub fn poll(app: &mut Tern) {
	let generation = stencil_highlight::generation();
	if generation != app.syntaxes.seen {
		app.syntaxes.seen = generation;
		stencil_highlight::refresh(&mut app.ui);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A grammar for `.zed` files.
	const ZED: &str = "%YAML 1.2\n---\nname: Zed\nfile_extensions: [zed]\nscope: \
	                   source.zed\ncontexts:\n  main:\n    - match: '//.*'\n      scope: \
	                   comment.line.zed\n";

	/// Whether the grammar set moves past generation `from` within 10 s.
	fn swaps_past(from: u64) -> bool {
		let until = Instant::now() + Duration::from_secs(10);
		while Instant::now() < until {
			if stencil_highlight::generation() > from {
				return true;
			}
			std::thread::sleep(Duration::from_millis(20));
		}
		false
	}

	#[test]
	fn grammars_saved_into_the_folder_or_shipped_by_plugins_load_without_a_restart() {
		let tmp = tempfile::tempdir().expect("tmp");
		let folder = tmp.path().join("syntaxes");
		let plugin = tmp.path().join("gadget.sublime-syntax");
		std::fs::write(&plugin, ZED.replace("Zed", "Gadget").replace("zed", "gdg")).expect("write");
		// Highlighting is under way before the folder even exists.
		assert!(stencil_highlight::language("a.zed").is_none());
		// Saved after the caller loaded, before the worker looks: as when the
		// worker's thread starts late.
		std::fs::create_dir_all(&folder).expect("folder");
		std::fs::write(folder.join("zed.sublime-syntax"), ZED).expect("write");
		let (send, inbox) = flume::unbounded();
		let watched = folder.clone();
		stencil_thread::Builder::new("syntaxes-test", stencil_thread::Qos::Utility)
			.spawn(move || run(Some(watched), Vec::new(), &inbox))
			.expect("worker");
		assert!(swaps_past(0), "the folder's grammar never loaded");
		assert!(stencil_highlight::language("a.zed").is_some());
		let folder_only = stencil_highlight::generation();
		send.send(vec![plugin]).expect("send");
		assert!(swaps_past(folder_only), "the plugin's grammar never loaded");
		assert!(stencil_highlight::language("a.gdg").is_some());
		assert!(stencil_highlight::language("a.zed").is_some(), "the folder's grammar stays");
		let both = stencil_highlight::generation();
		std::fs::write(
			folder.join("yak.sublime-syntax"),
			ZED.replace("Zed", "Yak").replace("zed", "yak"),
		)
		.expect("write");
		assert!(swaps_past(both), "a grammar saved into the watched folder never loaded");
		assert!(stencil_highlight::language("a.yak").is_some());
	}
}
