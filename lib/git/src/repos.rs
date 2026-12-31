//! Every open repository of a window, keyed by its [`Place`] (host and
//! root), with the notifications, the hosts' AI gateways and clone/init
//! jobs they share.
//!
//! Views never mutate state from background results: workers, AI gateways
//! and clone/init threads only queue results and wake the window;
//! [`Repos::poll`] applies them on the UI thread and the views re-render
//! from the repositories. Every git block and Files tab showing one
//! repository shares its [`RepoSession`] (selection, open file, …).
//!
//! Nothing here runs git on the UI thread: [`Repos::open`] finds a
//! directory's worktree on a thread of its own and remembers the answer,
//! so a directory asked about again resolves at once.
//!
//! Where a repository runs is decided by its host's link: a host with a
//! [`Link`] ([`Repos::set_link`], [`LOCAL`] included: a browser tab's one
//! host) finds and runs its repositories there; [`LOCAL`] without one runs
//! them in process once [`Repos::run_here`] said so; anything else fails
//! ([`no_git_here`] for [`LOCAL`]). Jobs and events are the same either way.
//! AI help for a repository asks its host's omp: the gateway
//! [`Repos::set_gateway`] gave that host, or this machine's for
//! [`Repos::run_here`].

use std::{
	collections::{BTreeMap, HashMap},
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use parking_lot::Mutex;
use serde_json::Value;
use stencil_i18n::tr;
use web_time::Instant;

use crate::{
	GitConfig,
	ai::{Ai, AiEvent, AiReply, AiTask, Gateway},
	avatars::Avatar,
	model::{PullMode, RefVisibility, Scope, Whitespace},
	notes::{Level, Notes},
	ops::{AuthInput, Op},
	repo::{AiAsk, AiPatch, AiState, AuthPrompt, PushRejected, Quiet, RepoSession},
	settings::GitSettings,
	worker::Engine,
};
#[cfg(desktop)]
use crate::{
	avatars::Avatars,
	omp::{self, Omp},
};

/// Warm repositories do no periodic work and expire even if no view renders.
const WARM_GRACE: Duration = Duration::from_secs(30);
const WARM_KEEP: usize = 4;
const REACTIVATE_STALE: Duration = Duration::from_millis(2500);

/// One open repository.
struct Entry {
	/// Its session.
	repo:       RepoSession,
	/// Auto-fetch clock: when this repository last fetched on its own.
	auto_fetch: Instant,
	/// Since when no view or pane needs this repository.
	idle_since: Option<Instant>,
	/// A visible view currently follows it.
	active:     bool,
	/// The last requested status/snapshot read.
	refreshed:  Instant,
	/// Commit help it asked for and not answered yet, by AI ticket.
	asks:       HashMap<u64, AiTask>,
}

/// What is known of the worktree holding one directory ([`Repos::open`],
/// [`Repos::locate`]).
enum Dir {
	/// Being found off the UI thread.
	Finding {
		/// An [`Repos::open`] asked: the worktree opens once found.
		open: bool,
	},
	/// What finding it gave; failures are forgotten when the settings
	/// change.
	Found(Found),
}

/// What [`Repos::poll`] takes from its queue: background results and the
/// requests of views that only read.
enum Arrival {
	/// [`Repos::locate`] asked where a directory's worktree is.
	Asked {
		/// The directory.
		dir:        Place,
		/// Its host's link generation when asked.
		generation: u64,
	},
	/// Finding a directory's worktree answered.
	Found {
		/// The directory.
		dir:        Place,
		/// Its host's link generation when the find started.
		generation: u64,
		/// The answer.
		found:      Found,
	},
	/// A clone or init finished.
	Created {
		/// The host it ran on.
		host:  u8,
		/// The new worktree's root there, or why not.
		found: Found,
	},
	/// Adding a directory to `safe.directory` finished.
	Trusted {
		/// The directory the user chose to trust.
		dir:        Place,
		/// Open a git block on the newly trusted repository once discovered.
		open_block: bool,
		/// `Ok(Some(root))` when re-discovered after trusting, `Ok(None)` when
		/// trusted without needing discovery, or why trusting failed.
		result:     Result<Option<PathBuf>, String>,
	},
}

/// This machine's host slot in a [`Place`].
pub const LOCAL: u8 = 0;

/// Why [`LOCAL`]'s repositories cannot open: no link, and this build runs no
/// git of its own ([`Repos::run_here`]).
pub fn no_git_here() -> std::borrow::Cow<'static, str> {
	tr!("error.no-git-here")
}

/// Where a repository is: the host it is on ([`LOCAL`], or a remote host's
/// slot) and its worktree root (or a directory in it, while being found)
/// there.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Place {
	/// The host's slot.
	pub host: u8,
	/// The path on that host.
	pub root: PathBuf,
}

impl Place {
	/// `root` on host `host`.
	pub const fn new(host: u8, root: PathBuf) -> Self {
		Self { host, root }
	}

	/// `root` on this machine.
	pub const fn local(root: PathBuf) -> Self {
		Self { host: LOCAL, root }
	}

	/// `root` on the same host.
	#[must_use]
	pub const fn at(&self, root: PathBuf) -> Self {
		Self { host: self.host, root }
	}

	/// Stable settings key for per-repository preferences: the path string on
	/// [`LOCAL`] (or when `host_key` is `None`/empty), or `"{host_key}:{root}"`
	/// for remote hosts keyed by their stable host address.
	pub fn settings_key(&self, host_key: Option<&str>) -> String {
		let root = self.root.to_string_lossy();
		match host_key.filter(|key| !key.is_empty()) {
			Some(host) => format!("{host}:{root}"),
			None => root.into_owned(),
		}
	}
}

/// A host's git: finds worktrees and runs repositories' jobs on that host
/// (its daemon's machine). Its engines' events arrive in the
/// background and wake the window themselves.
pub trait Link {
	/// Finds the worktree holding `dir` there with `config`; `done` gets
	/// its root there, or why not, on any thread (never when the host is
	/// gone).
	fn find(&self, dir: &Path, config: &GitConfig, done: Box<dyn FnOnce(Found) + Send>);

	/// An engine running the jobs of the repository at worktree root
	/// `root` there, configured with `config` and initial graph `visibility`
	/// (`Job::Open` is the first).
	fn open(&self, root: &Path, config: GitConfig, visibility: RefVisibility) -> Box<dyn Engine>;

	/// Creates a repository there as `how` says, with `config`; `done`
	/// gets the new worktree's root there, or why not, on any thread.
	fn create(&self, how: Create, config: &GitConfig, done: Box<dyn FnOnce(Found) + Send>);

	/// Asks for `email`'s avatar there (`github`: the `(owner, repo)` of the
	/// repository's github.com remote); it arrives through
	/// [`Self::avatars`] and wakes the window, misses never do.
	fn avatar(&self, email: &str, github: Option<(String, String)>);

	/// Forgets prior request deduplication for `email` so a later
	/// [`Self::avatar`] reloads an evicted texture.
	fn forget_avatar(&self, _email: &str) {}

	/// Forgets all prior avatar deduplication (e.g. after memory pressure
	/// clears UI textures).
	fn forget_avatars(&self) {}

	/// Takes the avatars that arrived since the last call, by email as
	/// asked.
	fn avatars(&self) -> Vec<(String, Avatar)>;
}

/// A repository to create on a host ([`Repos::init`], [`Repos::clone_repo`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Create {
	/// `git init` in `dir` (made if missing) on branch `branch` (git's
	/// default when empty).
	Init {
		/// The directory there.
		dir:    PathBuf,
		/// The initial branch.
		branch: String,
	},
	/// `git clone [--depth <n>] url dest`.
	Clone {
		/// What to clone.
		url:   String,
		/// Where to there.
		dest:  PathBuf,
		/// Optional shallow clone depth (`--depth`).
		depth: Option<u32>,
	},
}

