//! tmux clients running in panes (plain `tmux`, not control mode).
//!
//! The daemon watches the tmux session a pane's tmux client shows and tells
//! the window what it shows ([`TmuxView`], `Update::Tmux`): the session's
//! windows for a native status line, and where the visible tmux panes whose
//! programs speak TSP sit in the client's grid. Each tmux pane speaking TSP
//! is mirrored by a daemon pane of its own (a "shadow" pane, fed that tmux
//! pane's output): the window keeps a [`Mirror`] terminal per shadow pane
//! of the session ([`TmuxView::mirrors`]) on the host [`Pane`], and the view
//! draws the ones in sight ([`TmuxView::overlays`]) over the host's grid
//! (`view::tmux`). Keys always go to the tmux client in the host pane;
//! pointer input in an overlay goes to its mirror, whose link writes to the
//! tmux pane.

use stencil_term::{Config, SurfaceClock, Terminal};

use super::{Pane, Session, hosts};
use crate::daemon::{
	client::Client,
	wire::{TmuxOverlay, TmuxView},
};

/// What the tmux client running in a pane shows, with the mirrors of its
/// session's TSP-speaking tmux panes.
pub struct Tmux {
	/// What it shows, its ids tagged for the session: every
	/// [`TmuxOverlay::pane`] and [`TmuxView::mirrors`] entry names a
	/// [`Mirror::id`].
	pub view:    TmuxView,
	/// One per [`TmuxView::mirrors`] entry, in its order.
	pub mirrors: Vec<Mirror>,
}

/// A daemon pane mirroring one tmux pane whose program speaks TSP.
pub struct Mirror {
	/// Its session-tagged id (the overlay grid's key).
	pub id:   u64,
	/// Its terminal; `None` until the daemon's snapshot of it arrives, or
	/// after its program left.
	pub term: Option<Terminal>,
}

impl Tmux {
	/// Mirror `id`.
	pub fn mirror(&self, id: u64) -> Option<&Mirror> {
		self.mirrors.iter().find(|m| m.id == id)
	}

	/// Mirror `id`, mutably.
	pub fn mirror_mut(&mut self, id: u64) -> Option<&mut Mirror> {
		self.mirrors.iter_mut().find(|m| m.id == id)
	}

	/// Overlay `id` as the view places it.
	pub fn overlay(&self, id: u64) -> Option<&TmuxOverlay> {
		self.view.overlays.iter().find(|o| o.pane == id)
	}
}

/// `view` with its daemon pane ids tagged for host `host`.
pub(super) fn tagged(host: hosts::HostId, mut view: TmuxView) -> TmuxView {
	for overlay in &mut view.overlays {
		overlay.pane = hosts::tagged(host, overlay.pane);
	}
	for id in &mut view.mirrors {
		*id = hosts::tagged(host, *id);
	}
	view
}

impl Pane {
	/// Mirror `id` of the tmux client running in this pane, mutably.
	fn mirror_mut(&mut self, id: u64) -> Option<&mut Mirror> {
		self.tmux.as_mut()?.mirror_mut(id)
	}
}

impl Session {
	/// The daemon told what the tmux client in pane `pane` shows now
	/// (`view`, its ids tagged; `None`: no tmux client runs there any
	/// more). Mirrors the view still names keep their terminals; new ones
	/// take theirs from the daemon's snapshot (`config`: the screen
	/// settings), or on a later poll once it comes; the daemon forgets
	/// those it no longer names.
	pub(super) fn hear_tmux(
		&mut self,
		daemon: &Client,
		pane: u64,
		view: Option<TmuxView>,
		config: &Config,
	) {
		let Some(p) = self.pane_mut(pane) else {
			return;
		};
		let mut old = p.tmux.take().map_or_default(|t| t.mirrors);
		if let Some(view) = view {
			let mirrors = view
				.mirrors
				.iter()
				.map(|&id| {
					let found = old.iter().position(|m| m.id == id);
					match found {
						Some(at) => old.swap_remove(at),
						None => {
							Mirror { id, term: daemon.take_terminal(hosts::native(id), config.clone()) }
						},
					}
				})
				.collect();
			p.tmux = Some(Tmux { view, mirrors });
		}
		for gone in old {
			tracing::debug!(id = gone.id, "tmux pane mirror dropped");
			daemon.forget(hosts::native(gone.id));
		}
	}

	/// The pane whose tmux client shows the tmux pane mirror `id` mirrors.
	pub fn mirror_host(&self, id: u64) -> Option<u64> {
		self
			.panes
			.iter()
			.find(|p| p.tmux.as_ref().is_some_and(|t| t.mirror(id).is_some()))
			.map(|p| p.id)
	}

	/// Mirror `id`'s terminal.
	pub fn mirror_term(&self, id: u64) -> Option<&Terminal> {
		self
			.panes
			.iter()
			.find_map(|p| p.tmux.as_ref()?.mirror(id))?
			.term
			.as_ref()
	}

