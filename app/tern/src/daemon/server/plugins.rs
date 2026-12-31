//! The daemon's plugin host ([`crate::plugins`]): the host halves of this
//! machine's plugins run on [`tern_plugins::host::Runtime`] workers,
//! which never touch the loop's state. The loop hands them lens lines (each
//! pane's screen runs their lenses), block input, pane hooks and lens block
//! events; their outputs come back through [`Note::Plugins`] and are applied
//! here: lens views to the screens and their windows, block output to the
//! block panes' inboxes, effects to windows, saved block state to the panes,
//! and the host halves' widgets to every window (and to each window that
//! joins, after its welcome), on this machine or another.
//!
//! A plugin block is a pane whose program is Lua: a remote terminal whose
//! link reaches its plugin's worker, so windows mirror, scripts read and the
//! state file keeps it like any pane. iOS hosts no plugins: its daemon's
//! panes run the built-in lenses and no block starts there.

#[cfg(hosts)]
use std::{
	collections::{HashMap, VecDeque},
	time::Instant,
};
use std::{path::PathBuf, sync::Arc};

#[cfg(hosts)]
use serde_json::Value;
#[cfg(hosts)]
use stencil_term::{Inbox, Screen, Terminal, surface::SurfaceId};
#[cfg(hosts)]
use tern_plugins::clock::Clock;
#[cfg(hosts)]
use tern_plugins::host::{
	BlockLaunch, HostEvent, Origin, Out, PaneInfo, Reopening, Runtime, SpawnSpec, Target,
};

#[cfg(hosts)]
use super::Note;
use super::{Daemon, Identity, PluginLaunch, Reply, Spawn, state::Opening};
#[cfg(hosts)]
use super::{Pane, attention::Attention, enterable_dir, expand_home};
use crate::settings::Settings;
#[cfg(hosts)]
use crate::{plugins, profile, session::shell_events::HandleTracker};

/// One remote link can have overlapping transports during reconnect. Use
/// its first daemon connection number as the block's opaque receipt key.
#[cfg(hosts)]
struct UiWriter {
	id:     u64,
	actor:  crate::daemon::identity::Actor,
	window: String,
	nonce:  u64,
}

#[cfg(hosts)]
impl UiWriter {
	fn matches(&self, client: &super::Client, nonce: u64) -> bool {
		let hop = client.conn.identity.acting();
		self.nonce == nonce
			&& self.window == client.key.window
			&& self.actor.principal == hop.principal
			&& self.actor.method == hop.method
			&& self.actor.user == hop.user
	}
}

#[cfg(hosts)]
#[derive(Default)]
pub(super) struct UiWriters {
	live:     HashMap<u64, Arc<UiWriter>>,
	detached: VecDeque<Arc<UiWriter>>,
}

#[cfg(hosts)]
impl UiWriters {
	/// Bind once per transport. Only the first tracked event needs to look
	/// for an earlier transport with the same verified actor, key and nonce.
	fn bind(&mut self, conn: u64, client: &super::Client, nonce: u64) -> Option<u64> {
		if let Some(link) = self.live.get(&conn) {
			return link.matches(client, nonce).then_some(link.id);
		}
		let link = self
			.live
			.values()
			.find(|w| w.matches(client, nonce))
			.cloned()
			.or_else(|| {
				let at = self
					.detached
					.iter()
					.rposition(|w| w.matches(client, nonce))?;
				self.detached.remove(at)
			})
			.unwrap_or_else(|| {
				Arc::new(UiWriter {
					id: conn,
					actor: client.conn.identity.actor(),
					window: client.key.window.clone(),
					nonce,
				})
			});
		let id = link.id;
		self.live.insert(conn, link);
		Some(id)
	}

	/// Only a link's last departing transport parks it. Evict the oldest
	/// detached link, never one with a live connection.
	pub(super) fn leave(&mut self, conn: u64) -> Option<u64> {
		const MAX_DETACHED: usize = 1024;
		let link = self.live.remove(&conn)?;
		if Arc::strong_count(&link) == 1 {
			self.detached.push_back(link);
			if self.detached.len() > MAX_DETACHED {
				return self.detached.pop_front().map(|old| old.id);
			}
		}
		None
	}
}

/// A pane event for the plugins' host hooks (`tern.on`).
#[cfg_attr(not(hosts), expect(dead_code, reason = "no plugins run in this process here"))]
pub(super) enum Hook {
	/// A shell command began (`command_started`).
	Started {
		/// The command line.
		line: String,
		/// The shell's working directory.
		cwd:  Option<String>,
	},
	/// A shell command ended (`command_finished`).
	Finished {
		/// The command line.
		line:    String,
		/// Its exit status.
		status:  i32,
		/// How long it ran.
		took_ms: u64,
	},
	/// The working directory changed (`cwd`).
	Cwd(String),
	/// The title changed (`title`).
	Title(String),
	/// The program exited (`pane_exited`).
	Exited(i32),
}