impl Create {
	/// Runs it with `config` on this machine, then finds the new worktree's
	/// root.
	#[cfg(native)]
	pub fn run(&self, config: &GitConfig) -> Found {
		let made = match self {
			Self::Init { dir, branch } => crate::ops::init(config, dir, branch),
			Self::Clone { url, dest, depth } => {
				crate::ops::clone_with_depth(config, url, dest, *depth)
			},
		};
		made
			.map_err(|error| error.to_string())
			.and_then(|dir| crate::discover(&dir, config))
	}
}

/// Where the repository holding a directory stands ([`Repos::open`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opening {
	/// Open at this root (its worktree's toplevel, on the host asked).
	Open(Place),
	/// Its worktree is being found off the UI thread; [`Repos::poll`] opens
	/// it and reports the change.
	Finding,
	/// Not inside a git worktree, or git could not tell: why.
	Failed(String),
}

impl Opening {
	/// The root, once open.
	pub fn root(self) -> Option<Place> {
		match self {
			Self::Open(root) => Some(root),
			Self::Finding | Self::Failed(_) => None,
		}
	}
}

/// Where the worktree holding a directory is ([`Repos::locate`]), without
/// opening it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Located {
	/// Being found off the UI thread; [`Repos::poll`] reports the change.
	Finding,
	/// Its worktree root (on the directory's host).
	At(Place),
	/// Not inside a git worktree, or git could not tell: why.
	Outside(String),
}

/// What finding a directory's worktree gave: its root (on the directory's
/// host), or why not.
pub type Found = Result<PathBuf, String>;

/// Where a host's repositories run.
enum Route<'a> {
	/// Through the host's link.
	Link(&'a dyn Link),
	/// In process ([`Repos::run_here`]).
	#[cfg(desktop)]
	Here,
}

/// This machine's in-process engine ([`Repos::run_here`]).
#[cfg(desktop)]
struct Here {
	/// Where snapshot caches live; `None` caches nothing.
	cache:   Option<PathBuf>,
	/// The author pictures' fetcher, once a picture was asked for.
	avatars: Mutex<Option<Avatars>>,
}

/// A host's [`Link`], and which one it is.
struct Linked {
	/// Bumped each time the host's link is replaced: a find the old one
	/// answers late is dropped.
	generation: u64,
	/// The link (`None`: the host is not attached, or its daemon runs no
	/// git).
	link:       Option<Box<dyn Link>>,
	/// Why there is no link.
	missing:    String,
}

/// What [`Repos::poll`] applied.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Polled {
	/// Something the views show changed (a repository, a note, a clone).
	pub changed: bool,
	/// Roots a clone or init just created and opened.
	pub created: Vec<Place>,
}

/// The open repositories of one window.
pub struct Repos {
	/// Notifications (the host drains them into toasts).
	pub notes:    Notes,
	/// A clone or init in progress (its label).
	pub creating: Option<String>,
	/// Bumped on every change the views render.
	pub version:  u64,
	/// Open repositories by worktree root.
	entries:      BTreeMap<Place, Entry>,
	/// This machine's in-process engine, once [`Self::run_here`] started it.
	#[cfg(desktop)]
	here:         Option<Here>,
	/// Hosts' AI gateways by host slot (`Err`: why the host has none).
	gateways:     BTreeMap<u8, Result<Box<dyn Gateway>, String>>,
	/// The next AI ticket (commit help and staging judgments alike).
	next_ticket:  u64,
	/// What is known of each directory's worktree, by directory (a root or
	/// any directory in it, unlike [`Self::entries`]' roots).
	dirs:         HashMap<Place, Dir>,
	/// Finished finds, clones and inits, queued by their threads, and
	/// [`Self::locate`]'s requests, for [`Self::poll`].
	arrivals:     Arc<Mutex<Vec<Arrival>>>,
	/// Hosts' links by host slot.
	links:        BTreeMap<u8, Linked>,
	/// Stable host keys (e.g. `user@host:port`) by host slot, for persistent
	/// per-repository settings keys.
	host_keys:    BTreeMap<u8, String>,
	/// Wakes the window.
	waker:        stencil_thread::Later,
	/// The settings last configured.
	settings:     GitSettings,
}

impl Repos {
	/// Starts with no repository open and no engine: hosts' links
	/// ([`Self::set_link`]) and [`Self::run_here`] say where repositories
	/// run.
	pub fn new(settings: &GitSettings, waker: stencil_thread::Later) -> Self {
		Self {
			notes: Notes::default(),
			creating: None,
			version: 1,
			entries: BTreeMap::new(),
			#[cfg(desktop)]
			here: None,
			gateways: BTreeMap::new(),
			next_ticket: 1,
			dirs: HashMap::new(),
			arrivals: Arc::new(Mutex::new(Vec::new())),
			links: BTreeMap::new(),
			host_keys: BTreeMap::new(),
			waker,
			settings: settings.clone(),
		}
	}

	/// This machine runs host [`LOCAL`]'s repositories in process (unless a
	/// link for [`LOCAL`] is set): workers with snapshots cached under
	/// `cache` (`None` caches nothing: ephemeral, headless sessions), and AI
	/// help from one omp inference server started from the command `launch`
	/// builds.
	#[cfg(desktop)]
	pub fn run_here(&mut self, cache: Option<PathBuf>, launch: omp::Launcher) {
		let local =
			omp::Local::new(Omp::new(launch), stencil_thread::Wake::Later(self.waker.clone()));
		self.gateways.insert(LOCAL, Ok(Box::new(local)));
		self.here = Some(Here { cache, avatars: Mutex::new(None) });
		self
			.dirs
			.retain(|place, dir| place.host != LOCAL || matches!(dir, Dir::Finding { .. }));
		self.touch();
	}

	/// Wakes the window from background threads.
	pub const fn waker(&self) -> &stencil_thread::Later {
		&self.waker
	}

	/// Sets the target wake for background work.
	pub fn set_wake(&self, wake: stencil_thread::Wake) {
		self.waker.set(wake);
	}

	/// The settings last configured.
	pub const fn settings(&self) -> &GitSettings {
		&self.settings
	}

	/// Applies changed settings: git configuration, the AI model, the
	/// history depth and diff whitespace, in every repository.
	pub fn configure(&mut self, settings: &GitSettings) {
		self.settings = settings.clone();
		let config = settings.git_config();
		tracing::debug!(
			repositories = self.entries.len(),
			profile_selected = settings.profile.is_some(),
			identity_complete = settings.identity().is_some(),
			custom_git = settings.use_git_executable,
			"git settings applied"
		);
		let links = &self.links;
		let host_keys = &self.host_keys;
		for (place, entry) in &mut self.entries {
			let linked = links.get(&place.host).is_some_and(|l| l.link.is_some());
			entry.repo.configure(if linked {
				config.for_remote()
			} else {
				config.clone()
			});
			entry.repo.limit = entry.repo.limit.max(settings.commit_limit());
			entry.repo.set_whitespace(settings.diff_whitespace);
			let host_key = (place.host != LOCAL)
				.then(|| host_keys.get(&place.host).map(String::as_str))
				.flatten();
			entry
				.repo
				.set_visibility(settings.visibility(&place.settings_key(host_key)));
		}
		// A directory git could not read may read with another executable.
		self
			.dirs
			.retain(|_, dir| !matches!(dir, Dir::Found(Err(_))));
		self.touch();
	}

	/// Marks the views dirty.
	const fn touch(&mut self) {
		self.version += 1;
	}

