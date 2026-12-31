//! Plugins in the session ([`crate::plugins`]): what each host's plugins
//! offer, their blocks as panes, their lens views and their effects.
//!
//! Every [`Host`](super::hosts::Host) keeps its plugin catalog, from its
//! daemon's welcome and later broadcasts, and the lens claims its mirrored
//! screens share: a replica opens the same lens blocks as the host, which
//! sends their views out of band. A view that arrives before its block's
//! bytes waits ([`PendingView`]) until the block shows, for a while.
//!
//! A plugin block is a pane whose program is Lua ([`PluginPane`]): its host
//! runs it like a program, so the window spawns it (`Spawn.plugin`) and
//! mirrors its screen as any pane's. Without a daemon, this machine's
//! plugins run here ([`Local`]): the window owns a host runtime from its
//! first pane on, feeding it lens captures, block input and pane hooks and
//! applying what it sends back in [`Session::poll`].

#[cfg(desktop)]
use std::collections::HashMap;
#[cfg(desktop)]
use std::path::Path;
use std::{path::PathBuf, sync::Arc, time::Duration};

#[cfg(desktop)]
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use stencil_icons::AnyIcon;
use stencil_kit::ToastLevel;
#[cfg(desktop)]
use stencil_term::{Inbox, Terminal};
use stencil_term::{Screen, SurfaceId, SurfaceMode};
#[cfg(desktop)]
use stencil_thread::{Qos, blocking};
use tern_icons::Icon;
use tern_plugins::{
	catalog::{Catalog, Status},
	effect::Effect,
	widget::HostWidget,
};
#[cfg(desktop)]
use tern_plugins::{
	host::{BlockLaunch, HostEvent, Out, PaneInfo, Runtime, SpawnSpec, Target},
	manifest::Paths,
};
use web_time::Instant;

use super::{
	Axis, LaunchRole, Session, Toast,
	file::Where,
	hosts::{self, HostId},
};
#[cfg(desktop)]
use super::{TabLimits, hosts::LOCAL, profile};

/// A plugin block type the current host offers to create
/// ([`Session::block_offers`]).
pub struct BlockOffer<'a> {
	/// Its kind (`plugin.block`), for [`Session::new_plugin_block`].
	pub kind:   String,
	/// Its title in the active locale.
	pub title:  &'a str,
	/// Its plugin's name in the active locale.
	pub plugin: &'a str,
	/// Its icon, a puzzle piece when it names none Tern can draw.
	pub icon:   AnyIcon,
}

pub(super) struct Replica {
	bundle:    String,
	pub model: tern_plugins::replica::Model,
}

/// How long a lens view waits for its block to show.
const VIEW_WAIT: Duration = Duration::from_secs(5);

/// What a plugin block pane runs: its block type and launch arguments, and
/// how lists name and show it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPane {
	/// The block type, `plugin.block`.
	pub kind:       String,
	/// Its launch arguments.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub args:       Vec<String>,
	/// Its title in the catalog (the pane's title until the block sets one).
	pub title:      String,
	/// Its icon name (`tern_surface::icons::resolve`).
	pub icon:       String,
	/// Its type is declared fullscreen: the block has its tab to itself
	/// ([`super::fullscreen`]; older structures have none).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub fullscreen: bool,
}

/// A plugin block a new pane runs (`launch.block`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginBlock {
	/// The block type, `plugin.block`.
	pub kind: String,
	/// Its launch arguments.
	pub args: Vec<String>,
}

/// A lens view that arrived before its block showed.
#[derive(Debug)]
pub(super) struct PendingView {
	/// The pane.
	pane:  u64,
	/// The block's surface.
	block: u32,
	/// The view.
	view:  Option<Value>,
	/// When it arrived.
	since: Instant,
}

/// This machine's plugins, run in the window while no daemon runs its
/// panes.
#[cfg(desktop)]
pub(super) struct Local {
	/// The host runtime.
	runtime: Runtime,
	/// Where it loaded its plugins from.
	paths:   Option<Paths>,
	/// The output inboxes of the plugin blocks it runs, by pane.
	inboxes: HashMap<u64, Inbox>,
	/// What each plugin block last saved, by pane (a restart resumes it).
	states:  HashMap<u64, String>,
}

/// A local host runtime being loaded without holding up the window.
#[cfg(desktop)]
pub(super) struct LocalLoad {
	/// The new runtime, once its host workers have loaded.
	ready:             flume::Receiver<Local>,
	/// Starts waiting for the runtime, in request order and coalesced by pane.
	pub(super) starts: IndexMap<u64, LocalStart>,
	/// Released after `ready`: results abandoned by the window drop on the
	/// loader.
	_claim:            flume::Sender<()>,
}

/// A pane start deferred until its local plugin filters and lenses are ready.
#[cfg(desktop)]
pub(super) struct LocalStart {
	/// The sandbox to start under.
	pub(super) limits:  Option<TabLimits>,
	/// Whether this starts over a previous program.
	pub(super) replace: bool,
}

impl Session {
	/// Applies the window's resolved locale to its host plugin runtimes.
	/// Local runtimes and daemon connections started later get it on arrival.
	pub fn set_plugin_locale(&mut self, locale: &stencil_i18n::Locale) {
		if self.plugin.locale == *locale {
			return;
		}
		self.plugin.locale.clone_from(locale);
		#[cfg(desktop)]
		if let Some(local) = &self.plugin.local {
			local.runtime.set_locale(locale.clone());
		}
		#[cfg(native)]
		for client in self.clients() {
			client.set_plugin_locale(locale);
		}
	}

	/// The lenses host `host`'s mirrored screens run: its plugins' claims,
	/// then the built-in lenses this window leaves on.
	pub(super) fn host_lenses(&self, host: HostId) -> Arc<dyn stencil_term::Lenses> {
		match self.host(host) {
			Some(h) => Arc::clone(&h.plugins.lenses) as Arc<dyn stencil_term::Lenses>,
			None => Arc::new(self.lenses.clone()),
		}
	}

	/// What a pane running block type `kind` with `args` on host `host`
	/// shows; `None` when no Ready plugin there defines it.
	pub fn plugin_pane(&self, host: HostId, kind: &str, args: Vec<String>) -> Option<PluginPane> {
		if kind == tern_plugins::catalog::CANVAS {
			let machine = self.host(host)?;
			if (host != hosts::LOCAL || machine.link.client.is_some())
				&& !machine.plugins.catalog.canvas
			{
				return None;
			}
			return Some(PluginPane {
				kind: kind.to_owned(),
				args,
				title: stencil_i18n::tr!("cli.session_plugin.canvas").into_owned(),
				icon: String::from("sparkle"),
				fullscreen: false,
			});
		}
		let (_, block) = self.host(host)?.plugins.catalog.block(kind)?;
		Some(PluginPane {
			kind: kind.to_owned(),
			args,
			title: block.localized_title().to_owned(),
			icon: block.icon.clone(),
			fullscreen: block.fullscreen,
		})
	}