/// Catalog `json` as a window at protocol `version` reads it: below
/// [`super::wire::LARGE_UI_LEVEL`] its plugins with an entry over the older
/// limit, and below [`super::wire::NAMED_UI_LEVEL`] those with named UI
/// entries, arrive failed with the reason, never silently without their UI
/// nor with one that makes the window refuse the catalog.
pub(super) fn catalog_for(json: String, version: u32) -> String {
	if version >= super::wire::LARGE_UI_LEVEL {
		return json;
	}
	match tern_plugins::catalog::Catalog::from_json(&json) {
		Ok(catalog) => {
			let old = catalog.before_large_ui();
			if version >= super::wire::NAMED_UI_LEVEL {
				old
			} else {
				old.before_named_ui()
			}
			.to_json()
		},
		Err(_) => json,
	}
}

/// Which reading of the catalog [`catalog_for`] gives a window at
/// `version`: windows with the same one share a frame.
fn catalog_reading(version: u32) -> usize {
	usize::from(version >= super::wire::NAMED_UI_LEVEL)
		+ usize::from(version >= super::wire::LARGE_UI_LEVEL)
}

/// Why a block pane of kind `kind` cannot start.
fn no_block(kind: &str) -> String {
	format!("no block type {kind} on this host")
}

impl Daemon {
	/// Starts the plugins `settings` allow, waking the loop with
	/// [`Note::Plugins`] when they have something for it; none without a
	/// config directory.
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			clippy::needless_pass_by_ref_mut,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn load_plugins(&mut self, settings: &Settings) {
		#[cfg(hosts)]
		{
			let Some(paths) = plugins::paths() else {
				return;
			};
			let notes = Arc::clone(&self.notes);
			let wake = stencil_thread::Wake::new(move || {
				let _ = notes.send(Note::Plugins);
			});
			let switches = plugins::switches(settings);
			let clock = Clock::default();
			let locale = self
				.hubs
				.plugin_locale
				.clone()
				.unwrap_or_else(stencil_i18n::active_locale);
			let runtime =
				stencil_i18n::with_locale(locale, || Runtime::load(paths, switches, wake, clock));
			// Browser VMs lease from the same providers and approvals as
			// native windows do.
			runtime.set_approvals(settings.plugin_grants.clone());
			runtime.set_broker(crate::caps::daemon::broker(
				Arc::clone(&self.hubs.boards),
				Arc::clone(&self.hubs.viewers),
			));
			self.hubs.plugins = Some(runtime);
		}
		#[cfg(not(hosts))]
		let _ = settings;
	}

	/// Applies window `from`'s resolved locale to current and future host
	/// plugins. As with surface settings, another machine's window cannot
	/// override the locale while a local window is attached.
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::unused_self,
			clippy::needless_pass_by_ref_mut,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn set_plugin_locale(&mut self, from: u64, locale: stencil_i18n::Locale) {
		#[cfg(hosts)]
		{
			let window = self
				.clients
				.get(&from)
				.is_some_and(|c| c.conn.kind.is_window() && !c.key.closed);
			if !window || !self.sets_looks(from) || self.hubs.plugin_locale.as_ref() == Some(&locale) {
				return;
			}
			if let Some(plugins) = &self.hubs.plugins {
				plugins.set_locale(locale.clone());
			}
			self.hubs.plugin_locale = Some(locale);
		}
		#[cfg(not(hosts))]
		let _ = (from, locale);
	}

	/// Stops every plugin (at the loop's end, before a handoff) and applies
	/// what they left, so their blocks' last saved state is kept.
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			clippy::needless_pass_by_ref_mut,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn stop_plugins(&mut self) {
		#[cfg(hosts)]
		if let Some(plugins) = &mut self.hubs.plugins {
			plugins.stop();
			self.plugins_ready();
		}
	}

	/// Starts the plugins again after [`Daemon::stop_plugins`] (a handoff
	/// that failed): running blocks resume from their saved state.
	#[cfg(unix)]
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			clippy::needless_pass_by_ref_mut,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn restart_plugins(&mut self) {
		#[cfg(hosts)]
		if let Some(plugins) = &mut self.hubs.plugins {
			plugins.reload(plugins::switches(&Settings::load()));
		}
	}