	/// Finds and runs host `host`'s repositories ([`LOCAL`] included)
	/// through `link` from now on (`Err`: the host went away, or its daemon
	/// runs no git: why). Its repositories open through the old link close,
	/// and what was found there is forgotten: the views open them again
	/// through the new one.
	pub fn set_link(&mut self, host: u8, link: Result<Box<dyn Link>, String>) {
		let generation = self.links.get(&host).map_or_default(|l| l.generation + 1);
		let (link, missing) = match link {
			Ok(link) => (Some(link), String::new()),
			Err(why) => (None, why),
		};
		tracing::debug!(host, linked = link.is_some(), "git link set");
		self
			.links
			.insert(host, Linked { generation, link, missing });
		let before = self.entries.len();
		self.entries.retain(|place, _| place.host != host);
		// Requests and answers through the old link are dropped by generation.
		self.dirs.retain(|place, _| place.host != host);
		if self.entries.len() != before {
			tracing::info!(
				host,
				closed = before - self.entries.len(),
				"the host's repositories closed"
			);
		}
		self.touch();
	}

	/// Registers the stable host key (e.g. `user@host:port`) for host slot
	/// `host`, used to key persisted per-repository settings instead of the
	/// ephemeral slot id. Passing `None` or an empty key clears it.
	pub fn set_host_key(&mut self, host: u8, key: Option<String>) {
		match key.filter(|k| !k.is_empty()) {
			Some(key) => {
				self.host_keys.insert(host, key);
			},
			None => {
				self.host_keys.remove(&host);
			},
		}
	}

	/// Stable per-repository settings key for `place`.
	pub fn settings_key(&self, place: &Place) -> String {
		let host_key = (place.host != LOCAL)
			.then(|| self.host_keys.get(&place.host).map(String::as_str))
			.flatten();
		place.settings_key(host_key)
	}

	/// Asks host `host`'s omp for its repositories' AI help through
	/// `gateway` from now on (`Err`: why the host has none, shown when AI
	/// help is asked there).
	pub fn set_gateway(&mut self, host: u8, gateway: Result<Box<dyn Gateway>, String>) {
		tracing::debug!(host, gateway = gateway.is_ok(), "git AI gateway set");
		self.gateways.insert(host, gateway);
	}

	/// Whether host `host`'s repositories run through a link now.
	pub fn linked(&self, host: u8) -> bool {
		self.links.get(&host).is_some_and(|l| l.link.is_some())
	}

	/// Host `host`'s link generation (0 for hosts never linked).
	fn generation(&self, host: u8) -> u64 {
		self.links.get(&host).map_or_default(|l| l.generation)
	}

	/// Whether host `host`'s repositories run in process: [`LOCAL`] without
	/// a link, once [`Self::run_here`] was called.
	#[cfg(desktop)]
	fn runs_here(&self, host: u8) -> bool {
		host == LOCAL && self.here.is_some() && !self.linked(host)
	}