	/// Mirror `id`'s terminal, mutably.
	pub fn mirror_term_mut(&mut self, id: u64) -> Option<&mut Terminal> {
		self
			.panes
			.iter_mut()
			.find_map(|p| p.mirror_mut(id))?
			.term
			.as_mut()
	}

	/// Pane `pane`'s terminal, or mirror `pane`'s when no pane has that id.
	pub fn term_or_mirror(&self, pane: u64) -> Option<&Terminal> {
		match self.pane(pane) {
			Some(pane) => pane.term.as_ref(),
			None => self.mirror_term(pane),
		}
	}

	/// [`Self::term_or_mirror`], mutably.
	pub fn term_or_mirror_mut(&mut self, pane: u64) -> Option<&mut Terminal> {
		if self.pane(pane).is_some() {
			return self.pane_mut(pane)?.term.as_mut();
		}
		self.mirror_term_mut(pane)
	}

	/// Shows window `@window` of the tmux session pane `pane`'s tmux client
	/// shows (a click on its native status line).
	pub fn tmux_window(&self, pane: u64, window: u32) {
		if let Some(client) = self
			.host(hosts::host_of(pane))
			.and_then(|h| h.link.client.as_ref())
		{
			client.tmux_window(hosts::native(pane), window);
		}
	}

	/// Makes the tmux pane mirror `id` mirrors the active pane of its tmux
	/// window (a press into its overlay), so the keys typed into its host
	/// pane reach its program.
	pub fn tmux_select(&self, id: u64) {
		if let Some(client) = self
			.host(hosts::host_of(id))
			.and_then(|h| h.link.client.as_ref())
		{
			client.tmux_pane(hosts::native(id));
		}
	}

	/// Whether a mirror's output waits past the last poll's parse budget
	/// ([`Terminal::backlogged`]).
	pub(super) fn mirrors_backlogged(&self) -> bool {
		self.mirror_terms().any(Terminal::backlogged)
	}

	/// When the first held synchronized update among the mirrors of hosts
	/// not held back times out ([`Terminal::sync_deadline`]).
	pub(super) fn mirrors_sync_deadline(&self, held: &[hosts::HostId]) -> Option<web_time::Instant> {
		self
			.panes
			.iter()
			.filter(|p| !held.contains(&hosts::host_of(p.id)))
			.filter_map(|p| p.tmux.as_ref())
			.flat_map(|t| &t.mirrors)
			.filter_map(|m| m.term.as_ref()?.sync_deadline())
			.min()
	}

	/// Every mirror's terminal.
	fn mirror_terms(&self) -> impl Iterator<Item = &Terminal> {
		self
			.panes
			.iter()
			.filter_map(|p| p.tmux.as_ref())
			.flat_map(|t| &t.mirrors)
			.filter_map(|m| m.term.as_ref())
	}

	/// Parses the queued output of the mirrors of the panes in `visible`
	/// whose hosts are not `held` back (a mirror out of sight is pumped too:
	/// its program keeps drawing), each told whether its overlay shows;
	/// what the programs raise for the embedder is the host pane's tmux
	/// client's business, so it is dropped. A mirror whose program left
	/// ends. True when a screen has something new to draw.
	pub(super) fn pump_mirrors(
		&mut self,
		visible: &[u64],
		held: &[hosts::HostId],
		clock: SurfaceClock,
	) -> bool {
		let policy = self.settings.clipboard_policy();
		let hyperlinks = self.settings.hyperlinks != crate::settings::Permission::Deny;
		#[cfg(native)]
		let parsed = self.parse_wake();
		let now = clock.now_ms();
		let mut screens = false;
		for pane in &mut self.panes {
			if held.contains(&hosts::host_of(pane.id)) {
				continue;
			}
			let shown = visible.contains(&pane.id);
			let Some(tmux) = pane.tmux.as_mut() else {
				continue;
			};
			for mirror in &mut tmux.mirrors {
				let Some(term) = mirror.term.as_mut() else {
					continue;
				};
				#[cfg(native)]
				if !Self::prepare_pump(term, clock, now, parsed.as_ref()) {
					continue;
				}
				#[cfg(wasm)]
				term.set_surface_clock_ms(clock, now);
				let overlaid = shown && tmux.view.overlays.iter().any(|o| o.pane == mirror.id);
				term.set_visible(overlaid);
				let screen = term.screen_mut();
				screen.set_clipboard_policy(policy);
				screen.set_allow_hyperlinks(hyperlinks);
				screens |= term.pump();
				drop(term.events());
				if term.exit_status().is_some() {
					tracing::debug!(id = mirror.id, "tmux pane mirror ended");
					mirror.term = None;
					screens = true;
				}
			}
		}
		screens
	}
}