	/// The block types the current host's Ready plugins offer to create, in
	/// catalog order, without those declared `palette = false`: the rows of
	/// the palette, the chooser and the phone's New.
	pub fn block_offers(&self) -> impl Iterator<Item = BlockOffer<'_>> {
		self
			.host(self.current_host())
			.into_iter()
			.flat_map(|host| host.plugins.catalog.ready())
			.flat_map(|entry| {
				let offered = entry.blocks.iter().filter(|block| block.palette);
				offered.map(move |block| BlockOffer {
					kind:   format!("{}.{}", entry.id, block.id),
					title:  block.localized_title(),
					plugin: entry.localized_name(),
					icon:   tern_surface::icons::resolve(&block.icon)
						.unwrap_or_else(|| Icon::Puzzle.any()),
				})
			})
	}

	/// Opens a block of plugin type `kind` with `args` on host `host`, in
	/// `cwd` (`None`: where a new pane starts there), placed where `how`
	/// says; it takes focus in that host's last session. A split or `over`
	/// target on another host falls back beside that session's focus, and a
	/// block type declared fullscreen gets a tab of its own whatever `how`
	/// says ([`Self::indivisible`]). `None` when no Ready plugin there
	/// defines `kind`.
	pub fn new_plugin_block(
		&mut self,
		host: HostId,
		kind: &str,
		args: Vec<String>,
		cwd: Option<PathBuf>,
		how: Where,
	) -> Option<u64> {
		let plugin = self.plugin_pane(host, kind, args)?;
		// Inherit from the current block, not the placement target.
		let cwd = cwd.or_else(|| {
			if host != self.current_host() {
				return None;
			}
			Self::inherited_dir(self.focused()?).map(ToOwned::to_owned)
		});
		// Restore the destination host's session before resolving placement.
		self.switch_host(host);
		let focus = self.focus_id();
		let how = if plugin.fullscreen { Where::Tab } else { how };
		// Placement selects the session for Start folder fallback.
		let target = match how {
			Where::Split(target, _) if hosts::host_of(target) == host => {
				if self.on_plane(target) {
					Some(target)
				} else {
					let leaf = self.leaf_under(target);
					(!self.indivisible(leaf)).then_some(leaf)
				}
			},
			Where::Over(target) if hosts::host_of(target) == host && !self.indivisible(target) => self
				.tab_of(target)
				.filter(|&at| self.tabs[at].root.contains(target))
				.map(|_| target),
			_ => None,
		};
		let space = target
			.and_then(|target| self.tab_of(target))
			.map_or(self.space, |at| self.tabs[at].space);
		// A plugin block runs no program to confine.
		let id = self.add_pane_on(space, cwd, None, LaunchRole::Auto, Some(plugin), None);
		match how {
			Where::Tab => self.open_beside(None, id),
			Where::Pip => {
				self.open_pip(id)?;
			},
			Where::Below => self.open_split(focus, id, Some(Axis::Column)),
			Where::Split(target, dir) if hosts::host_of(target) == host => {
				self.split_file(target, id, dir);
			},
			Where::Split(..) => self.open_beside(focus, id),
			Where::Over(target) => self.open_over(target, id),
			// A glimpse takes the keys, as a file glimpse and every other
			// placement does.
			Where::Glimpse => {
				if self.open_glimpse(id).is_some() {
					self.focus(id);
				} else {
					self.open_beside(None, id);
				}
			},
			Where::Default | Where::Preview | Where::Beside | Where::Replace(_) => {
				self.open_beside(focus, id);
			},
		}
		Some(id)
	}

	/// Writes a canvas envelope once its terminal transport exists.
	#[cfg(native)]
	pub(crate) fn write_canvas(&mut self, pane: u64, bytes: Vec<u8>) {
		self.plugin.pending_canvas.push((pane, bytes));
		self.wakes.wake.wake();
	}

	/// Queues action `event` for canvas `pane`, delivered as its click would
	/// be after the Lua call that sent it returns, on the canvas as the
	/// sender left it: its updates still queued here are flushed to the pane
	/// before the pane shows them.
	#[cfg(native)]
	pub(crate) fn queue_canvas_action(&mut self, pane: u64, event: serde_json::Value) {
		let canvas = crate::plugins::cx::canvas::get(self, pane);
		self.out.canvas_actions.push((pane, event, canvas));
		self.wakes.wake.wake();
	}

	/// Takes the queued canvas actions whose canvas this window can read
	/// (so their handlers can update it), oldest first, each with the canvas
	/// as its sender left it. The rest wait for their canvas to arrive (one
	/// opened in the same call), and go with their pane.
	#[cfg(native)]
	pub(crate) fn take_canvas_actions(
		&mut self,
	) -> Vec<(u64, serde_json::Value, tern_plugins::block::canvas::Canvas)> {
		use crate::plugins::cx::canvas;

		let mut ready = Vec::new();
		for (pane, event, known) in std::mem::take(&mut self.out.canvas_actions) {
			if self
				.pane(pane)
				.and_then(|p| p.plugin.as_ref())
				.is_none_or(|p| p.kind != tern_plugins::catalog::CANVAS)
			{
				continue;
			}
			// Between flushing an update and showing it, the pane may read as
			// no canvas at all.
			match canvas::get(self, pane) {
				Some(now) => ready.push((pane, event, known.unwrap_or(now))),
				None => self.out.canvas_actions.push((pane, event, known)),
			}
		}
		ready
	}

	/// Canvas envelopes not yet flushed, in input order.
	#[cfg(native)]
	pub(crate) fn queued_canvas(&self, pane: u64) -> impl Iterator<Item = &[u8]> {
		self
			.plugin
			.pending_canvas
			.iter()
			.filter_map(move |(id, bytes)| (*id == pane).then_some(bytes.as_slice()))
	}

	/// Flushes pending canvas input, dropping envelopes for closed panes.
	pub(super) fn flush_canvas(&mut self) {
		for (pane, bytes) in std::mem::take(&mut self.plugin.pending_canvas) {
			if let Some(p) = self.pane_mut(pane) {
				if let Some(term) = p.term.as_mut() {
					term.write(&bytes);
				} else {
					self.plugin.pending_canvas.push((pane, bytes));
				}
			}
		}
	}

	/// [`Self::new_plugin_block`] for a plugin's route decision: when host
	/// `host` has no Ready block of type `kind`, an error toast says so.
	pub fn routed_plugin_block(
		&mut self,
		host: HostId,
		kind: &str,
		args: Vec<String>,
		cwd: Option<PathBuf>,
		how: Where,
	) -> Option<u64> {
		let id = self.new_plugin_block(host, kind, args, cwd, how);
		if id.is_none() {
			let name = self.host(host).map_or("this host", |h| h.name.as_str());
			tracing::warn!(host, kind, "no plugin block type for a route decision");
			let sub = stencil_i18n::tr!(
				"cli.session_plugin.no_plugin_on_defines_block_type",
				name = stencil_i18n::Arg::display(&name),
				kind = stencil_i18n::Arg::display(&kind),
			);
			self.out.toasts.push(Toast {
				level: ToastLevel::Error,
				text: stencil_i18n::tr!("cli.session_plugin.could_not_open_the_block").into_owned(),
				sub,
				pane: None,
			});
		}
		id
	}

	/// Host `host`'s plugin catalog as its daemon sent it at hello (JSON;
	/// `None`: a daemon from before plugins, which has none). One that does
	/// not parse is ignored.
	pub(super) fn hear_catalog(&mut self, host: HostId, json: Option<&str>) {
		let catalog = match json.map(Catalog::from_json).transpose() {
			Ok(catalog) => catalog.unwrap_or_default(),
			Err(error) => {
				tracing::warn!(host, error, "cannot decode plugin catalog");
				return;
			},
		};
		self.set_catalog(host, catalog);
	}

	/// Host `host`'s daemon reloaded plugin `plugin` (empty: all of them)
	/// and broadcast the catalog (`tern plugin reload`, a change on disk):
	/// this machine's reload reaches the window's plugins too.
	pub(super) fn hear_reload(&mut self, host: HostId, json: &str, plugin: &str) {
		if host == hosts::LOCAL {
			self.out.window_reload = Some(match self.out.window_reload.take() {
				// Two different reloads before the window got to them.
				Some(pending) if pending != plugin => String::new(),
				_ => plugin.to_owned(),
			});
		}
		self.hear_catalog(host, Some(json));
	}

	/// Makes `catalog` host `host`'s: its mirrored screens' claims follow at
	/// once, and its problems are announced.
	fn set_catalog(&mut self, host: HostId, catalog: Catalog) {
		let Some(h) = self.host_mut(host) else {
			return;
		};
		if !h.plugins.change_catalog(catalog) {
			return;
		}
		let catalog = &h.plugins.catalog;
		let failed = catalog.plugins.iter().filter_map(|e| match &e.status {
			Status::Failed(error) => Some(error.as_str()),
			Status::Ready | Status::Disabled => None,
		});
		let problems: Vec<&str> = catalog
			.problems
			.iter()
			.map(|p| p.error.as_str())
			.chain(failed)
			.collect();
		let toast = problems.first().map(|first| Toast {
			level: ToastLevel::Error,
			text:  stencil_i18n::tr!("cli.session_plugin.catalog_problems", count = problems.len(),),
			sub:   first.lines().next().unwrap_or_default().to_owned(),
			pane:  None,
		});
		tracing::debug!(host, "plugin catalog changed");
		self.out.toasts.extend(toast);
		self.refresh_block_icons(host);
		self.drop_old_models(host);
		self.plugin.version += 1;
		self.touch();
	}

	/// Host `host`'s open plugin blocks wear their type's icon from its
	/// current catalog: an edited icon file is a new name.
	fn refresh_block_icons(&mut self, host: HostId) {
		let Some(h) = self.host(host) else {
			return;
		};
		let catalog = &h.plugins.catalog;
		let changed: Vec<(usize, String)> = self
			.panes
			.iter()
			.enumerate()
			.filter(|(_, pane)| hosts::host_of(pane.id) == host)
			.filter_map(|(at, pane)| {
				let plugin = pane.plugin.as_ref()?;
				let (_, block) = catalog.block(&plugin.kind)?;
				(block.icon != plugin.icon).then(|| (at, block.icon.clone()))
			})
			.collect();
		for (at, icon) in changed {
			if let Some(plugin) = &mut self.panes[at].plugin {
				plugin.icon = icon;
			}
		}
	}

	/// Host `host`'s open blocks that `view` draws now lose the model a UI
	/// entry drew: back on the same entry, they wait for the new service's.
	fn drop_old_models(&mut self, host: HostId) {
		let Some(h) = self.host(host) else {
			return;
		};
		let catalog = &h.plugins.catalog;
		let viewed: Vec<u64> = self
			.plugin
			.ui_models
			.keys()
			.copied()
			.filter(|&pane| hosts::host_of(pane) == host)
			.filter(|&pane| {
				self
					.pane(pane)
					.and_then(|p| catalog.block(&p.plugin.as_ref()?.kind))
					.is_some_and(|(entry, block)| entry.block_ui(block).is_none())
			})
			.collect();
		for pane in viewed {
			self.plugin.ui_models.remove(&pane);
		}
	}

	/// Pane `pane`'s lens block `block` has view `view` (JSON; `None`: its
	/// raw output) from its host; true when it showed at once.
	pub(super) fn hear_lens_view(&mut self, pane: u64, block: u32, view: Option<String>) -> bool {
		let view = match view
			.as_deref()
			.map(serde_json::from_str::<Value>)
			.transpose()
		{
			Ok(view) => view,
			Err(error) => {
				tracing::warn!(pane, block, error = %error, "cannot decode lens view");
				return false;
			},
		};
		self.put_lens_view(pane, block, view)
	}

	/// Shows `view` in pane `pane`'s lens block `block`, or keeps it until
	/// the block shows ([`Self::retry_lens_views`]); true when it showed.
	fn put_lens_view(&mut self, pane: u64, block: u32, view: Option<Value>) -> bool {
		self
			.plugin
			.pending_views
			.retain(|v| (v.pane, v.block) != (pane, block));
		let Some(key) = SurfaceId::new(block) else {
			return false;
		};
		if let Some(screen) = self.lens_screen(pane, key) {
			return screen.set_lens_view(key, view);
		}
		self
			.plugin
			.pending_views
			.push(PendingView { pane, block, view, since: Instant::now() });
		false
	}

	/// Pane `pane`'s screen when it shows lens block `key`.
	fn lens_screen(&mut self, pane: u64, key: SurfaceId) -> Option<&mut Screen> {
		let screen = self.pane_mut(pane)?.term.as_mut()?.screen_mut();
		screen
			.surfaces()
			.get(key)
			.is_some_and(|s| s.mode() == SurfaceMode::Block)
			.then_some(screen)
	}

	/// Shows the lens views whose blocks showed since they arrived; drops
	/// those older than [`VIEW_WAIT`] at `now` and those of gone panes. True
	/// when one showed.
	pub(super) fn retry_lens_views(&mut self, now: Instant) -> bool {
		if self.plugin.pending_views.is_empty() {
			return false;
		}
		let mut shown = false;
		for pending in std::mem::take(&mut self.plugin.pending_views) {
			if self.pane(pending.pane).is_none()
				|| now.saturating_duration_since(pending.since) >= VIEW_WAIT
			{
				tracing::debug!(pane = pending.pane, block = pending.block, "lens view dropped");
				continue;
			}
			let key = SurfaceId::new(pending.block);
			match key.and_then(|key| self.lens_screen(pending.pane, key).map(|s| (key, s))) {
				Some((key, screen)) => shown |= screen.set_lens_view(key, pending.view),
				None => self.plugin.pending_views.push(pending),
			}
		}
		shown
	}

	/// Effects host plugins asked of the window (JSON list), for
	/// [`Self::take_plugin_effects`].
	pub(super) fn hear_effects(&mut self, json: &str) {
		match serde_json::from_str::<Vec<Effect>>(json) {
			Ok(effects) => self
				.out
				.plugin_effects
				.extend(effects.into_iter().map(|e| (None, e))),
			Err(error) => tracing::warn!(error = %error, "cannot decode plugin effects"),
		}
	}

	/// The widgets host `host`'s plugins' host halves offer the widget bar
	/// (JSON list), as its daemon sent them; a list that does not parse is
	/// ignored.
	pub(super) fn hear_widgets(&mut self, host: HostId, json: &str) {
		match serde_json::from_str::<Vec<HostWidget>>(json) {
			Ok(widgets) => self.set_host_widgets(host, widgets),
			Err(error) => tracing::warn!(host, error = %error, "cannot decode plugin widgets"),
		}
	}

	/// Makes `widgets` the ones host `host`'s plugins' host halves offer.
	pub(super) fn set_host_widgets(&mut self, host: HostId, widgets: Vec<HostWidget>) {
		if let Some(h) = self.host_mut(host) {
			h.plugins.widgets = widgets;
		}
	}

	/// A pane's executable UI and latest service model. An old bundle never
	/// consumes a new bundle's state.
	pub fn plugin_ui(
		&self,
		pane: u64,
	) -> Option<(&tern_plugins::catalog::UiBundle, &tern_plugins::replica::Model)> {
		let p = self.pane(pane)?;
		if p.ended.is_some() {
			return None;
		}
		let kind = &p.plugin.as_ref()?.kind;
		let (entry, block) = self
			.host(hosts::host_of(pane))?
			.plugins
			.catalog
			.block(kind)?;
		let bundle = entry.block_ui(block)?;
		let replica = self.plugin.ui_models.get(&pane)?;
		(bundle.hash == replica.bundle && entry.id == replica.model.plugin)
			.then_some((bundle, &replica.model))
	}

	/// Capture the route and epoch of the pane's current service.
	pub fn plugin_ui_sink(&self, pane: u64) -> Option<tern_plugins::replica::ServiceSink> {
		let host = hosts::host_of(pane);
		let epoch = self.plugin_ui(pane)?.1.epoch;
		let event = move |ev: &tern_plugins::replica::UiEvent| {
			tern_plugins::replica::UiInput::new(epoch, cfg!(wasm), ev.clone())
		};
		if let Some(client) = self.host(host)?.link.client.clone() {
			return Some(std::rc::Rc::new(move |ev| {
				client.plugin_ui_input(hosts::native(pane), event(ev))
			}));
		}
		#[cfg(desktop)]
		if let Some(local) = &self.plugin.local
			&& host == LOCAL
		{
			let router = local.runtime.ui_router();
			return Some(std::rc::Rc::new(move |ev| router.ui_event(pane, event(ev), None)));
		}
		None
	}

	pub(super) fn apply_ui_frame(&mut self, pane: u64, frame: tern_plugins::replica::Frame) -> bool {
		let current = self.plugin.ui_models.get(&pane);
		#[cfg(wasm)]
		if !frame.headless {
			if frame.base == 0 || current.is_none_or(|r| r.model.epoch != frame.epoch) {
				if let Some(client) = self
					.host(hosts::host_of(pane))
					.and_then(|h| h.link.client.as_ref())
				{
					client.plugin_ui_sync(hosts::native(pane), true);
				}
			}
			return false;
		}
		#[cfg(native)]
		if frame.headless {
			return false;
		}
		if current.is_some_and(|r| {
			r.bundle == frame.bundle
				&& r.model.epoch == frame.epoch
				&& r.model.revision >= frame.revision
		}) {
			return false;
		}
		if frame.base != 0
			&& !current.is_some_and(|r| {
				r.bundle == frame.bundle
					&& r.model.epoch == frame.epoch
					&& r.model.revision == frame.base
			}) {
			if let Some(client) = self
				.host(hosts::host_of(pane))
				.and_then(|h| h.link.client.as_ref())
			{
				client.plugin_ui_sync(hosts::native(pane), cfg!(wasm));
			}
			return false;
		}
		let replica = self
			.plugin
			.ui_models
			.entry(pane)
			.or_insert_with(|| Replica { bundle: String::new(), model: Default::default() });
		#[cfg(wasm)]
		if let Err(error) = replica.model.accept_ops(frame.base, frame.ops) {
			tracing::warn!(pane,%error,"invalid plugin UI delta");
			return false;
		}
		replica.bundle = frame.bundle;
		replica.model.plugin = frame.plugin;
		replica.model.epoch = frame.epoch;
		replica.model.base = frame.base;
		replica.model.revision = frame.revision;
		replica.model.data = frame.data;
		true
	}

	/// Pane `pane`'s lens block `block` heard user event `event` (JSON) from
	/// its view: to the host whose plugin shows it (a daemon's, or this
	/// machine's here, with what the block keeps for a plugin that lost
	/// its state).
	pub fn block_event(&self, pane: u64, block: u32, event: String) {
		let host = hosts::host_of(pane);
		if let Some(client) = self.host(host).and_then(|h| h.link.client.as_ref()) {
			client.block_event(hosts::native(pane), block, event);
			#[cfg(desktop)]
			return;
		}
		#[cfg(desktop)]
		if let Some(local) = &self.plugin.local
			&& host == LOCAL
		{
			let seed = SurfaceId::new(block)
				.zip(self.pane(pane).and_then(|p| p.term.as_ref()))
				.and_then(|(key, term)| term.screen().surfaces().get(key))
				.and_then(crate::plugins::lens_seed);
			local.runtime.lens_event(pane, block, event, seed, None);
		}
	}

	/// Whether host `host`'s plugins hear clicks on their widget cards'
	/// buttons: its daemon is new enough
	/// ([`crate::daemon::client::Client::runs_widget_actions`]), or this
	/// machine's plugins run here.
	pub fn runs_widget_actions(&self, host: HostId) -> bool {
		match self.host(host).and_then(|h| h.link.client.as_ref()) {
			Some(client) => client.runs_widget_actions(),
			None => cfg!(desktop) && host == hosts::LOCAL,
		}
	}

	/// Whether host `host`'s plugins hear the value their widget cards'
	/// sliders were let go at: its daemon is new enough
	/// ([`crate::daemon::client::Client::runs_widget_sliders`]), or this
	/// machine's plugins run here.
	pub fn runs_widget_sliders(&self, host: HostId) -> bool {
		match self.host(host).and_then(|h| h.link.client.as_ref()) {
			Some(client) => client.runs_widget_sliders(),
			None => cfg!(desktop) && host == hosts::LOCAL,
		}
	}

	/// Hands `action`, a click on a button of plugin `plugin`'s widget card
	/// or the value its slider was let go at, to the plugin's host half on
	/// host `host` (its daemon, or this machine's plugins here).
	pub fn widget_action(
		&self,
		host: HostId,
		plugin: &str,
		action: tern_plugins::widget::WidgetAction,
	) {
		if let Some(client) = self.host(host).and_then(|h| h.link.client.as_ref()) {
			client.widget_action(plugin, action);
		} else {
			#[cfg(desktop)]
			if let Some(local) = &self.plugin.local
				&& host == hosts::LOCAL
			{
				local.runtime.widget_action(plugin, action, None);
			}
		}
	}

	/// Hands `data` (JSON), a message from plugin `plugin`'s window half
	/// (`cx.hosts:send`), to its host half on host `host` (its daemon, or
	/// this machine's plugins here), which answers it into
	/// [`PluginState::message_answers`] with `ticket`.
	///
	/// # Errors
	/// Why it can't reach it: the host isn't connected, its Tern predates
	/// host messages, or the plugin isn't running here.
	pub fn plugin_message(
		&self,
		host: HostId,
		plugin: &str,
		ticket: u64,
		data: String,
	) -> Result<(), String> {
		if let Some(client) = self.host(host).and_then(|h| h.link.client.as_ref()) {
			return if client.plugin_message(ticket, plugin, data) {
				Ok(())
			} else {
				Err(String::from("the host's Tern is too old to take plugin messages"))
			};
		}
		#[cfg(desktop)]
		if let Some(local) = &self.plugin.local
			&& host == hosts::LOCAL
		{
			return if local.runtime.message(plugin, ticket, data, None) {
				Ok(())
			} else {
				Err(format!("plugin {plugin} isn't running on this host"))
			};
		}
		#[cfg(not(desktop))]
		let _ = (plugin, ticket, data);
		Err(String::from("the host isn't connected"))
	}

	/// Has every host reload its plugins: daemons reload theirs (the new
	/// catalogs arrive as updates); this machine's runtime here reloads (or
	/// starts again, when the plugins directory moved).
	pub fn reload_plugins(&mut self) {
		for client in self.hosts.iter().filter_map(|h| h.link.client.as_ref()) {
			client.reload_plugins();
		}
		#[cfg(desktop)]
		{
			let paths = self.local_plugin_paths();
			if self
				.plugin
				.local
				.as_ref()
				.is_some_and(|local| local.paths == paths)
			{
				let switches = crate::plugins::switches_for(self);
				let local = self.plugin.local.as_mut().expect("checked above");
				if local.runtime.reload(switches) {
					let catalog = local.runtime.catalog().clone();
					self.hear_local_catalog(catalog);
				}
				return;
			}
			let blocks: Vec<u64> = self
				.panes
				.iter()
				.filter(|p| p.plugin.is_some() && hosts::host_of(p.id) == LOCAL && p.term.is_some())
				.map(|p| p.id)
				.collect();
			self.plugin.lenses.clear();
			self.plugin.local = None;
			if !self.attached() {
				self.set_host_widgets(LOCAL, Vec::new());
				if let Some(paths) = paths {
					self.load_local_plugins(paths);
				} else {
					self.hear_local_catalog(Catalog::default());
				}
			}
			for id in blocks {
				self.restart(id);
			}
		}
	}

	/// `catalog`, from this machine's runtime here, as this machine's,
	/// unless a daemon runs its panes (whose catalog is then this
	/// machine's).
	#[cfg(desktop)]
	fn hear_local_catalog(&mut self, catalog: Catalog) {
		if !self.attached() {
			self.set_catalog(LOCAL, catalog);
		}
	}

	/// A headless session only loads plugins from explicit fixtures.
	#[cfg(desktop)]
	fn local_plugin_paths(&self) -> Option<Paths> {
		if self.ephemeral && !crate::plugins::overridden() {
			return None;
		}
		crate::plugins::paths()
	}

	/// Starts the local host halves on first use and queues panes behind them.
	#[cfg(desktop)]
	pub(super) fn starting_local_plugins(&mut self) -> Option<&mut LocalLoad> {
		if self.plugin.loading.is_none()
			&& let Some(paths) = self.local_plugin_paths()
		{
			self.load_local_plugins(paths);
		}
		self.plugin.loading.as_mut()
	}

	/// Reads settings and starts host workers away from the session's thread.
	#[cfg(desktop)]
	fn load_local_plugins(&mut self, paths: Paths) {
		let wake = self.wakes.wake.clone();
		let locale = self.plugin.locale.clone();
		let clock = self.plugin.clock.clone();
		let switches = self
			.ephemeral
			.then(|| crate::plugins::switches(&self.settings));
		let (report, ready) = flume::bounded(1);
		let (claim, claimed) = flume::bounded(0);
		let abandoned = ready.clone();
		let load = blocking::run_long("load local plugins", Qos::User, move || {
			let switches = switches
				.unwrap_or_else(|| crate::plugins::switches(&crate::settings::Settings::load()));
			let runtime = stencil_i18n::with_locale(locale, || {
				Runtime::load(paths.clone(), switches, wake.clone(), clock)
			});
			let _ = report.send(Local {
				runtime,
				paths: Some(paths),
				inboxes: HashMap::new(),
				states: HashMap::new(),
			});
			wake.wake();
			// Until the session claims or abandons the result, keep its
			// receiver alive here: dropping a runtime can join workers.
			let _ = claimed.recv();
			drop(abandoned);
		});
		if let Err(error) = load {
			tracing::warn!(%error, "cannot start local plugin loader");
			return;
		}
		let starts = self
			.plugin
			.loading
			.take()
			.map_or_else(IndexMap::new, |load| load.starts);
		self.plugin.loading = Some(LocalLoad { ready, starts, _claim: claim });
	}

	/// Whether this machine's host halves are still loading here: until then
	/// a window half's `cx.hosts:send` finds no one to answer it.
	#[cfg(native)]
	pub const fn loading_local_plugins(&self) -> bool {
		cfg_select! {
			desktop => self.plugin.loading.is_some(),
			_ => false,
		}
	}

	/// Leaves the local host halves loading until the returned guard drops.
	#[cfg(all(test, desktop))]
	pub(crate) fn hold_local_plugins(&mut self) -> impl Sized + use<> {
		let (report, ready) = flume::bounded(1);
		let (claim, _) = flume::bounded(0);
		self.plugin.loading = Some(LocalLoad { ready, starts: IndexMap::new(), _claim: claim });
		report
	}

	/// Installs a loaded runtime before starting the panes that need it.
	#[cfg(desktop)]
	fn poll_local_plugins(&mut self) -> bool {
		let Some(load) = &self.plugin.loading else {
			return false;
		};
		let local = match load.ready.try_recv() {
			Ok(local) => local,
			Err(flume::TryRecvError::Empty) => return false,
			Err(flume::TryRecvError::Disconnected) => {
				tracing::warn!("local plugin loader stopped before reporting");
				self.native_plugin_runtime()
			},
		};
		let mut load = self.plugin.loading.take().expect("polled above");
		let starts = std::mem::take(&mut load.starts);
		drop(load);
		self.install_local_plugins(local);
		for (id, start) in starts {
			if self
				.pane(id)
				.is_some_and(|pane| pane.body.is_program() && pane.term.is_none())
				&& !self.screen_due(id)
				&& !self.redialling(id)
			{
				self.start_in(id, start.limits, start.replace);
			}
		}
		true
	}

	/// Connects the runtime to this session's lens routes and catalog.
	#[cfg(desktop)]
	fn install_local_plugins(&mut self, local: Local) {
		local.runtime.set_locale(self.plugin.locale.clone());
		local.runtime.bind_lenses(&self.plugin.lenses);
		let catalog = local.runtime.catalog().clone();
		self.plugin.local = Some(local);
		self.hear_local_catalog(catalog);
	}

	/// Built-in blocks on a host without a plugin runtime.
	#[cfg(desktop)]
	fn native_plugin_runtime(&self) -> Local {
		let runtime = stencil_i18n::with_locale(self.plugin.locale.clone(), || {
			Runtime::native(self.wakes.wake.clone(), self.plugin.clock.clone())
		});
		Local { runtime, paths: None, inboxes: HashMap::new(), states: HashMap::new() }
	}

	/// The lenses of pane `id` running here: its plugins' claims run on
	/// their workers, the rest are the built-in lenses this window leaves on.
	#[cfg(native)]
	pub(super) fn lenses_here(&self, id: u64) -> Arc<dyn stencil_term::Lenses> {
		#[cfg(hosts)]
		return tern_plugins::lens::Lenses::host(id, self.plugin.lenses.clone(), self.lenses.clone());
		#[cfg(not(hosts))]
		{
			let _ = id;
			Arc::new(self.lenses.clone())
		}
	}

	/// Runs the plugins' `spawn` filters on a shell about to start here:
	/// `program` with `args` in `cwd`, `env` set over its environment (a
	/// directory that is not one is ignored).
	#[cfg(native)]
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn filter_spawn_here(
		&self,
		program: &mut String,
		args: &mut Vec<String>,
		cwd: &mut PathBuf,
		env: &mut Vec<(String, String)>,
	) {
		#[cfg(hosts)]
		if let Some(local) = &self.plugin.local {
			let mut spec = SpawnSpec {
				program: std::mem::take(program),
				args:    std::mem::take(args),
				cwd:     Some(cwd.to_string_lossy().into_owned()),
				env:     std::mem::take(env),
			};
			local.runtime.filter_spawn(&mut spec);
			*program = spec.program;
			*args = spec.args;
			*env = spec.env;
			if let Some(dir) = spec
				.cwd
				.map(PathBuf::from)
				.filter(|dir| stencil_os::path::enterable_dir(dir))
			{
				*cwd = dir;
			}
		}
		#[cfg(not(hosts))]
		let _ = (program, args, cwd, env);
	}

	/// Starts plugin block `plugin` as pane `id` in `cwd` on this machine's
	/// runtime here.
	#[cfg(desktop)]
	pub(super) fn start_block_here(&mut self, id: u64, plugin: &PluginPane, cwd: &Path) {
		let (colors, scrollback, surfaces) =
			(self.looks.theme, self.looks.scrollback, self.looks.surfaces);
		let builtin = self.lenses.clone();
		let panes = self.pane_infos_here(Some(id));
		if plugin.kind == tern_plugins::catalog::CANVAS && self.plugin.local.is_none() {
			self.install_local_plugins(self.native_plugin_runtime());
		}
		let started = match &mut self.plugin.local {
			None => Err(stencil_i18n::tr!(
				"cli.session_plugin.no_block_type_on_this_host",
				value_1 = stencil_i18n::Arg::display(&plugin.kind),
			)),
			Some(local) => {
				let launch = BlockLaunch {
					kind:  plugin.kind.clone(),
					args:  plugin.args.clone(),
					state: local.states.get(&id).cloned(),
					cwd:   Some(cwd.to_string_lossy().into_owned()),
				};
				local.runtime.set_panes(panes);
				local.runtime.start_block(id, &launch, 80, 24).map(|link| {
					let config =
						profile::config(colors, scrollback, local.runtime.lenses_for(id, builtin));
					let mut screen = Screen::with_config(80, 24, config);
					screen.set_surface_env(surfaces);
					screen.set_block_surfaces(true);
					let inbox = Inbox::new();
					let term = Terminal::remote(screen, link, &inbox);
					local.inboxes.insert(id, inbox);
					term
				})
			},
		};
		let Some(pane) = self.pane_mut(id) else {
			return;
		};
		match started {
			Ok(term) => {
				pane.term = Some(term);
				pane.ended = None;
				pane.error = None;
			},
			Err(error) => {
				tracing::warn!(id, kind = plugin.kind, error, "cannot start plugin block");
				pane.fail_start(error.clone());
				self.out.toasts.push(Toast {
					level: ToastLevel::Error,
					text:  stencil_i18n::tr!("cli.session_plugin.could_not_start_the_block")
						.into_owned(),
					sub:   error,
					pane:  Some(id),
				});
			},
		}
		self.sync_panes_here();
	}

	/// Tells this machine's plugins here which of its panes run
	/// (`tern.pane.list()`).
	#[cfg(native)]
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn sync_panes_here(&self) {
		#[cfg(hosts)]
		if let Some(local) = &self.plugin.local {
			local.runtime.set_panes(self.pane_infos_here(None));
		}
	}

	/// This machine's running panes here, and pane `starting` (a block about
	/// to start, listed before its `init` runs), as `tern.pane.list()` shows
	/// them.
	#[cfg(desktop)]
	fn pane_infos_here(&self, starting: Option<u64>) -> Vec<PaneInfo> {
		self
			.panes
			.iter()
			.filter(|p| hosts::host_of(p.id) == LOCAL && (p.term.is_some() || Some(p.id) == starting))
			.map(|p| PaneInfo {
				pane:    p.id,
				cwd:     Some(p.dir.path.to_string_lossy().into_owned()),
				program: p
					.plugin
					.as_ref()
					.map_or_else(|| p.program_name(), |b| b.kind.clone()),
				title:   p.label(),
				busy:    p.commands.running.is_some() && p.exited.is_none(),
			})
			.collect()
	}

	/// What this window's plugin halves read the time from: the host halves'
	/// clock, virtual in a headless session; real time without one.
	#[cfg(native)]
	#[must_use]
	pub fn plugin_time(&self) -> tern_plugins::clock::Clock {
		#[cfg(desktop)]
		return self.plugin.clock.clone();
		#[cfg(not(desktop))]
		tern_plugins::clock::Clock::default()
	}

	/// Moves the clock this machine's plugins here read to app time `now_ms`
	/// when it is a headless session's virtual time: the timers due by then
	/// run on the plugins' workers ([`Self::plugin_clock_work`] holds until
	/// they did). Returns when the next one comes due (ms of app time); `None`
	/// without one, and in a window, whose plugins run on real time.
	#[cfg(desktop)]
	pub fn tick_plugin_clock(&self, now_ms: f64) -> Option<f64> {
		self.plugin.clock.set(now_ms);
		self.plugin.clock.next_due_ms()
	}

	/// Whether host-half work a headless session's plugin clock made due is
	/// unfinished: a worker did not run its due timers yet, or what the
	/// plugins sent is not in their panes yet (not drained, or a plugin
	/// block's output still parsed in the background). Never in a window.
	#[cfg(desktop)]
	pub fn plugin_clock_work(&self) -> bool {
		self.plugin.clock.is_manual() && (self.plugin.clock.behind() || self.plugin_output_pending())
	}

	/// Whether this machine's plugins here have nothing under way: every
	/// worker handled what it was sent (loading its plugin included) and
	/// what they sent is in their panes. What they do next waits for their
	/// timers or for the world.
	#[cfg(desktop)]
	pub fn plugins_quiet(&self) -> bool {
		self.plugin.local.as_ref().is_none_or(|l| l.runtime.quiet()) && !self.plugin_output_pending()
	}

	/// Whether this machine's plugins here wait on a headless session's
	/// clock alone: a timer of theirs is pending, every worker handled what
	/// it was sent, and what they sent is in their panes. A scenario waiting
	/// for something a plugin shows lets virtual time run then, rather than
	/// waiting for work that is not coming. Never in a window.
	#[cfg(desktop)]
	pub fn plugins_wait_for_clock(&self) -> bool {
		self.plugin.clock.next_due_ms().is_some()
			&& !self.plugin.clock.behind()
			&& self
				.plugin
				.local
				.as_ref()
				.is_some_and(|l| l.runtime.quiet())
			&& !self.plugin_output_pending()
	}

	/// Whether what this machine's plugins here sent waits to be drained
	/// ([`Session::poll`]), or a plugin block's output is still parsed in the
	/// background.
	#[cfg(desktop)]
	fn plugin_output_pending(&self) -> bool {
		self.plugin.loading.is_some()
			|| self
				.plugin
				.local
				.as_ref()
				.is_some_and(|l| l.runtime.has_outs())
			|| self
				.panes
				.iter()
				.any(|p| p.plugin.is_some() && p.term.as_ref().is_some_and(Terminal::backlogged))
	}

	/// Applies what this machine's plugins here sent (reloading them first
	/// when their directory changed); true when the session changed.
	#[cfg(native)]
	#[cfg_attr(
		not(hosts),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			clippy::needless_pass_by_ref_mut,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn poll_plugins(&mut self) -> bool {
		#[cfg(hosts)]
		{
			let started = self.poll_local_plugins();
			let stale = self
				.plugin
				.local
				.as_ref()
				.is_some_and(|l| l.runtime.stale());
			let switches = stale.then(|| crate::plugins::switches_for(self));
			let Some(local) = &mut self.plugin.local else {
				return started;
			};
			let reloaded = switches
				.is_some_and(|switches| local.runtime.reload(switches))
				.then(|| local.runtime.catalog().clone());
			let panes = &self.panes;
			let here = |id: &u64| panes.iter().any(|p| p.id == *id);
			local.inboxes.retain(|id, _| here(id));
			local.states.retain(|id, _| here(id));
			let outs = local.runtime.drain();
			let mut changed = started || reloaded.is_some();
			if let Some(catalog) = reloaded {
				tracing::info!("plugins changed on disk; reloaded");
				self.hear_local_catalog(catalog);
			}
			for out in outs {
				changed |= self.apply_out(out);
			}
			changed
		}
		#[cfg(not(hosts))]
		false
	}

	/// Applies one output of this machine's plugins here; true when the
	/// session changed.
	#[cfg(desktop)]
	fn apply_out(&mut self, out: Out) -> bool {
		match out {
			Out::LensView { pane, block, view } => return self.put_lens_view(pane, block, view),
			Out::UiFrame { pane, frame } => return self.apply_ui_frame(pane, frame),
			Out::UiReplica { .. } | Out::Copy { .. } => {
				unreachable!("no browser connections in a local window")
			},
			Out::SurfaceFrame { pane, frame } => {
				if let Some(inbox) = self
					.plugin
					.local
					.as_ref()
					.and_then(|l| l.inboxes.get(&pane))
				{
					inbox.push_surface_frame(frame);
				}
			},
			Out::PaneBytes { pane, bytes } => {
				if let Some(inbox) = self
					.plugin
					.local
					.as_ref()
					.and_then(|l| l.inboxes.get(&pane))
				{
					inbox.push_bytes(bytes.into());
				}
			},
			// The block's link reports the status; the poll reaps it.
			Out::PaneExit { pane, status } => tracing::debug!(id = pane, status, "plugin block ended"),
			Out::PaneState { pane, state } => {
				if let Some(local) = &mut self.plugin.local {
					local.states.insert(pane, state);
				}
			},
			Out::Effects { to, effects } => {
				let pane = match to {
					Target::Pane(pane) => Some(pane),
					Target::Client { pane, .. } | Target::Window { pane, .. } => pane,
					Target::All => None,
				};
				self
					.out
					.plugin_effects
					.extend(effects.into_iter().map(|e| (pane, e)));
				return true;
			},
			Out::PaneWrite { pane, bytes } => {
				if let Some(term) = self.pane_mut(pane).and_then(|p| p.term.as_mut()) {
					term.write(&bytes);
				}
			},
			Out::Widgets => {
				let widgets = self.plugin.local.as_ref().map(|l| l.runtime.widgets());
				if let Some(widgets) = widgets.filter(|_| !self.attached()) {
					self.set_host_widgets(LOCAL, widgets);
					return true;
				}
			},
			// Only this window sends the runtime here messages.
			Out::Answer { ticket, result, .. } => {
				super::keep_answer(&mut self.plugin.message_answers, LOCAL, ticket, result);
			},
		}
		false
	}

	/// Tells this machine's plugins here what its panes did in this poll:
	/// the window's plugin events from `heard` on and the programs that
	/// exited (`exits`). Nothing while a daemon runs them (its plugins
	/// hear them there).
	#[cfg_attr(
		not(desktop),
		expect(
			clippy::missing_const_for_fn,
			clippy::unused_self,
			reason = "no plugins run in this process here"
		)
	)]
	pub(super) fn hook_here(&self, heard: usize, exits: &[(u64, i32, bool)]) {
		#[cfg(desktop)]
		{
			use crate::plugins::Event;
			let Some(local) = self.plugin.local.as_ref().filter(|_| !self.attached()) else {
				return;
			};
			let here = |pane: u64| hosts::host_of(pane) == LOCAL;
			for event in self.plugin.events.get(heard..).unwrap_or_default() {
				let hook = match event {
					Event::CommandStarted { pane, line, cwd } => {
						HostEvent::CommandStarted { pane: *pane, line: line.clone(), cwd: cwd.clone() }
					},
					Event::CommandFinished { pane, line, status, took_ms } => {
						HostEvent::CommandFinished {
							pane:    *pane,
							line:    line.clone(),
							status:  *status,
							took_ms: *took_ms,
						}
					},
					Event::Cwd { pane, path } => HostEvent::Cwd { pane: *pane, path: path.clone() },
					Event::Title { pane, title } => {
						HostEvent::Title { pane: *pane, title: title.clone() }
					},
					_ => continue,
				};
				if here(hook.pane()) {
					local.runtime.hook(hook);
				}
			}
			for &(pane, status, _) in exits.iter().filter(|(pane, ..)| here(*pane)) {
				local.runtime.hook(HostEvent::PaneExited { pane, status });
			}
		}
		#[cfg(not(desktop))]
		let _ = (heard, exits);
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use serde_json::json;
	use stencil_term::{Inbox, Link, Screen, SurfaceEnv, SurfaceMode, Terminal};
	use tern_plugins::{
		catalog::{Catalog, Entry, LensRule, Status},
		lens::{Lenses, Rules},
	};
	use web_time::Instant;

	use super::{Session, VIEW_WAIT};
	use crate::{profile, settings::Settings};

	#[cfg(target_os = "linux")]
	#[test]
	fn restarting_a_local_pane_does_not_wait_for_plugin_startup() {
		use std::{
			ffi::CString,
			fs::{self, OpenOptions},
			io::Write as _,
			os::unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _},
			time::Duration,
		};

		use stencil_thread::{Builder, Qos, Wake};

		let root = tempfile::tempdir().unwrap();
		let plugins = root.path().join("plugins");
		let package = plugins.join("slow");
		fs::create_dir_all(&package).unwrap();
		fs::write(
			package.join("plugin.toml"),
			"schema = 1\nid = \"slow\"\nname = \"Slow\"\nversion = \"1\"\nhost = \
			 \"host.luau\"\nstyles = [\"gate.css\"]\n",
		)
		.unwrap();
		let entry = package.join("host.luau");
		fs::write(&entry, "").unwrap();
		let gate = package.join("gate.css");
		let stalled_entry = package.join("host.fifo");
		for path in [&gate, &stalled_entry] {
			let fifo = CString::new(path.as_os_str().as_bytes()).unwrap();
			// SAFETY: `fifo` is a live NUL-terminated path in the temporary
			// package.
			assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
		}

		let (returned, turn) = flume::bounded(1);
		let release = Builder::new("plugin test gate", Qos::User)
			.spawn(move || {
				let open = |path: &std::path::Path| {
					let until = Instant::now() + Duration::from_secs(8);
					loop {
						match OpenOptions::new()
							.write(true)
							.custom_flags(libc::O_NONBLOCK)
							.open(path)
						{
							Ok(file) => break file,
							Err(err)
								if err.raw_os_error() == Some(libc::ENXIO) && Instant::now() < until =>
							{
								std::thread::sleep(Duration::from_millis(5));
							},
							Err(err) => panic!("opening plugin test gate: {err}"),
						}
					}
				};
				// The package has validated its regular host file by the time
				// it opens the stylesheet. Use a separate pipe for the worker
				// so its writer cannot connect to the stylesheet reader.
				let style = open(&gate);
				fs::rename(stalled_entry, &entry).unwrap();
				drop(style);
				let mut host = open(&entry);
				let responsive = turn.recv_timeout(Duration::from_secs(2)).is_ok();
				host
					.write_all(
						br#"
					local started = false
					tern.on("spawn", function()
						started = true
					end)
					tern.on("message", function()
						return started
					end)
				"#,
					)
					.unwrap();
				responsive
			})
			.unwrap();
		crate::plugins::use_paths_here(super::Paths { plugins, data: root.path().join("data") });
		let settings = Settings { shell: "/bin/sh".into(), ..Settings::default() };
		let mut session = Session::new(settings, root.path().to_owned(), true);
		let id = session.focus_id().unwrap();
		session.pane_mut(id).unwrap().agent.command = Some("exit 0".into());
		let (wake, ready) = flume::bounded(1);
		session.wakes.wake = Wake::Channel(wake);
		session.wakes.ready = true;
		session.restart(id);
		session.poll();
		let waiting = session.pane(id).unwrap().term.is_none();
		let _ = returned.send(());
		assert!(release.join().unwrap(), "the pane restart waited for the host plugin");
		assert!(waiting, "the pane started before its host plugin");
		let until = Instant::now() + Duration::from_secs(5);
		let mut asked = false;
		loop {
			session.poll();
			if let Some((_, _, answer)) = session.plugin.message_answers.pop() {
				assert_eq!(answer.as_deref(), Ok("true"), "the host plugin missed the spawn");
				break;
			}
			// The message follows the spawn on the same worker's queue,
			// even if the worker took too long to return a filtered command.
			if !asked {
				asked = session
					.plugin_message(super::LOCAL, "slow", 1, "null".into())
					.is_ok();
			}
			let remaining = until.saturating_duration_since(Instant::now());
			assert!(
				ready.recv_timeout(remaining).is_ok(),
				"timed out listening to the host plugin (asked: {asked}, pane error: {:?})",
				session.pane(id).and_then(|pane| pane.error.as_deref())
			);
		}
	}

	/// A far end that takes nothing.
	struct Quiet;

	impl Link for Quiet {
		fn write(&mut self, _: &[u8]) {}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

		fn exit_status(&mut self) -> Option<i32> {
			None
		}

		fn clear(&mut self) {}
	}

	/// A headless session whose focused pane mirrors a host where plugin
	/// `hello` claims `tern-hello *`; the pane and its inbox.
	fn mirrored() -> (Session, u64, Inbox) {
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let id = s.focus_id().expect("a pane");
		let catalog = Catalog {
			plugins: vec![Entry {
				id: "hello".into(),
				status: Status::Ready,
				host: true,
				lenses: vec![LensRule {
					id:       "greet".into(),
					patterns: vec!["tern-hello *".into()],
				}],
				..Entry::default()
			}],
			..Catalog::default()
		};
		let lenses = Lenses::mirror(Rules::new(catalog), tern_lens::Registry::default());
		let config = profile::config(stencil_term::Theme::default(), 1000, lenses);
		let mut screen = Screen::with_config(80, 24, config);
		screen.set_surface_env(SurfaceEnv { enabled: true, lenses: true, ..SurfaceEnv::default() });
		let inbox = Inbox::new();
		s.pane_mut(id).expect("the pane").term = Some(Terminal::remote(screen, Quiet, &inbox));
		(s, id, inbox)
	}

	/// The text of the pane's lens block's native view, if it has one.
	fn native(s: &Session, id: u64) -> Option<String> {
		let screen = s.pane(id)?.term.as_ref()?.screen();
		let doc = screen
			.surfaces()
			.iter()
			.find(|x| x.mode() == SurfaceMode::Block)?
			.doc();
		let mut stack = vec![doc.get("native")?];
		let mut text = String::new();
		while let Some(node) = stack.pop() {
			text.push_str(node.text());
			stack.extend(doc.children(node));
		}
		Some(text)
	}

	#[test]
	fn a_lens_view_waits_for_its_block_then_shows() {
		let (mut s, id, inbox) = mirrored();
		let view = json!({"k": "text", "p": {"text": "hi"}}).to_string();
		assert!(!s.hear_lens_view(id, 1, Some(view.clone())), "no block yet");
		assert_eq!(s.plugin.pending_views.len(), 1);
		// A newer view for the block replaces the waiting one.
		assert!(!s.hear_lens_view(id, 1, Some(view)));
		assert_eq!(s.plugin.pending_views.len(), 1);
		inbox.push(b"\x1b]133;C;cmdline=tern-hello\\ a\x07one\r\n");
		s.poll();
		assert!(s.plugin.pending_views.is_empty(), "shown once the block arrived");
		assert_eq!(native(&s, id).as_deref(), Some("hi"));
		// With the block there, a view shows at once.
		let bye = json!({"k": "text", "p": {"text": "bye"}}).to_string();
		assert!(s.hear_lens_view(id, 1, Some(bye)));
		assert_eq!(native(&s, id).as_deref(), Some("bye"));
	}

	#[test]
	fn a_waiting_lens_view_goes_after_a_while_or_with_its_pane() {
		let (mut s, id, _inbox) = mirrored();
		assert!(!s.hear_lens_view(id, 7, None));
		assert!(!s.retry_lens_views(Instant::now()));
		assert_eq!(s.plugin.pending_views.len(), 1, "still waiting");
		assert!(!s.retry_lens_views(Instant::now() + VIEW_WAIT));
		assert!(s.plugin.pending_views.is_empty(), "dropped after the wait");

		assert!(!s.hear_lens_view(id, 7, None));
		s.close_pane(id);
		assert!(!s.retry_lens_views(Instant::now()));
		assert!(s.plugin.pending_views.is_empty(), "dropped with its pane");
	}

	#[test]
	fn a_bad_view_or_catalog_is_ignored() {
		let (mut s, id, _inbox) = mirrored();
		assert!(!s.hear_lens_view(id, 1, Some(String::from("{"))));
		assert!(s.plugin.pending_views.is_empty());
		let before = s.plugin.version;
		s.hear_catalog(super::LOCAL, Some("not json"));
		assert_eq!(s.plugin.version, before);
	}

	#[test]
	fn a_catalog_with_problems_says_so_once() {
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let catalog = Catalog {
			plugins: vec![Entry {
				id: "bad".into(),
				status: Status::Failed("host.luau:3: boom".into()),
				..Entry::default()
			}],
			..Catalog::default()
		};
		let json = catalog.to_json();
		s.hear_catalog(super::LOCAL, Some(&json));
		assert_eq!(s.plugin.version, 1);
		assert_eq!(
			s.out
				.toasts
				.last()
				.map(|t| (t.text.as_str(), t.sub.as_str())),
			Some(("1 plugin has problems", "host.luau:3: boom"))
		);
		let toasts = s.out.toasts.len();
		s.hear_catalog(super::LOCAL, Some(&json));
		assert_eq!((s.plugin.version, s.out.toasts.len()), (1, toasts), "unchanged: nothing new");
	}

	#[cfg(native)]
	fn native_leaf_frame(
		hash: &str,
		data: serde_json::Value,
		revision: u64,
	) -> tern_plugins::replica::Frame {
		tern_plugins::replica::Frame {
			headless: false,
			plugin: "hello".into(),
			bundle: hash.into(),
			epoch: 1,
			base: revision - 1,
			revision,
			data,
			ops: Vec::new(),
		}
	}

	#[cfg(native)]
	fn native_leaf_catalog(
		s: &mut Session,
		host: super::HostId,
		policy: tern_plugins::catalog::NativeResources,
	) -> String {
		use tern_plugins::catalog::{BlockType, UiBundle};
		let source = r#"return {mount=function(ui,data)
			for token in data.nativeLeaves do ui.el(token,"","section"); ui.embed(token,"native",token) end
		end}"#;
		let bundle = UiBundle {
			name: tern_plugins::catalog::MAIN_UI.into(),
			source: source.into(),
			native_resources: policy,
			..UiBundle::default()
		}
		.sealed();
		let hash = bundle.hash.clone();
		s.set_catalog(host, Catalog {
			plugins: vec![Entry {
				id: "hello".into(),
				status: Status::Ready,
				host: true,
				blocks: vec![BlockType {
					id: "reader".into(),
					title: "Reader".into(),
					..Default::default()
				}],
				ui: vec![bundle],
				..Entry::default()
			}],
			..Catalog::default()
		});
		hash
	}

	#[cfg(native)]
	#[test]
	fn a_block_back_from_view_waits_for_its_new_model() {
		use crate::session::file::Where;
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let hash = native_leaf_catalog(&mut s, super::LOCAL, Default::default());
		let id = s
			.new_plugin_block(super::LOCAL, "hello.reader", Vec::new(), None, Where::Below)
			.unwrap();
		assert!(s.apply_ui_frame(id, native_leaf_frame(&hash, json!({}), 1)));
		let model = s.host(super::LOCAL).unwrap().plugins.catalog.clone();
		assert!(s.plugin_ui(id).is_some());

		let mut view = model.clone();
		view.plugins[0].ui[0].name = "side".into();
		s.set_catalog(super::LOCAL, view);
		assert!(s.plugin_ui(id).is_none());
		s.set_catalog(super::LOCAL, model);
		assert!(s.plugin_ui(id).is_none(), "the old service's model stays gone");
		assert!(s.apply_ui_frame(id, native_leaf_frame(&hash, json!({}), 1)));
		assert!(s.plugin_ui(id).is_some());
	}

	/// A block its own UI entry draws goes on showing its last view when its
	/// host is lost, not the terminal under it.
	#[cfg(desktop)]
	#[test]
	fn a_lost_hosts_block_keeps_its_view() {
		use crate::session::{
			attach::tests::failures::{Host, window},
			hosts,
		};
		let host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, None);
		let remote = hosts::host_of(id);
		let hash = native_leaf_catalog(&mut s, remote, Default::default());
		let block = s.plugin_pane(remote, "hello.reader", Vec::new());
		s.pane_mut(id).unwrap().plugin = block;
		assert!(s.apply_ui_frame(id, native_leaf_frame(&hash, json!({}), 1)));
		assert!(s.plugin_ui(id).is_some());

		host.lost(&mut s);
		let pane = s.pane(id).unwrap();
		assert!(pane.term.is_none() && !pane.alive(), "its host is lost");
		assert!(s.plugin_ui(id).is_some());
	}

	#[cfg(native)]
	#[test]
	fn native_leaf_terminal_grants_are_instance_and_connection_bound() {
		use std::sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		};

		use crate::{
			session::{file::Where, hosts},
			view::{
				Tern,
				replica::{Resource, attach_from_window},
			},
		};
		// Record real PTY input separately from the receiver's native
		// interactions.
		struct Input(Arc<AtomicUsize>);
		impl Link for Input {
			fn write(&mut self, bytes: &[u8]) {
				self.0.fetch_add(bytes.len(), Ordering::Relaxed);
			}

			fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
				self.write(text.as_bytes());
			}

			fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

			fn exit_status(&mut self) -> Option<i32> {
				None
			}

			fn clear(&mut self) {}
		}
		let (mut s, source, _inbox) = mirrored();
		let input = Arc::new(AtomicUsize::new(0));
		s.pane_mut(source).unwrap().term =
			Some(Terminal::remote(Screen::new(80, 24), Input(input.clone()), &Inbox::new()));
		let hash =
			native_leaf_catalog(&mut s, super::LOCAL, tern_plugins::catalog::NativeResources {
				terminal: true,
				web:      false,
			});
		let data = json!({"nativeLeaves": {
			"log": {"kind":"terminal"},
			"script": {"kind":"code","text":"echo ready","lang":"sh"}
		}});
		let a = s
			.new_plugin_block(super::LOCAL, "hello.reader", Vec::new(), None, Where::Below)
			.unwrap();
		let b = s
			.new_plugin_block(super::LOCAL, "hello.reader", Vec::new(), None, Where::Below)
			.unwrap();
		for id in [a, b] {
			assert!(s.apply_ui_frame(id, native_leaf_frame(&hash, data.clone(), 1)));
		}
		let mut app = Tern::new(s);
		app.render();
		let terminals = |app: &Tern| app.ui.query_all(".plugin-mount .tv-mini").unwrap();
		let scripts = app.ui.query_all(".plugin-mount pre").unwrap();
		assert_eq!(scripts.len(), 2);
		assert!(terminals(&app).is_empty(), "asking for a source grants nothing");
		assert!(attach_from_window(&mut app, "other", a, "log", Resource::Terminal, source).is_err());
		assert!(
			attach_from_window(&mut app, "hello", a, "script", Resource::Terminal, source).is_err()
		);
		assert!(
			attach_from_window(
				&mut app,
				"hello",
				a,
				"log",
				Resource::Terminal,
				hosts::tagged(1, source)
			)
			.is_err()
		);
		attach_from_window(&mut app, "hello", a, "log", Resource::Terminal, source).unwrap();
		let shared = terminals(&app);
		assert_eq!(shared.len(), 1, "another instance's identical token gives it no access");
		app.session.focus(a);
		app.render();
		let before = input.load(Ordering::Relaxed);
		app.ui.click(shared[0]);
		app.ui
			.handle_input(stencil_ui::InputEvent::Text("x".into()));
		app.ui
			.handle_input(stencil_ui::InputEvent::Paste("never forward".into()));
		app.drain_deferred();
		assert_eq!(input.load(Ordering::Relaxed), before);

		assert!(
			app.session
				.apply_ui_frame(a, native_leaf_frame(&hash, data, 2))
		);
		app.render();
		assert_eq!(terminals(&app), shared);
		assert_eq!(app.ui.query_all(".plugin-mount pre").unwrap(), scripts);
		app.session.pane_mut(source).unwrap().term =
			Some(Terminal::remote(Screen::new(80, 24), Quiet, &Inbox::new()));
		app.render();
		assert!(
			!app.ui.contains(shared[0]),
			"a replacement screen cannot inherit the old display grant"
		);
		attach_from_window(&mut app, "hello", b, "log", Resource::Terminal, source).unwrap();
		app.session.host_mut(super::LOCAL).unwrap().link.lose(false);
		app.render();
		assert!(terminals(&app).is_empty(), "reconnecting the same host invalidates old approvals");
		attach_from_window(&mut app, "hello", a, "log", Resource::Terminal, source).unwrap();
		app.session.close_pane(source);
		app.render();
		assert!(terminals(&app).is_empty());
	}

	#[cfg(any(target_os = "linux", target_os = "macos"))]
	#[test]
	fn native_leaf_web_needs_a_declared_private_http_source_and_dies_with_recipient() {
		use stencil_webview::{WebDocument, WebProfile};

		use crate::{
			session::file::Where,
			view::{
				Tern,
				replica::{Resource, attach_from_window},
			},
		};
		let (mut s, _, _inbox) = mirrored();
		let hash =
			native_leaf_catalog(&mut s, super::LOCAL, tern_plugins::catalog::NativeResources {
				terminal: false,
				web:      true,
			});
		let browser = s.new_browser("https://example.test/approved", Where::Beside);
		let id = s
			.new_plugin_block(super::LOCAL, "hello.reader", Vec::new(), None, Where::Below)
			.unwrap();
		assert!(s.apply_ui_frame(
			id,
			native_leaf_frame(&hash, json!({"nativeLeaves":{"page":{"kind":"web"}}}), 1)
		));
		let mut app = Tern::new(s);
		app.render();
		assert!(
			attach_from_window(&mut app, "hello", id, "page", Resource::Terminal, browser).is_err()
		);
		app.session.navigate(browser, "file:///private.txt");
		assert!(attach_from_window(&mut app, "hello", id, "page", Resource::Web, browser).is_err());
		app.session
			.navigate(browser, "https://example.test/approved");
		attach_from_window(&mut app, "hello", id, "page", Resource::Web, browser).unwrap();
		let grant = app
			.ui
			.web_slots()
			.find(|s| app.ui.closest(s.node, ".plugin-mount").is_some())
			.unwrap();
		assert_eq!(grant.url, "https://example.test/approved");
		assert_eq!(grant.profile, WebProfile::Private);
		assert!(grant.isolated);
		let page = grant.node;
		app.session.close_pane(id);
		app.render();
		assert!(!app.ui.contains(page));
		assert!(app.ui.web_slots().all(|slot| slot.node != page));
	}

	fn routing_session() -> (Session, u8, u64, u64) {
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let local = s.focus_id().unwrap();
		let mut remote = crate::session::hosts::Host::local(1, tern_lens::Registry::default());
		remote.id = 1;
		remote.kind = crate::session::hosts::HostKind::Remote(String::from("test"));
		s.hosts.push(remote);
		s.new_space_on(1, Some(String::from("remote")));
		let remote = s.focus_id().unwrap();
		let catalog = Catalog {
			plugins: vec![Entry {
				id: "hello".into(),
				status: Status::Ready,
				host: true,
				blocks: vec![tern_plugins::catalog::BlockType {
					id: "counter".into(),
					title: "Counter".into(),
					..Default::default()
				}],
				..Entry::default()
			}],
			..Catalog::default()
		};
		for host in [super::LOCAL, 1] {
			s.hear_catalog(host, Some(&catalog.to_json()));
		}
		(s, 1, local, remote)
	}

	fn assert_host_layouts(s: &Session) {
		for tab in &s.tabs {
			let host = crate::session::hosts::host_of(tab.space);
			assert_eq!(crate::session::hosts::host_of(tab.id), host);
			for id in tab.blocks() {
				assert_eq!(crate::session::hosts::host_of(id), host);
				assert!(s.pane(id).is_some(), "every leaf has a pane");
			}
		}
	}

	#[test]
	fn routed_blocks_switch_hosts_before_every_placement() {
		use crate::{layout::Dir, session::file::Where};
		for how in
			[Where::Default, Where::Preview, Where::Beside, Where::Below, Where::Tab, Where::Pip]
		{
			let (mut s, remote_host, ..) = routing_session();
			let id = s
				.routed_plugin_block(super::LOCAL, "hello.counter", Vec::new(), None, how)
				.unwrap();
			assert_eq!(s.current_host(), super::LOCAL);
			assert_eq!(s.focus_id(), Some(id));
			assert_eq!(s.is_pip(id), how == Where::Pip);
			assert_host_layouts(&s);
			let target = id;
			let id = s
				.routed_plugin_block(
					remote_host,
					"hello.counter",
					Vec::new(),
					None,
					Where::Split(target, Dir::Left),
				)
				.unwrap();
			assert_eq!(s.current_host(), remote_host);
			assert_eq!(s.focus_id(), Some(id));
			assert_host_layouts(&s);
		}
	}

	#[test]
	fn missing_routed_type_leaves_host_and_layout_unchanged() {
		let (mut s, _, _, remote) = routing_session();
		let tabs = s.tabs.len();
		let panes = s.panes.len();
		assert_eq!(
			s.routed_plugin_block(
				super::LOCAL,
				"hello.missing",
				Vec::new(),
				None,
				super::Where::Default,
			),
			None,
		);
		assert_eq!(s.current_host(), 1);
		assert_eq!(s.focus_id(), Some(remote));
		assert_eq!((s.tabs.len(), s.panes.len()), (tabs, panes));
		assert_host_layouts(&s);
	}

	#[test]
	fn same_host_split_target_and_new_tab_are_preserved() {
		use crate::{layout::Dir, session::file::Where};
		let (mut s, host, _, target) = routing_session();
		let tab = s.tab().unwrap().id;
		let id = s
			.new_plugin_block(host, "hello.counter", Vec::new(), None, Where::Split(target, Dir::Left))
			.unwrap();
		assert_eq!(s.tab().unwrap().id, tab);
		assert_eq!(s.tab().unwrap().root.leaves(), vec![id, target]);
		let id = s
			.new_plugin_block(host, "hello.counter", Vec::new(), None, Where::Tab)
			.unwrap();
		assert_ne!(s.tab().unwrap().id, tab);
		assert_eq!(s.tab().unwrap().root.leaves(), vec![id]);
		assert_host_layouts(&s);
	}

	#[test]
	fn a_block_over_a_pane_gives_that_pane_its_slot_back_when_it_closes() {
		use crate::{layout::Axis, session::file::Where};
		let (mut s, _, local, _) = routing_session();
		s.switch_host(super::LOCAL);
		s.split(Axis::Row);
		let beside = s.focus_id().unwrap();
		s.focus(local);
		let tab = s.tab().unwrap().id;
		let before = s.tab().unwrap().root.clone();
		let id = s
			.new_plugin_block(super::LOCAL, "hello.counter", Vec::new(), None, Where::Over(local))
			.unwrap();
		assert_eq!(s.tab().unwrap().id, tab);
		assert_eq!(s.tab().unwrap().root.leaves(), vec![id, beside], "in the pane's slot");
		assert_eq!(s.focus_id(), Some(id));
		assert!(s.parked(local), "the covered pane is out of sight");
		assert!(s.pane(local).is_some(), "and keeps running");
		assert_host_layouts(&s);
		s.close_pane(id);
		assert!(s.pane(id).is_none());
		assert_eq!(s.tab().unwrap().id, tab);
		assert_eq!(s.tab().unwrap().root, before, "back in the same split, under its own id");
		assert_eq!(s.focus_id(), Some(local));
		assert!(!s.parked(local));
		assert_host_layouts(&s);
		// A tab's only pane: the block takes the whole tab, then gives it back.
		s.close_pane(beside);
		let id = s
			.new_plugin_block(super::LOCAL, "hello.counter", Vec::new(), None, Where::Over(local))
			.unwrap();
		assert_eq!(s.tab().unwrap().root.leaves(), vec![id]);
		s.close_pane(id);
		assert_eq!(s.tab().unwrap().id, tab, "the tab stays");
		assert_eq!(s.tab().unwrap().root.leaves(), vec![local]);
		assert_eq!(s.focus_id(), Some(local));
		// Dealt back while covered, it stays where it was dealt: the block
		// just closes.
		let id = s
			.new_plugin_block(super::LOCAL, "hello.counter", Vec::new(), None, Where::Over(local))
			.unwrap();
		assert!(s.deal(local));
		s.close_pane(id);
		assert_eq!(s.tab().unwrap().root.leaves(), vec![local]);
		assert!(!s.parked(local));
	}

	#[test]
	fn closing_the_tab_of_blocks_over_a_pane_closes_it_as_it_was_under_them() {
		use crate::{
			layout::Axis,
			session::{file::Where, hosts::native},
		};
		let (mut s, _, local, _) = routing_session();
		s.switch_host(super::LOCAL);
		s.split(Axis::Row);
		let beside = s.focus_id().unwrap();
		s.focus(local);
		let over = s
			.new_plugin_block(super::LOCAL, "hello.counter", Vec::new(), None, Where::Over(local))
			.unwrap();
		let top = s
			.new_plugin_block(super::LOCAL, "hello.counter", Vec::new(), None, Where::Over(over))
			.unwrap();
		assert_eq!(s.tab().unwrap().root.leaves(), vec![top, beside]);
		assert!(s.parked(local) && s.parked(over));
		// Published with the structure, so `tern close` and other windows
		// give the pane back too.
		assert_eq!(s.structure(super::LOCAL).covers, [
			(native(over), native(local)),
			(native(top), native(over))
		]);
		s.close_tab(s.nav.active);
		for pane in [local, over, top, beside] {
			assert!(s.pane(pane).is_none(), "nothing left in the deck");
		}
		assert!(s.reopen_closed_tab(None));
		let leaves = s.tab().unwrap().root.leaves();
		assert_eq!(leaves.len(), 2);
		assert!(
			leaves
				.iter()
				.all(|&id| s.pane(id).is_some_and(|p| p.plugin.is_none())),
			"the covered shell back in its slot, beside the other"
		);
		assert_host_layouts(&s);
	}

	#[test]
	fn plugin_block_rows_need_a_ready_type() {
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		assert_eq!(
			s.new_plugin_block(super::LOCAL, "hello.counter", Vec::new(), None, super::Where::Default),
			None
		);
		let catalog = Catalog {
			plugins: vec![Entry {
				id: "hello".into(),
				icon: "sparkle".into(),
				status: Status::Ready,
				host: true,
				blocks: vec![tern_plugins::catalog::BlockType {
					id: "counter".into(),
					title: "Counter".into(),
					icon: "puzzle".into(),
					palette: true,
					..Default::default()
				}],
				..Entry::default()
			}],
			..Catalog::default()
		};
		s.hear_catalog(super::LOCAL, Some(&catalog.to_json()));
		let id = s
			.new_plugin_block(
				super::LOCAL,
				"hello.counter",
				vec!["3".into()],
				None,
				super::Where::Default,
			)
			.expect("a block");
		let pane = s.pane(id).expect("the pane");
		assert_eq!(pane.plugin.as_ref().map(|p| p.args.clone()), Some(vec![String::from("3")]));
		assert_eq!(pane.title().as_deref(), Some("Counter"));
		assert_eq!(pane.icon(), tern_icons::Icon::Puzzle.any());
		assert!(!pane.runs_program(), "closing a block asks nothing");
		assert_eq!(s.focus_id(), Some(id));
	}

	#[test]
	fn an_open_block_wears_its_package_icon_as_the_file_changes() {
		let catalog = |svg: &str| {
			let key = tern_surface::icons::package_key("iconic", "mark", svg);
			let catalog = Catalog {
				plugins: vec![Entry {
					id: "iconic".into(),
					icon: key.clone(),
					icons: [("mark".to_owned(), svg.to_owned())].into(),
					status: Status::Ready,
					host: true,
					blocks: vec![tern_plugins::catalog::BlockType {
						id: "b".into(),
						title: "B".into(),
						icon: key,
						palette: true,
						..Default::default()
					}],
					..Entry::default()
				}],
				..Catalog::default()
			};
			catalog.to_json()
		};
		let old = "<svg viewBox='0 0 16 16' stroke='currentColor'><path d='M2 8h12'/></svg>";
		let new = "<svg viewBox='0 0 16 16' stroke='currentColor'><path d='M8 2v12'/></svg>";
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		s.hear_catalog(super::LOCAL, Some(&catalog(old)));
		let id = s
			.new_plugin_block(super::LOCAL, "iconic.b", Vec::new(), None, super::Where::Default)
			.expect("a block");
		let first = s.pane(id).expect("the pane").icon();
		assert_ne!(first, tern_icons::Icon::Puzzle.any(), "the package's icon");

		s.hear_catalog(super::LOCAL, Some(&catalog(new)));
		let drawn = s.pane(id).expect("the pane").icon();
		let key = tern_surface::icons::package_key("iconic", "mark", new);
		assert_eq!(Some(drawn), tern_surface::icons::resolve(&key), "the edited file");
		assert_ne!(drawn, first);
	}
}