	/// Where host `host`'s repositories run: its link, else in process
	/// ([`LOCAL`] after [`Self::run_here`]), else why neither.
	fn route(&self, host: u8) -> Result<Route<'_>, String> {
		if let Some(Linked { link: Some(link), .. }) = self.links.get(&host) {
			return Ok(Route::Link(link.as_ref()));
		}
		#[cfg(desktop)]
		if self.runs_here(host) {
			return Ok(Route::Here);
		}
		match self.links.get(&host) {
			Some(Linked { missing, .. }) if !missing.is_empty() => Err(missing.clone()),
			_ if host == LOCAL => Err(no_git_here().into_owned()),
			_ => Err(tr!("error.host-disconnected").into_owned()),
		}
	}

	/// Opens the repository holding `dir` (once; later calls reuse it)
	/// without running git on the calling thread: the first call for a
	/// directory finds its worktree on a thread of its own and says
	/// [`Opening::Finding`]; once [`Self::poll`] took the answer, the
	/// repository is open (reopened if it was closed since) or the failure
	/// is kept.
	pub fn open(&mut self, dir: &Place) -> Opening {
		if self.entries.contains_key(dir) {
			self.activate(dir);
			return Opening::Open(dir.clone());
		}
		let root = match self.dirs.get_mut(dir) {
			Some(Dir::Found(Ok(root))) => dir.at(root.clone()),
			Some(Dir::Found(Err(error))) => return Opening::Failed(error.clone()),
			Some(Dir::Finding { open }) => {
				*open = true;
				return Opening::Finding;
			},
			None => {
				return match self.find(dir, true) {
					Ok(()) => Opening::Finding,
					// A host without a link fails at once.
					Err(error) => Opening::Failed(error),
				};
			},
		};
		match self.start(&root) {
			Ok(()) => Opening::Open(root),
			Err(error) => Opening::Failed(error),
		}
	}

	/// Finds the worktree holding `dir` without opening it (Files tabs,
	/// the palette), from views that only read: the first call asks
	/// [`Self::poll`] to find it off the UI thread and says
	/// [`Located::Finding`]; the answer is kept, as [`Self::open`]'s is.
	pub fn locate(&self, dir: &Place) -> Located {
		if self.entries.contains_key(dir) {
			return Located::At(dir.clone());
		}
		match self.dirs.get(dir) {
			Some(Dir::Found(Ok(root))) => Located::At(dir.at(root.clone())),
			Some(Dir::Found(Err(error))) => Located::Outside(error.clone()),
			Some(Dir::Finding { .. }) => Located::Finding,
			None => {
				if let Err(error) = self.route(dir.host) {
					return Located::Outside(error);
				}
				let generation = self.generation(dir.host);
				let mut arrivals = self.arrivals.lock();
				let asked = arrivals.iter().any(|arrival| match arrival {
					Arrival::Asked { dir: pending, generation: at } => {
						pending == dir && *at == generation
					},
					Arrival::Found { .. } | Arrival::Created { .. } | Arrival::Trusted { .. } => false,
				});
				if !asked {
					arrivals.push(Arrival::Asked { dir: dir.clone(), generation });
					drop(arrivals);
					stencil_thread::Wake::Later(self.waker.clone()).wake();
				}
				Located::Finding
			},
		}
	}

	/// Forgets that finding the repository holding `dir` failed, so the next
	/// [`Self::open`] or [`Self::locate`] looks again: the user asked again, and
	/// may have made the checkout or settled what git refused since.
	pub fn retry(&mut self, dir: &Place) {
		if matches!(self.dirs.get(dir), Some(Dir::Found(Err(_)))) {
			tracing::debug!(host = dir.host, dir = %dir.root.display(), "finding the repository again");
			self.dirs.remove(dir);
		}
	}

	/// The open repository holding `dir`, as [`Self::open`] found it.
	pub fn holding(&self, dir: &Place) -> Option<&RepoSession> {
		match self.found(dir) {
			Some(Ok(root)) => self.get(&dir.at(root.clone())),
			_ => self.get(dir),
		}
	}

	/// What finding the worktree holding `dir` gave, once it answered.
	fn found(&self, dir: &Place) -> Option<&Found> {
		match self.dirs.get(dir)? {
			Dir::Found(found) => Some(found),
			Dir::Finding { .. } => None,
		}
	}

	/// Finds the worktree holding `dir`, which nothing is known of yet: on
	/// a thread of its own here, through its host's link there;
	/// [`Self::poll`] takes the answer and opens it when `open`. `Err`: the
	/// host cannot find it (kept as the answer).
	fn find(&mut self, dir: &Place, open: bool) -> Result<(), String> {
		tracing::debug!(host = dir.host, dir = %dir.root.display(), "finding the repository");
		let (arrivals, wake) =
			(Arc::clone(&self.arrivals), stencil_thread::Wake::Later(self.waker.clone()));
		let generation = self.generation(dir.host);
		let config = self.settings.git_config();
		let owned = dir.clone();
		let done = move |found: Found| {
			arrivals
				.lock()
				.push(Arrival::Found { dir: owned, generation, found });
			wake.wake();
		};
		let started = match self.route(dir.host) {
			Ok(Route::Link(link)) => {
				link.find(&dir.root, &config.for_remote(), Box::new(done));
				Ok(())
			},
			#[cfg(desktop)]
			Ok(Route::Here) => {
				let path = dir.root.clone();
				stencil_thread::Builder::new("git-find", stencil_thread::Qos::User)
					.spawn(move || done(crate::discover(&path, &config)))
					.map(drop)
					.map_err(|error| {
						tracing::error!(error = %error, "cannot start the repository finder");
						error.to_string()
					})
			},
			Err(error) => Err(error),
		};
		let state = match &started {
			Ok(()) => Dir::Finding { open },
			Err(error) => Dir::Found(Err(error.clone())),
		};
		self.dirs.insert(dir.clone(), state);
		started
	}

	/// Opens the repository at worktree root `root` unless it is open: its
	/// worker here, or through its host's link there (`Err`: none).
	fn start(&mut self, root: &Place) -> Result<(), String> {
		if self.entries.contains_key(root) {
			self.activate(root);
			return Ok(());
		}
		let config = self.settings.git_config();
		let visibility = self.settings.visibility(&self.settings_key(root));
		let mut repo = match self.route(root.host)? {
			Route::Link(link) => RepoSession::with_engine(
				root.clone(),
				link.open(&root.root, config.for_remote(), visibility.clone()),
				visibility,
			),
			#[cfg(desktop)]
			Route::Here => {
				let cache = self.here.as_ref().and_then(|here| here.cache.clone());
				RepoSession::open(root.root.clone(), config, cache, &self.waker, visibility)
			},
		};
		repo.limit = self.settings.commit_limit();
		repo.whitespace = self.settings.diff_whitespace;
		self.entries.insert(root.clone(), Entry {
			repo,
			auto_fetch: Instant::now(),
			idle_since: None,
			active: false,
			refreshed: Instant::now(),
			asks: HashMap::new(),
		});
		tracing::info!(
			host = root.host,
			root = %root.root.display(),
			repositories = self.entries.len(),
			"repository opened"
		);
		self.touch();
		Ok(())
	}

	/// Reuses a warm repository, refreshing only after it has been hidden
	/// long enough to miss the normal visible polling interval.
	fn activate(&mut self, root: &Place) {
		if let Some(entry) = self.entries.get_mut(root)
			&& let Some(at) = entry.idle_since.take()
			&& at.elapsed() >= REACTIVATE_STALE
		{
			entry.repo.refresh();
			entry.refreshed = Instant::now();
		}
	}

	/// Names the repositories visible now. A recent reactivation needs no
	/// status job; older state refreshes once. Only these auto-fetch.
	pub fn set_active(&mut self, roots: &[Place]) {
		self.set_active_at(roots, Instant::now());
	}

	fn set_active_at(&mut self, roots: &[Place], now: Instant) {
		for (root, entry) in &mut self.entries {
			let active = roots.contains(root);
			if active && !entry.active && now >= entry.refreshed + REACTIVATE_STALE {
				entry.repo.refresh();
				entry.refreshed = now;
			}
			entry.active = active;
		}
	}

	/// The repository at `root`, when open.
	pub fn get(&self, root: &Place) -> Option<&RepoSession> {
		self.entries.get(root).map(|e| &e.repo)
	}

	/// The repository at `root`, mutably, when open.
	pub fn get_mut(&mut self, root: &Place) -> Option<&mut RepoSession> {
		self.entries.get_mut(root).map(|e| &mut e.repo)
	}

	/// The repository at `root` (if open) and the notifications, borrowed
	/// together.
	pub fn split(&mut self, root: &Place) -> (Option<&mut RepoSession>, &mut Notes) {
		(self.entries.get_mut(root).map(|e| &mut e.repo), &mut self.notes)
	}

	/// Runs `f` on the repository at `root` (when open) and the
	/// notifications.
	pub fn with(&mut self, root: &Place, f: impl FnOnce(&mut RepoSession, &mut Notes)) {
		if let (Some(repo), notes) = self.split(root) {
			f(repo, notes);
		}
	}

	/// The open repositories' places, sorted.
	pub fn roots(&self) -> impl Iterator<Item = &Place> {
		self.entries.keys()
	}

	/// Keeps used repositories and a bounded, short-lived warm set.
	/// Hidden repositories are not auto-fetched; polling evicts them even
	/// when no view renders again.
	pub fn retain(&mut self, keep: impl Fn(&Place) -> bool) {
		self.retain_at(keep, Instant::now());
	}

	fn retain_at(&mut self, keep: impl Fn(&Place) -> bool, now: Instant) {
		for (root, entry) in &mut self.entries {
			if keep(root) {
				entry.idle_since = None;
			} else {
				entry.idle_since.get_or_insert(now);
			}
		}
		self.evict(now);
	}

	fn evict(&mut self, now: Instant) {
		let before = self.entries.len();
		self.entries.retain(|root, entry| {
			let kept =
				entry.idle_since.is_none_or(|at| now < at + WARM_GRACE) || entry.repo.has_unsaved();
			if !kept {
				tracing::info!(host = root.host, root = %root.root.display(), "repository closed");
			}
			kept
		});
		let idle = self
			.entries
			.values()
			.filter(|entry| entry.idle_since.is_some() && !entry.repo.has_unsaved())
			.count();
		for _ in WARM_KEEP..idle {
			let root = self
				.entries
				.iter()
				.filter(|(_, entry)| !entry.repo.has_unsaved())
				.filter_map(|(root, entry)| entry.idle_since.map(|at| (at, root)))
				.min()
				.map(|(_, root)| root.clone())
				.expect("an excess warm repository");
			self.entries.remove(&root);
			tracing::info!(host = root.host, root = %root.root.display(), "repository closed");
		}
		if self.entries.len() != before {
			self.touch();
		}
	}

	// -------------------------------------------------------- init & clone

	/// Creates a repository in `dir` (made if missing, on its host) on the
	/// default branch from the settings; [`Self::poll`] opens it.
	pub fn init(&mut self, dir: Place) {
		let branch = self.settings.default_branch_name.clone();
		tracing::debug!(host = dir.host, dir = %dir.root.display(), "creating a repository");
		self.creating =
			Some(tr!("repo.creating", path = stencil_i18n::Arg::display(&dir.root.display())));
		self.create(dir.host, Create::Init { dir: dir.root, branch });
	}

	/// Clones `url` into `dest` (on its host); [`Self::poll`] opens it.
	pub fn clone_repo(&mut self, url: String, dest: Place) {
		self.clone_repo_with_depth(url, dest, None);
	}

	/// Clones `url` into `dest` (on its host), optionally as a shallow clone
	/// with `--depth`; [`Self::poll`] opens it.
	pub fn clone_repo_with_depth(&mut self, url: String, dest: Place, depth: Option<u32>) {
		tracing::debug!(
			host = dest.host,
			dest = %dest.root.display(),
			depth = ?depth,
			"cloning a repository"
		);
		self.creating = Some(tr!("repo.cloning", url = &url));
		self.create(dest.host, Create::Clone { url, dest: dest.root, depth });
	}

	/// Creates a repository on host `host`: on a thread of its own here,
	/// through its host's link there; [`Self::poll`] takes the answer.
	fn create(&mut self, host: u8, how: Create) {
		let (arrivals, wake) =
			(Arc::clone(&self.arrivals), stencil_thread::Wake::Later(self.waker.clone()));
		let config = self.settings.git_config();
		let done = move |found: Found| {
			arrivals.lock().push(Arrival::Created { host, found });
			wake.wake();
		};
		let failed = match self.route(host) {
			Ok(Route::Link(link)) => {
				link.create(how, &config.for_remote(), Box::new(done));
				None
			},
			#[cfg(desktop)]
			Ok(Route::Here) => stencil_thread::Builder::new("git-create", stencil_thread::Qos::User)
				.spawn(move || {
					let found = {
						let _span = tracing::debug_span!("clone_or_init").entered();
						how.run(&config)
					};
					if let Err(error) = &found {
						tracing::warn!(error = %crate::redact(error), "clone or init failed");
					}
					done(found);
				})
				.map_err(|error| {
					tracing::error!(error = %error, "cannot start the clone thread");
					error.to_string()
				})
				.err(),
			Err(error) => Some(error),
		};
		if let Some(error) = failed {
			self.creating = None;
			self
				.notes
				.push(Level::Error, tr!("repo.create-failed"), error);
		}
		self.touch();
	}

	// ------------------------------------------------------------- avatars

	/// Asks host `host` for `email`'s avatar (`github`: the `(owner, repo)`
	/// of the followed repository's github.com remote): fetched in process
	/// when its repositories run here, through its link otherwise;
	/// [`Self::avatars`] takes what arrived. Hosts with neither give none.
	pub fn avatar(&self, host: u8, email: &str, github: Option<(String, String)>) {
		if let Some(Linked { link: Some(link), .. }) = self.links.get(&host) {
			link.avatar(email, github);
		} else {
			#[cfg(desktop)]
			if self.runs_here(host)
				&& let Some(here) = &self.here
			{
				let (cache, wake) =
					(here.cache.clone(), stencil_thread::Wake::Later(self.waker.clone()));
				here
					.avatars
					.lock()
					.get_or_insert_with(|| Avatars::new(cache, wake))
					.request(email, github);
			}
		}
	}

	/// Allows `email` to be requested again on `host` after its UI texture was
	/// evicted.
	pub fn forget_avatar(&self, host: u8, email: &str) {
		if let Some(Linked { link: Some(link), .. }) = self.links.get(&host) {
			link.forget_avatar(email);
		} else {
			#[cfg(desktop)]
			if self.runs_here(host)
				&& let Some(here) = &self.here
				&& let Some(avatars) = here.avatars.lock().as_mut()
			{
				avatars.forget(email);
			}
		}
	}

	/// Allows all avatars to be requested again across every host (after
	/// memory pressure clears UI textures).
	pub fn forget_avatars(&self) {
		for linked in self.links.values() {
			if let Some(link) = &linked.link {
				link.forget_avatars();
			}
		}
		#[cfg(desktop)]
		if let Some(here) = &self.here
			&& let Some(avatars) = here.avatars.lock().as_mut()
		{
			avatars.forget_all();
		}
	}

	/// Takes every avatar that arrived since the last call, from every host,
	/// by email as asked.
	pub fn avatars(&self) -> Vec<(String, Avatar)> {
		let linked = self
			.links
			.values()
			.filter_map(|linked| linked.link.as_ref())
			.flat_map(|link| link.avatars());
		#[cfg(desktop)]
		let here = self
			.here
			.as_ref()
			.map_or_default(|here| here.avatars.lock().as_ref().map_or_default(Avatars::drain));
		#[cfg(not(desktop))]
		let here = Vec::new();
		linked.chain(here).collect()
	}

	// ------------------------------------------------------------- git ops

	/// Runs `op` in the repository at `root`.
	pub fn run(&mut self, root: &Place, op: Op) {
		self.with(root, |repo, notes| repo.run(op, notes));
	}

	/// Retries `op` once in `root` with ephemeral credentials or passphrase.
	pub fn run_with_auth(&mut self, root: &Place, op: Op, auth: AuthInput) {
		self.with(root, |repo, notes| repo.run_with_auth(op, auth, notes));
	}

	/// Takes the next pending interactive auth or passphrase prompt across open
	/// repositories, leaving any other repositories' prompts queued for later.
	pub fn take_next_auth_prompt(&mut self) -> Option<(Place, AuthPrompt)> {
		for (place, entry) in &mut self.entries {
			if let Some(prompt) = entry.repo.take_auth_prompt() {
				return Some((place.clone(), prompt));
			}
		}
		None
	}

	/// Takes the next pending non-fast-forward push rejection across open
	/// repositories, leaving any others queued for later.
	pub fn take_next_push_rejected(&mut self) -> Option<(Place, PushRejected)> {
		for (place, entry) in &mut self.entries {
			if let Some(rejected) = entry.repo.take_push_rejected() {
				return Some((place.clone(), rejected));
			}
		}
		None
	}

	/// Adds `safe_path` to git's global `safe.directory` configuration on a
	/// background thread and immediately reloads or opens `dir`.
	pub fn trust_repository(&mut self, dir: &Place, safe_path: PathBuf, open_block: bool) {
		#[cfg(desktop)]
		if self.runs_here(dir.host) {
			let (arrivals, wake) =
				(Arc::clone(&self.arrivals), stencil_thread::Wake::Later(self.waker.clone()));
			let config = self.settings.git_config();
			let owned = dir.clone();
			let started =
				stencil_thread::Builder::new("git-trust", stencil_thread::Qos::User).spawn(move || {
					let result = crate::ops::trust_repository(&config, &safe_path)
						.map_err(|error| error.to_string())
						.and_then(|()| {
							if open_block {
								crate::discover(&owned.root, &config).map(Some)
							} else {
								Ok(None)
							}
						});
					arrivals
						.lock()
						.push(Arrival::Trusted { dir: owned, open_block, result });
					wake.wake();
				});
			if let Err(error) = started {
				tracing::error!(error = %error, "cannot start the repository trust thread");
				self
					.notes
					.push(Level::Error, tr!("repo.trust-failed"), error.to_string());
			}
			self.touch();
			return;
		}
		let _ = (dir, safe_path, open_block);
		self.notes.push(
			Level::Error,
			tr!("repo.trust-failed"),
			tr!("error.trust-remote-unsupported"),
		);
		self.touch();
	}

	/// Fetches every remote of `root` (pruning per the settings).
	pub fn fetch(&mut self, root: &Place) {
		let prune = self.settings.auto_prune;
		self.run(root, Op::Fetch { prune });
	}

	/// Pulls `root` with `mode`, or the preferred mode.
	pub fn pull(&mut self, root: &Place, mode: Option<PullMode>) {
		let mode = mode.unwrap_or(self.settings.pull_mode);
		self.run(root, Op::Pull(mode));
	}

	/// Re-reads the repository at `root` (window focus, periodic poll).
	pub fn refresh(&mut self, root: &Place) {
		if let Some(entry) = self.entries.get_mut(root) {
			entry.repo.refresh();
			entry.refreshed = Instant::now();
		}
	}

	/// Explicit refresh, including all linked working trees.
	pub fn reload(&mut self, root: &Place) {
		if let Some(entry) = self.entries.get_mut(root) {
			entry.repo.reload();
			entry.refreshed = Instant::now();
		}
	}

	/// Fetches in every repository whose auto-fetch interval elapsed; true when
	/// at least one repository started a fetch.
	pub fn auto_fetch(&mut self) -> bool {
		let minutes = u64::from(self.settings.auto_fetch_minutes);
		if minutes == 0 {
			return false;
		}
		let prune = self.settings.auto_prune;
		let mut started = false;
		for entry in self.entries.values_mut() {
			let repo = &mut entry.repo;
			if !entry.active
				|| entry.idle_since.is_some()
				|| entry.auto_fetch.elapsed().as_secs() < minutes * 60
				|| !repo.ready
				|| repo.fetch_pending()
			{
				continue;
			}
			entry.auto_fetch = Instant::now();
			tracing::debug!(root = %repo.root.display(), prune, "auto-fetching");
			repo.auto_fetch(prune);
			started = true;
		}
		started
	}

	/// Applies `ws` to every repository's diffs (the host persists it).
	pub fn set_whitespace(&mut self, ws: Whitespace) {
		self.settings.diff_whitespace = ws;
		for entry in self.entries.values_mut() {
			entry.repo.set_whitespace(ws);
		}
		self.touch();
	}

	// ------------------------------------------------------------------ ai

	/// Asks the AI about the selected commit of `root`.
	pub fn ask_ai_commit(&mut self, root: &Place) {
		if let Some(repo) = self.get_mut(root) {
			repo.ask_ai_commit();
		}
	}

	/// Explicitly asks the AI to explain the selected commit of `root`.
	pub fn ask_ai_explain(&mut self, root: &Place) {
		if let Some(repo) = self.get_mut(root) {
			repo.ask_ai_explain();
		}
	}

	/// Asks the AI for a message for the staged changes of `root`.
	pub fn ask_ai_compose(&mut self, root: &Place) {
		self.with(root, |repo, notes| repo.ask_ai_compose(notes));
	}

	/// Asks the AI for a concise stash message for the working-tree changes of
	/// `root`.
	pub fn ask_ai_stash(&mut self, root: &Place) {
		self.with(root, |repo, notes| repo.ask_ai_stash(notes));
	}

	/// Starts AI-assisted staging of `root`'s unstaged changes against
	/// `instruction` ([`crate::ai_stage`]): its host reads the units, its
	/// host's omp judges them.
	pub fn ai_stage(&mut self, root: &Place, instruction: &str) {
		if instruction.trim().is_empty() || self.get(root).is_none() {
			return;
		}
		let ai = self.settings.ai();
		self.with(root, |repo, notes| repo.ai_stage(instruction, ai, notes));
	}

	// ---------------------------------------------------------------- poll

	/// Applies every queued background result: worker events, AI replies,
	/// found worktrees and finished clones/inits (both opened here).
	pub fn poll(&mut self) -> Polled {
		let _span = tracing::trace_span!("repos_poll", repositories = self.entries.len()).entered();
		let quiet = Quiet {
			success: !self.settings.notify_operation_success,
			failure: !self.settings.notify_operation_failure,
		};
		self.evict(Instant::now());
		let notes_before = self.notes.pending();
		let mut polled = Polled::default();
		polled.changed |= self.poll_ai(quiet);
		// A link answering a find at once queues the answer while the request
		// is applied: taken in the same poll.
		loop {
			let arrivals = std::mem::take(&mut *self.arrivals.lock());
			if arrivals.is_empty() {
				break;
			}
			for arrival in arrivals {
				self.arrive(arrival, &mut polled);
			}
		}
		if polled.changed {
			self.touch();
		}
		polled.changed |= self.notes.pending() != notes_before;
		polled
	}

	/// Applies one queued request or result: finds what a view asked about,
	/// keeps what a find gave (opening it when an [`Self::open`] asked), and
	/// opens what a clone or init created.
	fn arrive(&mut self, arrival: Arrival, polled: &mut Polled) {
		match arrival {
			Arrival::Asked { dir, generation } => {
				// Asked through a link replaced since, or known or open already.
				if generation == self.generation(dir.host)
					&& !self.dirs.contains_key(&dir)
					&& !self.entries.contains_key(&dir)
				{
					polled.changed |= self.find(&dir, false).is_err();
				}
			},
			Arrival::Found { dir, generation, mut found } => {
				// Asked through a link replaced since: the new one is asked again.
				if generation != self.generation(dir.host) {
					return;
				}
				if matches!(self.dirs.get(&dir), Some(Dir::Finding { open: true }))
					&& let Ok(root) = &found
					&& let Err(error) = self.start(&dir.at(root.clone()))
				{
					found = Err(error);
				}
				if let Err(error) = &found {
					tracing::debug!(
						host = dir.host,
						dir = %dir.root.display(),
						error = %error,
						"no repository here"
					);
				}
				self.dirs.insert(dir, Dir::Found(found));
				polled.changed = true;
			},
			Arrival::Created { host, found } => {
				self.creating = None;
				match found {
					Ok(root) => {
						let place = Place::new(host, root);
						if let Err(error) = self.start(&place) {
							tracing::warn!(error = %error, "cannot open the created repository");
						}
						self
							.dirs
							.insert(place.clone(), Dir::Found(Ok(place.root.clone())));
						polled.created.push(place);
					},
					Err(error) => {
						self
							.notes
							.push(Level::Error, tr!("repo.create-failed"), error);
					},
				}
				polled.changed = true;
			},
			Arrival::Trusted { dir, open_block, result } => {
				match result {
					Ok(discovered) => {
						self.dirs.remove(&dir);
						if let Some(entry) = self.entries.get_mut(&dir) {
							entry.repo.clear_untrusted();
							entry.repo.reload();
							entry.refreshed = Instant::now();
						} else if let Some(root) = discovered {
							let place = dir.at(root);
							if let Err(error) = self.start(&place) {
								tracing::warn!(error = %error, "cannot open the trusted repository");
							}
							self
								.dirs
								.insert(place.clone(), Dir::Found(Ok(place.root.clone())));
							if open_block {
								polled.created.push(place);
							}
						} else {
							let _ = self.find(&dir, true);
						}
						self
							.notes
							.push(Level::Success, tr!("outcome.trusted-repo"), "");
					},
					Err(error) => {
						self
							.notes
							.push(Level::Error, tr!("repo.trust-failed"), error);
					},
				}
				polled.changed = true;
			},
		}
	}
}