	/// The lenses of pane `pane`'s screen: the plugins' claims run on their
	/// workers, the rest are Tern's built-in lenses but those turned off.
	pub(super) fn lenses_for(&self, pane: u64) -> Arc<dyn stencil_term::Lenses> {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			return plugins.lenses_for(pane, self.defaults.lenses.clone());
		}
		let _ = pane;
		Arc::new(self.defaults.lenses.clone())
	}

	/// Lenses with the plugins' claims that run nothing (scratch screens a
	/// restore reads saved panes into).
	pub(super) fn mirror_lenses(&self) -> Arc<dyn stencil_term::Lenses> {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			return tern_plugins::lens::Lenses::mirror(plugins.rules(), self.defaults.lenses.clone());
		}
		Arc::new(self.defaults.lenses.clone())
	}

	/// The plugin catalog windows are welcomed with (JSON); `None` without
	/// plugins.
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn catalog_json(&self) -> Option<String> {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			return Some(plugins.catalog_json());
		}
		None
	}

	/// Starts plugin block `launch` as pane `spawn.pane` of window key
	/// `window`, on behalf of `identity`: a remote terminal over the block's
	/// link, at `spawn`'s size, starting blank.
	///
	/// # Errors
	/// `no block type KIND on this host` when no plugin here defines it.
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::unused_self,
			clippy::needless_pass_by_ref_mut,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn start_block(
		&mut self,
		spawn: &Spawn,
		launch: &PluginLaunch,
		identity: Identity,
		window: String,
	) -> Result<(), String> {
		#[cfg(hosts)]
		{
			let Some(plugins) = &self.hubs.plugins else {
				return Err(no_block(&launch.kind));
			};
			let cwd = Some(expand_home(&spawn.cwd))
				.filter(|dir| enterable_dir(dir))
				.unwrap_or_else(crate::session::home_dir);
			let block = BlockLaunch {
				kind:  launch.kind.clone(),
				args:  launch.args.clone(),
				state: launch.state.clone(),
				cwd:   Some(cwd.to_string_lossy().into_owned()),
			};
			let mut panes = self.pane_infos();
			panes.push(PaneInfo {
				pane:    spawn.pane,
				cwd:     block.cwd.clone(),
				program: launch.kind.clone(),
				title:   String::new(),
				busy:    false,
			});
			plugins.set_panes(panes);
			let link = plugins
				.start_block(spawn.pane, &block, spawn.cols, spawn.rows)
				.inspect_err(|_| self.sync_panes())?;
			let config = profile::daemon_config(
				spawn
					.theme
					.as_deref()
					.copied()
					.unwrap_or(self.defaults.looks.theme),
				self.defaults.looks.scrollback,
				plugins.lenses_for(spawn.pane, self.defaults.lenses.clone()),
			);
			let mut screen = Screen::with_config(spawn.cols, spawn.rows, config);
			self.dress(&mut screen);
			screen.set_block_surfaces(true);
			let inbox = Inbox::new();
			let term = Terminal::remote(screen, link, &inbox);
			tracing::debug!(id = spawn.pane, kind = %launch.kind, "plugin block started");
			let (instance, seq, sent) = self.numbered(spawn.pane);
			self.panes.insert(spawn.pane, Pane {
				term,
				open: true,
				exited: None,
				identity,
				cwd,
				program: launch.kind.clone(),
				pixels: (0, 0),
				args: launch.args.clone(),
				keep_open: spawn.keep_open,
				prompt: None,
				wrote_at: Instant::now(),
				last_input_at: Instant::now(),
				typist: None,
				completion: None,
				window,
				handles: HandleTracker::new(),
				resume: Vec::new(),
				resume_file: None,
				typed: None,
				plugin: Some(launch.clone()),
				limits: None,
				inbox: Some(inbox),
				running: None,
				cut_off: None,
				moved_to: None,
				tmux: super::FollowedTmux::default(),
				password: None,
				shadow: None,
				cc: None,
				seq,
				sent,
				attention: Attention::new(),
				state_dirty: true,
				persisted: false,
				sleep: super::Sleep::Awake,
				keep_awake: false,
				instance,
				last_cpu: None,
				session_env: None,
			});
			self.sync_panes();
			Ok(())
		}
		#[cfg(not(hosts))]
		{
			let _ = (spawn, identity, window);
			Err(no_block(&launch.kind))
		}
	}

	/// Runs the plugins' `spawn` filters on a shell pane about to start
	/// `program` with `args` in `cwd`, `env` set over its environment, and
	/// applies what they return (a directory that is not one is ignored).
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn filter_spawn(
		&self,
		program: &mut String,
		args: &mut Vec<String>,
		cwd: &mut PathBuf,
		env: &mut Vec<(String, String)>,
	) {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			let mut spec = SpawnSpec {
				program: std::mem::take(program),
				args:    std::mem::take(args),
				cwd:     Some(cwd.to_string_lossy().into_owned()),
				env:     std::mem::take(env),
			};
			plugins.filter_spawn(&mut spec);
			*program = spec.program;
			*args = spec.args;
			*env = spec.env;
			if let Some(dir) = spec.cwd.map(|dir| expand_home(&dir))
				&& enterable_dir(&dir)
			{
				*cwd = dir;
			}
		}
		#[cfg(not(hosts))]
		let _ = (program, args, cwd, env);
	}

	/// Whether a plugin has a `reopen` filter ([`Self::filter_reopen`]).
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn reopen_hooked(&self) -> bool {
		#[cfg(hosts)]
		let hooked = self
			.hubs
			.plugins
			.as_ref()
			.is_some_and(|plugins| plugins.filters_reopen());
		#[cfg(not(hosts))]
		let hooked = false;
		hooked
	}

	/// What the plugins' `reopen` filters open `opening` with in place of
	/// its command: the chat pane `pane` ran in `shell` (empty: this
	/// machine's), opening in `cwd`, its shell running command line `line`.
	/// `None` keeps Tern's command (and without plugins).
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn filter_reopen(
		&self,
		pane: u64,
		cwd: &str,
		shell: &str,
		line: Option<&str>,
		opening: Opening<'_>,
	) -> Option<String> {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			let shell = if shell.is_empty() {
				profile::shell()
			} else {
				shell
			};
			let mut reopening = Reopening {
				pane,
				cwd: cwd.to_owned(),
				shell: shell.to_owned(),
				agent: opening.handle.agent(),
				session: opening.handle.text().to_owned(),
				how: opening.reopen.name(),
				command: opening.command.to_owned(),
				line: line.map(str::to_owned),
			};
			plugins.filter_reopen(&mut reopening);
			return (reopening.command != opening.command).then_some(reopening.command);
		}
		#[cfg(not(hosts))]
		let _ =
			(pane, cwd, shell, line, opening.handle.agent(), opening.reopen.name(), opening.command);
		None
	}

	/// Tells the plugins' hooks pane `pane`'s `hook`.
	#[cfg_attr(
		not(hosts),
		expect(clippy::unused_self, reason = "no plugins run in this process here")
	)]
	pub(super) fn hook(&self, pane: u64, hook: Hook) {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			plugins.hook(match hook {
				Hook::Started { line, cwd } => HostEvent::CommandStarted { pane, line, cwd },
				Hook::Finished { line, status, took_ms } => {
					HostEvent::CommandFinished { pane, line, status, took_ms }
				},
				Hook::Cwd(path) => HostEvent::Cwd { pane, path },
				Hook::Title(title) => HostEvent::Title { pane, title },
				Hook::Exited(status) => HostEvent::PaneExited { pane, status },
			});
		}
		#[cfg(not(hosts))]
		let _ = (pane, hook);
	}

	/// Tells the plugins which panes run (`tern.pane.list()`): every pane
	/// whose program has not exited.
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn sync_panes(&self) {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			plugins.set_panes(self.pane_infos());
		}
	}

	/// Every pane whose program has not exited, as `tern.pane.list()` shows it
	/// (no mirror of a tmux pane: the user's pane runs tmux).
	#[cfg(hosts)]
	fn pane_infos(&self) -> Vec<PaneInfo> {
		self
			.panes
			.iter()
			.filter(|(_, p)| p.exited.is_none() && p.shadow.is_none())
			.map(|(&pane, p)| PaneInfo {
				pane,
				cwd: Some(p.dir().to_string_lossy().into_owned()),
				program: p.program.clone(),
				title: p.title().to_owned(),
				busy: p.running.is_some(),
			})
			.collect()
	}

	/// Client `from`'s [`Request::PluginReload`](super::Request::PluginReload)
	/// `id`: the settings read again and plugin `plugin` reloaded (empty:
	/// every plugin), the catalog to it as the answer and to every window
	/// as the broadcast (id 0), which reloads the same in them.
	pub(super) fn reload_plugins(&mut self, from: u64, id: u64, plugin: &str) {
		let catalog = self.reload_catalog(plugin);
		tracing::info!(id, plugin, "plugins reloaded");
		let version = self.clients.get(&from).map_or(0, |c| c.conn.version);
		let answer = catalog_for(catalog.clone(), version);
		self.send(from, &Reply::Plugins { id, catalog: answer, plugin: plugin.to_owned() });
		self.tell_windows_catalog(catalog, plugin);
	}

	/// Sends every welcomed window the catalog (broadcast id 0) as its
	/// level reads it ([`catalog_for`]).
	pub(super) fn tell_windows_catalog(&self, catalog: String, plugin: &str) {
		let mut frames: [Option<Option<bytes::Bytes>>; 3] = [None, None, None];
		for client in self.clients.values() {
			if !(client.conn.ready && client.conn.kind.is_window()) {
				continue;
			}
			let frame = frames[catalog_reading(client.conn.version)].get_or_insert_with(|| {
				let catalog = catalog_for(catalog.clone(), client.conn.version);
				super::framed(&Reply::Plugins { id: 0, catalog, plugin: plugin.to_owned() })
			});
			if let Some(frame) = frame {
				let _ = client.conn.tx.send(frame.clone());
			}
		}
	}

	/// The plugin switches changed on disk (a window edited this machine's
	/// host preferences): every plugin reloads under them, and every window
	/// hears the catalog (the broadcast of [`Self::reload_plugins`]).
	pub(super) fn reload_plugins_everywhere(&mut self) {
		let catalog = self.reload_catalog("");
		self.tell_windows_catalog(catalog, "");
	}

	/// Reloads plugin `plugin` (empty: every plugin) under the settings as
	/// saved; the catalog after.
	#[cfg_attr(
		not(hosts),
		expect(clippy::needless_pass_by_ref_mut, reason = "no plugins run in this process here")
	)]
	fn reload_catalog(&mut self, plugin: &str) -> String {
		let settings = Settings::load();
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			plugins.set_approvals(settings.plugin_grants.clone());
		}
		#[cfg(hosts)]
		match &mut self.hubs.plugins {
			Some(plugins) if plugin.is_empty() => {
				plugins.reload(plugins::switches(&settings));
			},
			Some(plugins) => {
				plugins.reload_one(plugin, plugins::switches(&settings));
			},
			None => self.load_plugins(&settings),
		}
		#[cfg(not(hosts))]
		let _ = (settings, plugin);
		self
			.catalog_json()
			.unwrap_or_else(|| tern_plugins::catalog::Catalog::default().to_json())
	}

	/// Window `from` said its own settings a plugin UI may read: only a
	/// window's, only the allowed keys, kept until it leaves.
	pub(super) fn viewer_settings(&mut self, from: u64, settings: &str) {
		#[cfg(hosts)]
		{
			if !self
				.clients
				.get(&from)
				.is_some_and(|c| c.conn.ready && c.conn.kind.is_window())
			{
				return;
			}
			let Ok(serde_json::Value::Object(all)) = serde_json::from_str(settings) else {
				return;
			};
			let kept: serde_json::Map<_, _> = all
				.into_iter()
				.filter(|(k, _)| tern_plugins::replica::cap::SETTINGS.contains(&k.as_str()))
				.collect();
			self
				.hubs
				.viewers
				.write()
				.insert(from, serde_json::Value::Object(kept));
		}
		#[cfg(not(hosts))]
		let _ = (from, settings);
	}

	/// Rebuilds each window connection's board blocks from the structures
	/// its window key publishes: the only boards a browser plugin UI's
	/// `board` lease can bind, by pane id.
	#[cfg(hosts)]
	pub(super) fn refresh_board_targets(&self) {
		use std::collections::HashMap;
		let mut by_key: HashMap<&str, HashMap<u64, PathBuf>> = HashMap::new();
		for (key, json) in &self.windows.layouts {
			let Ok(structure) = serde_json::from_str::<crate::session::attach::Structure>(json) else {
				continue;
			};
			let blocks = structure
				.panes
				.into_iter()
				.filter_map(|p| Some((p.id, p.board?.path)).filter(|(_, path)| path.is_absolute()))
				.collect();
			by_key.insert(key.as_str(), blocks);
		}
		let by_conn = self
			.clients
			.iter()
			.filter(|(_, c)| c.conn.ready && c.conn.kind.is_window())
			.filter_map(|(&id, c)| Some((id, by_key.get(c.key.window.as_str())?.clone())))
			.collect();
		*self.hubs.boards.write() = by_conn;
	}

	/// Window `from` asks for directory capability `query` of pane `pane`
	/// for plugin `plugin`'s UI entry `entry`. This daemon owns the pane, so
	/// it decides: a window at [`super::wire::NAMED_UI_LEVEL`] that sees the
	/// pane, a running plugin whose entry declares the name, and this
	/// machine's own approval of it
	/// ([`tern_plugins::replica::cap::authorize`]); the window's checks
	/// (scope, gesture) are not trusted in its stead beyond the gesture it alone
	/// can see. The answer is `Reply::CapAnswer`.
	pub(super) fn cap_call(
		&mut self,
		from: u64,
		ticket: u64,
		plugin: &str,
		entry: &str,
		pane: u64,
		query: &str,
	) {
		let decided = self.cap_authorize(from, plugin, entry, pane, query);
		let (query, dir) = match decided {
			Ok(found) => found,
			Err(error) => {
				self.send(from, &Reply::CapAnswer { ticket, ok: false, value: error });
				return;
			},
		};
		let notes = Arc::clone(&self.notes);
		let spawned =
			stencil_thread::Builder::new("plugin-cap", stencil_thread::Qos::User).spawn(move || {
				let result = crate::caps::io::run(&query, &dir).map(|v| v.to_string());
				notes.send(super::Note::Cap { conn: from, ticket, result });
			});
		if let Err(error) = spawned {
			self.send(from, &Reply::CapAnswer { ticket, ok: false, value: error.to_string() });
		}
	}

	/// What [`Self::cap_call`] allows: the query and the pane's directory.
	fn cap_authorize(
		&self,
		from: u64,
		plugin: &str,
		entry: &str,
		pane: u64,
		query: &str,
	) -> Result<(crate::caps::Query, PathBuf), String> {
		let client = self
			.clients
			.get(&from)
			.filter(|c| {
				c.conn.ready && c.conn.kind.is_window() && c.conn.version >= super::wire::NAMED_UI_LEVEL
			})
			.ok_or("not a window that may ask")?;
		let p = self
			.panes
			.get(&pane)
			.filter(|p| client.key.sees(&p.window))
			.ok_or("no such pane in this window")?;
		let query: crate::caps::Query = serde_json::from_str(query).map_err(|e| e.to_string())?;
		if !query.in_pane_dir() || !query.bounded() {
			return Err("not a directory capability".into());
		}
		#[cfg(hosts)]
		{
			let runtime = self.hubs.plugins.as_ref().ok_or("no plugins run here")?;
			let bundle = runtime
				.catalog()
				.ready()
				.find(|e| e.id == plugin)
				.and_then(|e| e.ui(entry))
				.ok_or("no such plugin UI entry on this host")?;
			let settings = Settings::load();
			let key = tern_plugins::replica::cap::approval_key(plugin, entry);
			let approved = settings
				.plugin_grants
				.get(&key)
				.map_or(&[][..], Vec::as_slice);
			let names = tern_plugins::replica::cap::authorize(&bundle.capabilities, approved);
			let need = query.needs();
			let base = need.strip_suffix(".write").unwrap_or(need);
			if !names.iter().any(|n| n == need) || !names.iter().any(|n| n == base) {
				return Err(format!("{need} is not approved on this host"));
			}
			Ok((query, p.dir().to_path_buf()))
		}
		#[cfg(not(hosts))]
		{
			let _ = (plugin, entry, p);
			Err("no plugins run here".into())
		}
	}

	#[cfg(hosts)]
	fn may_use_ui(&self, from: u64, pane: u64) -> bool {
		self
			.clients
			.get(&from)
			.zip(self.panes.get(&pane))
			.is_some_and(|(c, p)| {
				c.conn.ready
					&& c.conn.kind.is_window()
					&& c.conn.version >= super::wire::PLUGIN_UI_LEVEL
					&& c.key.sees(&p.window)
			})
	}

	#[cfg_attr(
		not(hosts),
		expect(clippy::needless_pass_by_ref_mut, reason = "no local plugin host")
	)]
	pub(super) fn ui_input(
		&mut self,
		from: u64,
		pane: u64,
		input: tern_plugins::replica::UiInput,
		writer: u64,
		sequence: u64,
	) {
		#[cfg(hosts)]
		let accepted = self.may_use_ui(from, pane)
			&& (sequence == 0 || !input.headless)
			&& self.hubs.plugins.as_ref().is_some_and(|rt| {
				let client = &self.clients[&from];
				let handle = if sequence == 0 {
					0
				} else if let Some(id) = self.hubs.ui_writers.bind(from, client, writer) {
					id
				} else {
					return false;
				};
				let origin = Origin { conn: from, window: client.key.window.clone() };
				rt.ui_router()
					.deliver_ui_event(pane, input, Some(origin), handle, sequence)
			});
		#[cfg(not(hosts))]
		let accepted = {
			let _ = (pane, input, writer);
			false
		};
		if sequence != 0 {
			self.send(from, &Reply::PluginUiAck { sequence, accepted });
		}
	}

	pub(super) fn ui_sync(&mut self, from: u64, pane: u64, headless: bool) {
		#[cfg(hosts)]
		if self.may_use_ui(from, pane)
			&& let Some(rt) = &self.hubs.plugins
		{
			if headless {
				rt.ui_subscribe(pane, from);
			} else if let Some(packet) = rt.ui_checkpoint(pane).and_then(|f| f.encode().ok()) {
				self.send(from, &Reply::UiFrame { pane, packet: packet.into() });
			}
		}
		#[cfg(not(hosts))]
		let _ = (from, pane, headless);
	}

	/// Pane `pane`'s lens block `block` heard `event` (JSON) from window
	/// `from`: to the plugin whose lens it shows, with what the block keeps
	/// for a worker that never saw its capture (after a reload or a restart).
	#[cfg_attr(
		not(hosts),
		expect(clippy::unused_self, reason = "no plugins run in this process here")
	)]
	pub(super) fn block_event(&self, from: u64, pane: u64, block: u32, event: String) {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			let seed = SurfaceId::new(block)
				.zip(self.panes.get(&pane))
				.and_then(|(key, p)| p.term.screen().surfaces().get(key))
				.and_then(crate::plugins::lens_seed);
			plugins.lens_event(pane, block, event, seed, self.origin(from));
		}
		#[cfg(not(hosts))]
		let _ = (from, pane, block, event);
	}

	/// Window `from` sent plugin `plugin`'s host half `data` (JSON,
	/// `cx.hosts:send`): to its `message` hooks, which answer
	/// [`Reply::PluginAnswer`] with `ticket` (the runtime's `Out::Answer`); a
	/// plugin that isn't running here is answered at once.
	pub(super) fn plugin_message(&self, from: u64, ticket: u64, plugin: &str, data: String) {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins
			&& plugins.message(plugin, ticket, data, self.origin(from))
		{
			return;
		}
		#[cfg(not(hosts))]
		let _ = data;
		let value = format!("plugin {plugin} isn't running on this host");
		self.send(from, &Reply::PluginAnswer { ticket, ok: false, value });
	}

	/// Window `from` clicked `action`, a button of plugin `plugin`'s widget
	/// card: to the plugin's host half, its effects to that window.
	#[cfg_attr(
		not(hosts),
		expect(clippy::unused_self, reason = "no plugins run in this process here")
	)]
	pub(super) fn widget_action(
		&self,
		from: u64,
		plugin: &str,
		action: tern_plugins::widget::WidgetAction,
	) {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			plugins.widget_action(plugin, action, self.origin(from));
		}
		#[cfg(not(hosts))]
		let _ = (from, plugin, action);
	}

	/// Writes the keys window `from` typed to pane `pane`'s program; a
	/// plugin block hears which window they came from.
	pub(super) fn input(&mut self, from: u64, pane: u64, bytes: &[u8]) {
		#[cfg(hosts)]
		let origin = self.origin(from);
		if self.is_gateway(pane) {
			self.cc_typed(pane, bytes);
			return;
		}
		let Some(p) = self.panes.get_mut(&pane) else {
			return;
		};
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			plugins.set_origin(origin);
			p.input(bytes);
			plugins.set_origin(None);
			return;
		}
		#[cfg(not(hosts))]
		let _ = from;
		p.input(bytes);
	}

	/// Client `from` as the window plugin handlers act in.
	#[cfg(hosts)]
	fn origin(&self, from: u64) -> Option<Origin> {
		self
			.clients
			.get(&from)
			.map(|client| Origin { conn: from, window: client.key.window.clone() })
	}

	/// Sends `reply` to every welcomed window, whatever its key (not
	/// scripts).
	pub(super) fn tell_windows(&self, reply: &Reply) {
		let mut frame = None;
		for client in self.clients.values() {
			if client.conn.ready
				&& client.conn.kind.is_window()
				&& let Some(frame) = frame.get_or_insert_with(|| super::framed(reply))
			{
				let _ = client.conn.tx.send(frame.clone());
			}
		}
	}

	/// Sends `reply` to every welcomed window that sees window key `key`
	/// (not scripts): its own, and those showing every window.
	#[cfg(hosts)]
	fn tell_window_key(&self, key: &str, reply: &Reply) {
		let mut frame = None;
		for client in self.clients.values() {
			if client.conn.ready
				&& client.conn.kind.is_window()
				&& client.key.sees(key)
				&& let Some(frame) = frame.get_or_insert_with(|| super::framed(reply))
			{
				let _ = client.conn.tx.send(frame.clone());
			}
		}
	}

	/// [`Note::Plugins`]: reloads when the plugins directory changed, then
	/// applies what the plugins' workers queued.
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			clippy::needless_pass_by_ref_mut,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn plugins_ready(&mut self) {
		#[cfg(hosts)]
		{
			let Some(plugins) = &mut self.hubs.plugins else {
				return;
			};
			if plugins.stale() && plugins.reload(plugins::switches(&Settings::load())) {
				let catalog = plugins.catalog_json();
				tracing::info!("plugins changed on disk; reloaded");
				self.tell_windows_catalog(catalog, "");
			}
			let outs = self.hubs.plugins.as_ref().map_or_default(Runtime::drain);
			let mut widgets = false;
			let mut output = None;
			for out in outs {
				// Raw metadata and native frames from one pane form one FIFO
				// run. Pump it before a side effect or another pane's output,
				// not between every title, open or frame in the run.
				let next = match &out {
					Out::PaneBytes { pane, .. } | Out::SurfaceFrame { pane, .. } => Some(*pane),
					_ => None,
				};
				if next != output
					&& let Some(pane) = output.take()
				{
					self.flush_plugin_output(pane);
				}
				output = next;
				match out {
					Out::Widgets => widgets = true,
					out => self.apply_out(out),
				}
			}
			if let Some(pane) = output {
				self.flush_plugin_output(pane);
			}
			if widgets {
				self.tell_windows(&self.widgets_reply());
			}
		}
	}

	/// The widgets this machine's plugins' host halves offer the widget bar
	/// now, each with its last render.
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn host_widgets(&self) -> Vec<tern_plugins::widget::HostWidget> {
		#[cfg(hosts)]
		if let Some(plugins) = &self.hubs.plugins {
			return plugins.widgets();
		}
		Vec::new()
	}

	/// The host halves' widgets as windows hear them ([`Reply::Widgets`]).
	pub(super) fn widgets_reply(&self) -> Reply {
		let widgets = serde_json::to_string(&self.host_widgets()).unwrap_or_else(|error| {
			tracing::warn!(error = %error, "cannot encode plugin widgets");
			String::from("[]")
		});
		Reply::Widgets { widgets }
	}

	/// Finish this finite run before broadcasting any effect that followed
	/// it. Unlike a PTY reader, the worker won't wake us for a parse-budget
	/// remainder: it already transferred the entire run into the inbox.
	#[cfg(hosts)]
	fn flush_plugin_output(&mut self, pane: u64) {
		loop {
			self.output(pane);
			if !self.panes.get(&pane).is_some_and(|p| p.term.backlogged()) {
				break;
			}
		}
	}

	/// Applies one plugin output.
	#[cfg(hosts)]
	fn apply_out(&mut self, out: Out) {
		match out {
			Out::LensView { pane, block, view } => {
				let Some((p, key)) = self.panes.get_mut(&pane).zip(SurfaceId::new(block)) else {
					return;
				};
				let json = view.as_ref().map(Value::to_string);
				if p.term.screen_mut().set_lens_view(key, view) {
					p.state_dirty = true;
					self.saves.dirty = true;
					self.tell_pane(pane, &Reply::LensView { pane, block, view: json });
				}
			},
			Out::Copy { conn, text } => {
				// That connection's clipboard alone: never a fallback to the
				// pane's other windows.
				if !self.clients.get(&conn).is_some_and(|c| c.conn.ready) {
					return;
				}
				match serde_json::to_string(&[tern_plugins::effect::Effect::Copy(text)]) {
					Ok(effects) => self.send(conn, &Reply::Effects { effects }),
					Err(error) => tracing::warn!(%error, "cannot encode a plugin copy"),
				}
			},
			Out::UiReplica { pane, conn, frame } => {
				let Some((client, p)) = self.clients.get_mut(&conn).zip(self.panes.get(&pane)) else {
					return;
				};
				if !(client.conn.ready && client.key.sees(&p.window) && client.hears(pane))
					|| client.metered() && client.pane_paused(pane)
				{
					return;
				}
				let packet = match frame.encode() {
					Ok(packet) => packet,
					Err(error) => {
						tracing::warn!(pane,%error,"cannot transmit browser UI");
						return;
					},
				};
				let reply = Reply::UiFrame { pane, packet: packet.into() };
				if client.metered() {
					let sent = super::shared_frame(&reply, super::wire::MAX_FRAME + size_of::<u32>())
						.is_some_and(|bytes| {
							super::LiveReceipts::default().send(
								client,
								pane,
								&reply,
								std::iter::empty(),
								&bytes,
								super::pane_charge(&bytes),
							)
						});
					if sent {
						client.view.flow_mut(pane).prefix_sent = true;
					} else {
						client.view.pause(pane, u64::MAX);
					}
				} else {
					client.send(&reply);
				}
			},
			Out::UiFrame { pane, frame } => match frame.encode() {
				Ok(packet) => {
					self.tell_pane_at(pane, &Reply::UiFrame { pane, packet: packet.into() }, |level| {
						level >= super::wire::PLUGIN_UI_LEVEL
					})
				},
				Err(error) => tracing::warn!(pane,%error,"cannot transmit plugin UI delta"),
			},
			Out::SurfaceFrame { pane, frame } => {
				if let Some(inbox) = self.panes.get(&pane).and_then(|p| p.inbox.as_ref()) {
					inbox.push_surface_frame(frame);
				}
			},
			Out::PaneBytes { pane, bytes } => {
				if let Some(inbox) = self.panes.get(&pane).and_then(|p| p.inbox.as_ref()) {
					inbox.push_bytes(bytes.into());
				}
			},
			// The block's link reports the status; the loop reaps it next.
			Out::PaneExit { pane, status } => tracing::debug!(id = pane, status, "plugin block ended"),
			Out::PaneState { pane, state } => {
				if let Some(p) = self.panes.get_mut(&pane)
					&& let Some(launch) = p.plugin.as_mut()
				{
					launch.state = Some(state);
					p.state_dirty = true;
					self.saves.dirty = true;
				}
			},
			Out::Effects { to, effects } => {
				let effects = match serde_json::to_string(&effects) {
					Ok(json) => json,
					Err(error) => {
						tracing::warn!(error = %error, "cannot encode plugin effects");
						return;
					},
				};
				let reply = Reply::Effects { effects };
				match to {
					Target::Pane(pane) => self.tell_pane(pane, &reply),
					Target::All => self.tell_windows(&reply),
					Target::Client { pane, conn } => {
						if self.clients.contains_key(&conn) {
							self.send(conn, &reply);
						} else if let Some(pane) = pane {
							self.tell_pane(pane, &reply);
						}
					},
					Target::Window { key, .. } => self.tell_window_key(&key, &reply),
				}
			},
			Out::PaneWrite { pane, bytes } => {
				self.pane_input(0, pane, super::Request::Input {
					pane,
					bytes: super::Bytes::from(bytes),
				});
			},
			Out::Widgets => self.tell_windows(&self.widgets_reply()),
			Out::Answer { conn: Some(conn), ticket, result } => {
				let (ok, value) = match result {
					Ok(value) => (true, value),
					Err(why) => (false, why),
				};
				self.send(conn, &Reply::PluginAnswer { ticket, ok, value });
			},
			// For this process's own window, which a daemon has none of.
			Out::Answer { conn: None, .. } => {},
		}
	}
}