/// One gateway answer: the ticket it settles and the model's reply or error.
type Answer = (u64, Result<Value, String>);

impl Repos {
	/// Applies every repository's worker events and the hosts' AI answers:
	/// commit help a repository asks for goes to its host's gateway, the
	/// answers reach the repository that asked, and AI staging steps. Says
	/// whether a repository changed.
	fn poll_ai(&mut self, quiet: Quiet) -> bool {
		let mut answers: BTreeMap<u8, Vec<Answer>> = BTreeMap::new();
		for (&host, gateway) in &self.gateways {
			if let Ok(gateway) = gateway {
				let drained = gateway.drain();
				if !drained.is_empty() {
					answers.insert(host, drained);
				}
			}
		}
		let mut changed = false;
		for list in answers.values_mut() {
			for entry in self.entries.values_mut() {
				if entry.asks.is_empty() {
					continue;
				}
				let asked: Vec<_> = list
					.extract_if(.., |(ticket, _)| entry.asks.contains_key(ticket))
					.collect();
				for (ticket, answer) in asked {
					if let Some(task) = entry.asks.remove(&ticket) {
						let event = Ai::reply(&task, answer);
						if let AiTask::ResolveConflict { ref path, .. } = task {
							let path = path.clone();
							let res = match event {
								AiEvent::Reply(AiReply::ConflictResolutions(items)) => Ok(items),
								AiEvent::Failed(error) => Err(error),
								AiEvent::Reply(_) => Err(crate::ai::AiError::NoContent.to_string()),
							};
							entry
								.repo
								.apply_ai_conflict_result(Some(ticket), &path, res);
						} else {
							entry.repo.ai_result(ai_state(event));
						}
						changed = true;
					}
				}
			}
		}
		let ai = self.settings.ai();
		for (root, entry) in &mut self.entries {
			let repo = &mut entry.repo;
			let version = repo.version;
			let why_unavailable;
			let gateway: Result<&dyn Gateway, &str> = match self.gateways.get(&root.host) {
				Some(Ok(gateway)) => Ok(&**gateway),
				Some(Err(why)) => Err(why.as_str()),
				None => {
					why_unavailable = tr!("error.no-ai-here");
					Err(why_unavailable.as_ref())
				},
			};
			for patch in repo.poll(&mut self.notes, quiet) {
				let Some(task) = ai_task(repo, patch) else {
					continue;
				};
				match gateway {
					Ok(gateway) => {
						let ticket = self.next_ticket;
						self.next_ticket += 1;
						ai.post(gateway, ticket, &ai.request(&task));
						entry.asks.insert(ticket, task);
					},
					Err(why) => repo.ai_result(AiState::Failed(why.to_owned())),
				}
			}
			if let Some((path, task)) = repo.take_pending_merge_ai() {
				match gateway {
					Ok(gateway) => {
						let ticket = self.next_ticket;
						self.next_ticket += 1;
						repo.set_merge_ai_ticket(&path, ticket);
						ai.post(gateway, ticket, &ai.request(&task));
						entry.asks.insert(ticket, task);
					},
					Err(why) => repo.apply_ai_conflict_result(None, &path, Err(why.to_owned())),
				}
			}
			let canceled = repo.take_canceled();
			for ticket in canceled {
				entry.asks.remove(&ticket);
				if let Ok(gateway) = gateway {
					gateway.cancel(ticket);
				}
			}
			let mut none = Vec::new();
			let host_answers = answers.get_mut(&root.host).unwrap_or(&mut none);
			repo.step_ai_stage(gateway, &mut self.next_ticket, host_answers, &mut self.notes);
			changed |= repo.version != version;
		}
		changed
	}
}

/// The AI panel state an AI answer shows.
fn ai_state(event: AiEvent) -> AiState {
	match event {
		AiEvent::Failed(error) => AiState::Failed(error),
		AiEvent::Reply(AiReply::Explanation(text)) => AiState::Text(text),
		AiEvent::Reply(AiReply::Message { summary, body }) => AiState::Message { summary, body },
		AiEvent::Reply(AiReply::ConflictResolutions(_)) => {
			AiState::Failed(crate::ai::AiError::NoContent.to_string())
		},
	}
}

/// The AI request for a patch the repository asked for: the selected
/// commit's message plus its patch (and, to explain it, the project's
/// `AGENTS.md`), or the staged patch.
fn ai_task(repo: &RepoSession, patch: AiPatch) -> Option<AiTask> {
	let AiPatch { scope, text: patch, agents } = patch;
	let ai = repo.ai.as_ref()?;
	let message = |id: &str| {
		repo.detail.as_ref().filter(|d| d.id == id).map_or_else(
			|| {
				let subject = repo
					.snap
					.commits
					.iter()
					.find(|c| c.id == id)
					.map(|c| c.subject.clone());
				(subject.unwrap_or_default(), String::new())
			},
			|d| (d.subject.clone(), d.body.clone()),
		)
	};
	match (ai.task, &scope) {
		(AiAsk::Explain, Scope::Commit(id)) => {
			let (subject, body) = message(id);
			Some(AiTask::Explain { subject, body, patch, agents })
		},
		(AiAsk::Recompose, Scope::Commit(id)) => {
			let (subject, body) = message(id);
			Some(AiTask::Recompose { subject, body, patch })
		},
		(AiAsk::Compose, Scope::Staged) => Some(AiTask::Compose { patch }),
		(AiAsk::StashMessage, Scope::Unstaged | Scope::Staged) => {
			Some(AiTask::StashMessage { patch })
		},
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use std::{
		process::Command,
		sync::atomic::{AtomicU64, Ordering},
	};

	use super::*;

	struct Checkouts(PathBuf);

	impl Checkouts {
		fn new() -> Self {
			static NEXT: AtomicU64 = AtomicU64::new(0);
			let path = std::env::temp_dir().join(format!(
				"stencil-repos-warm-{}-{}",
				std::process::id(),
				NEXT.fetch_add(1, Ordering::Relaxed)
			));
			std::fs::create_dir_all(&path).unwrap();
			Self(path)
		}

		fn add(&self, name: &str) -> Place {
			let path = self.0.join(name);
			std::fs::create_dir_all(&path).unwrap();
			assert!(
				Command::new("git")
					.current_dir(&path)
					.args(["init", "-q"])
					.status()
					.unwrap()
					.success()
			);
			Place::local(path)
		}
	}

	impl Drop for Checkouts {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// Repositories this machine runs in process, caching nothing.
	fn repos() -> Repos {
		let mut repos = Repos::new(&GitSettings::default(), stencil_thread::Later::default());
		repos.run_here(None, || None);
		repos
	}

	#[test]
	fn warm_repository_reuses_session_then_expires() {
		let checkouts = Checkouts::new();
		let root = checkouts.add("a");
		let mut repos = repos();
		repos.start(&root).unwrap();
		repos
			.dirs
			.insert(root.clone(), Dir::Found(Ok(root.root.clone())));
		repos.get_mut(&root).unwrap().limit = 12345;
		let now = Instant::now();
		repos.retain_at(|_| false, now);
		assert_eq!(repos.open(&root), Opening::Open(root.clone()));
		assert_eq!(repos.get(&root).unwrap().limit, 12345, "the existing session must be reused");
		repos.retain_at(|_| false, now);
		repos.evict(now + WARM_GRACE);
		assert!(repos.get(&root).is_none());
		repos.open(&root);
		assert_ne!(repos.get(&root).unwrap().limit, 12345, "eviction must close the session");
	}

	#[test]
	fn visible_preferences_retention_survives_grace_then_releases_old_focus() {
		let checkouts = Checkouts::new();
		let a = checkouts.add("a");
		let b = checkouts.add("b");
		let mut repos = repos();
		repos.start(&a).unwrap();
		repos.start(&b).unwrap();
		repos.get_mut(&a).unwrap().limit = 12345;
		let now = Instant::now();
		repos.retain_at(|root| *root == a, now);
		repos.evict(now + WARM_GRACE);
		assert_eq!(repos.get(&a).unwrap().limit, 12345);
		assert!(repos.get(&b).is_none());
		assert!(!repos.entries[&a].active, "preferences must not enable auto-fetch");

		// Focus moves while the page is visible: only the new checkout stays.
		repos.start(&b).unwrap();
		let moved = now + WARM_GRACE;
		repos.retain_at(|root| *root == b, moved);
		repos.evict(moved + WARM_GRACE);
		assert!(repos.get(&a).is_none(), "old focus is not pinned");
		assert!(repos.get(&b).is_some());

		// Closing or leaving the page releases its last checkout too.
		let closed = moved + WARM_GRACE;
		repos.retain_at(|_| false, closed);
		repos.evict(closed + WARM_GRACE);
		assert!(repos.get(&b).is_none());
	}

	#[test]
	fn warm_repository_set_is_bounded_and_visible_polling_stays_active_only() {
		let checkouts = Checkouts::new();
		let roots: Vec<_> = (0..WARM_KEEP + 2)
			.map(|i| checkouts.add(&i.to_string()))
			.collect();
		let mut repos = repos();
		let now = Instant::now();
		for (i, root) in roots.iter().enumerate() {
			repos.start(root).unwrap();
			repos.retain_at(|_| false, now + Duration::from_millis(i as u64));
		}
		assert_eq!(repos.entries.len(), WARM_KEEP);
		assert!(repos.get(&roots[0]).is_none());
		let root = roots.last().unwrap();
		let refreshed = repos.entries[root].refreshed;
		repos.set_active_at(std::slice::from_ref(root), refreshed + Duration::from_millis(1));
		assert_eq!(repos.entries[root].refreshed, refreshed, "rapid activation must not refresh");
		repos.set_active_at(&[], refreshed + Duration::from_millis(2));
		assert!(repos.entries.values().all(|entry| !entry.active));
		let stale = refreshed + REACTIVATE_STALE;
		repos.set_active_at(std::slice::from_ref(root), stale);
		assert_eq!(repos.entries[root].refreshed, stale, "stale reactivation must request status");
		repos.set_active_at(std::slice::from_ref(root), stale + Duration::from_millis(1));
		assert_eq!(repos.entries[root].refreshed, stale, "unchanged visibility must not refresh");
	}

	/// A host whose "remote" git is this machine's: finds answer at once,
	/// engines are local workers.
	struct Loopback;

	impl Link for Loopback {
		fn find(&self, dir: &Path, config: &GitConfig, done: Box<dyn FnOnce(Found) + Send>) {
			done(crate::discover(dir, config));
		}

		fn open(&self, root: &Path, config: GitConfig, visibility: RefVisibility) -> Box<dyn Engine> {
			let repo = crate::Repo { root: root.to_path_buf(), config };
			let limit = crate::worker::DEFAULT_LIMIT;
			Box::new(crate::worker::Worker::spawn(
				repo,
				None,
				limit,
				visibility,
				stencil_thread::Wake::Noop,
			))
		}

		fn create(&self, how: Create, config: &GitConfig, done: Box<dyn FnOnce(Found) + Send>) {
			done(how.run(config));
		}

		fn avatar(&self, _: &str, _: Option<(String, String)>) {}

		fn avatars(&self) -> Vec<(String, Avatar)> {
			Vec::new()
		}
	}

	#[test]
	fn a_repository_created_through_a_link_opens_on_its_host() {
		let checkouts = Checkouts::new();
		let mut repos = Repos::new(&GitSettings::default(), stencil_thread::Later::default());
		repos.set_link(3, Ok(Box::new(Loopback)));
		repos.init(Place::new(3, checkouts.0.join("made")));
		assert!(repos.creating.is_some());
		let polled = repos.poll();
		assert!(repos.creating.is_none());
		let [made] = &polled.created[..] else {
			panic!("one repository created: {polled:?}");
		};
		assert_eq!(made.host, 3, "created on the link's host");
		assert!(made.root.ends_with("made"), "{}", made.root.display());
		assert!(repos.get(made).is_some(), "opened through the link");
	}

	/// Polls until `f` holds (a worker answers on its own thread).
	fn poll_until(repos: &mut Repos, f: impl Fn(&Repos) -> bool) {
		let deadline = Instant::now() + Duration::from_secs(20);
		while !f(repos) {
			assert!(Instant::now() < deadline, "timed out");
			repos.poll();
			std::thread::sleep(Duration::from_millis(5));
		}
	}

	#[test]
	fn a_directory_that_failed_is_found_again_when_asked_again() {
		let checkouts = Checkouts::new();
		let dir = Place::local(checkouts.0.join("later"));
		std::fs::create_dir_all(&dir.root).unwrap();
		let mut repos = repos();
		assert_eq!(repos.open(&dir), Opening::Finding);
		poll_until(&mut repos, |r| r.found(&dir).is_some());
		let Opening::Failed(why) = repos.open(&dir) else {
			panic!("not a repository yet");
		};
		assert!(why.starts_with(&dir.root.display().to_string()), "names the directory: {why}");
		checkouts.add("later");
		assert!(matches!(repos.open(&dir), Opening::Failed(_)), "the answer is kept");
		repos.retry(&dir);
		assert_eq!(repos.open(&dir), Opening::Finding);
		poll_until(&mut repos, |r| r.found(&dir).is_some_and(Result::is_ok));
		assert!(matches!(repos.open(&dir), Opening::Open(_)));
	}

	/// A remote host's repository is found and run through its link, kept
	/// apart from this machine's repository at the same path, and closed
	/// when the host's link goes.
	#[test]
	fn remote_repositories_run_through_their_hosts_link() {
		let checkouts = Checkouts::new();
		let here = checkouts.add("r");
		std::fs::create_dir_all(here.root.join("sub")).unwrap();
		let there = Place::new(3, here.root.join("sub"));
		let mut repos = repos();
		assert_eq!(
			repos.open(&there),
			Opening::Failed(String::from("the host is not connected")),
			"no link yet"
		);
		repos.set_link(3, Ok(Box::new(Loopback)));
		assert_eq!(repos.open(&there), Opening::Finding);
		repos.poll();
		let resolved = std::fs::canonicalize(&here.root).unwrap();
		let opened = repos.open(&there);
		let Opening::Open(found) = opened else {
			panic!("not found: {opened:?}");
		};
		assert_eq!(found.host, 3);
		assert_eq!(std::fs::canonicalize(&found.root).unwrap(), resolved);
		poll_until(&mut repos, |r| r.get(&found).is_some_and(|repo| repo.ready));
		assert_eq!(repos.get(&found).unwrap().host, 3);
		assert!(repos.get(&Place::local(found.root.clone())).is_none(), "hosts stay apart");

		repos.set_link(3, Err(String::from("the host's Tern is too old")));
		assert!(repos.get(&found).is_none(), "the link's repositories close with it");
		assert_eq!(repos.open(&there), Opening::Failed(String::from("the host's Tern is too old")));
	}

	/// Without [`Repos::run_here`] (a browser tab), [`LOCAL`] has no git of
	/// its own: its repositories run through the link set for it.
	#[test]
	fn a_link_on_local_runs_its_repositories_without_run_here() {
		let checkouts = Checkouts::new();
		let here = checkouts.add("r");
		let mut repos = Repos::new(&GitSettings::default(), stencil_thread::Later::default());
		assert_eq!(
			repos.open(&here),
			Opening::Failed(String::from(
				"This device runs git on attached hosts: open the repository on one"
			))
		);
		repos.set_link(LOCAL, Ok(Box::new(Loopback)));
		assert!(repos.linked(LOCAL));
		assert_eq!(repos.open(&here), Opening::Finding);
		repos.poll();
		let opened = repos.open(&here);
		let Opening::Open(found) = opened else {
			panic!("not found: {opened:?}");
		};
		assert_eq!(found.host, LOCAL);
		poll_until(&mut repos, |r| r.get(&found).is_some_and(|repo| repo.ready));
		repos.set_link(LOCAL, Err(String::from("the daemon went away")));
		assert!(repos.get(&found).is_none(), "the link's repositories close with it");
		assert_eq!(repos.open(&here), Opening::Failed(String::from("the daemon went away")));
	}

	/// [`Repos::locate`] finds a directory's worktree and keeps the answer
	/// without opening the repository; a later [`Repos::open`] opens it.
	#[test]
	fn locate_finds_the_worktree_without_opening_it() {
		let checkouts = Checkouts::new();
		let here = checkouts.add("r");
		std::fs::create_dir_all(here.root.join("sub")).unwrap();
		let dir = here.at(here.root.join("sub"));
		let mut repos = repos();
		assert_eq!(repos.locate(&dir), Located::Finding);
		poll_until(&mut repos, |r| r.found(&dir).is_some());
		let Located::At(root) = repos.locate(&dir) else {
			panic!("not located: {:?}", repos.locate(&dir));
		};
		assert_eq!(
			std::fs::canonicalize(&root.root).unwrap(),
			std::fs::canonicalize(&here.root).unwrap()
		);
		assert!(repos.get(&root).is_none(), "locate does not open");
		assert_eq!(repos.roots().count(), 0);
		assert_eq!(repos.open(&dir), Opening::Open(root.clone()));
		assert!(repos.get(&root).is_some());

		let outside = Place::local(checkouts.0.join("plain"));
		std::fs::create_dir_all(&outside.root).unwrap();
		assert_eq!(repos.locate(&outside), Located::Finding);
		poll_until(&mut repos, |r| r.found(&outside).is_some());
		assert!(matches!(repos.locate(&outside), Located::Outside(_)));
	}
}
