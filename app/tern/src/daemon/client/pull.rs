//! The window's half of pulled pane screens ([`wire::PULL_LEVEL`]): which
//! pane's screen to ask the daemon for next ([`Request::Sync`]), which
//! scrollback page ([`Request::HistoryPage`]), and what to say it shows
//! ([`Request::Shown`]). It only decides; [`super::Shared`] sends what it
//! asks for and keeps the mirrors.
//!
//! Each pane's mirror (its inbox and screen) outlives a connection: after a
//! reconnect within the same daemon run the window asks for only the output
//! its mirror missed (`have`), else for a fresh screen.

use std::collections::HashMap;

use crate::daemon::{
	sync::SyncCursor,
	wire::{self, Request},
};

/// The most [`Request::Sync`]s in flight: the link carries one pane's
/// screen while the daemon builds the next, and a pane the user turns to
/// waits behind at most these.
pub(super) const SYNCS: usize = 2;

/// The most bytes of scrollback one [`Request::HistoryPage`] asks for.
pub(super) const PAGE: u32 = 256 << 10;

/// Where a pane's mirror stands on the current connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
	/// It waits for its turn to be synced (or, from a daemon that pushes,
	/// for the screen it sends).
	Due,
	/// Its [`Request::Sync`] is in flight.
	Asked,
	/// In sync: the daemon sends its output as it comes.
	Synced,
}

/// One pane's mirror, as far as syncing goes.
#[derive(Debug)]
struct Mirror {
	/// Where it stands.
	phase:      Phase,
	/// Sync cursor `(epoch, seq, numbering)` of this mirror; `None` until
	/// synced or spawned in the current daemon run.
	cursor:     Option<SyncCursor>,
	/// The absolute line its next older scrollback page ends before.
	before:     u64,
	/// Older scrollback remains at the daemon.
	more:       bool,
	/// Its first page is still to come without the view asking.
	first:      bool,
	/// The view scrolled to the top of its scrollback: the next older page
	/// is wanted.
	wanted:     bool,
	/// The window holds a terminal for it, or a screen that becomes one (it
	/// started the pane, or the pane's screen came once): after a reconnect
	/// it syncs again whether or not the window ever said its order.
	held:       bool,
	/// It is only an outline ([`stencil_term::Screen::outline`]): output
	/// goes on reaching it, but drawing it takes a fresh screen.
	outline:    bool,
	/// Its pane sleeps ([`wire::Reply::Hibernated`]) and no live screen came
	/// since: syncing it again waits until the window shows it.
	asleep:     bool,
	/// A [`Request::RestartPane`] of it is in flight on this connection:
	/// what comes of that tells whether the daemon runs it, not the answer
	/// to a sync asked for before.
	restarting: bool,
	/// Image blobs its screen asked for that have not come, each with the
	/// connection asked ([`Pull::generation`]).
	blobs:      Vec<(u64, String)>,
}

impl Mirror {
	/// A mirror with nothing in it yet.
	const fn due() -> Self {
		Self {
			phase:      Phase::Due,
			cursor:     None,
			before:     0,
			more:       false,
			first:      false,
			wanted:     false,
			held:       false,
			outline:    false,
			asleep:     false,
			restarting: false,
			blobs:      Vec::new(),
		}
	}
}

/// The sync scheduler of one daemon connection's panes (kept across its
/// reconnects).
#[derive(Debug, Default)]
pub(super) struct Pull {
	/// The daemon of the current connection lets the window pull.
	on:         bool,
	/// A connection is up (welcomed, not lost since).
	live:       bool,
	/// The daemon run the mirrors' `seq`s count in (the last
	/// [`wire::Reply::Panes`]'s).
	epoch:      Option<u64>,
	/// The current connection's [`wire::Reply::Panes`] came.
	listed:     bool,
	/// The panes the window may sync, in the daemon's order.
	panes:      Vec<u64>,
	/// Every pane's mirror the window keeps.
	mirrors:    HashMap<u64, Mirror>,
	/// The panes in the order the window wants their screens
	/// ([`Self::prioritize`]).
	order:      Vec<u64>,
	/// How many of `order` are on screen.
	shown:      usize,
	/// An explicit request for all screens in the daemon's order. A window
	/// with a layout instead names every pane it can actually consume.
	all:        bool,
	/// The panes the window needs whole, the others' mirrors being outlines
	/// ([`stencil_term::Screen::outline`]); `None`: it needs every one.
	whole:      Option<Vec<u64>>,
	/// What the last [`Request::Shown`] on this connection said.
	told:       Option<Vec<u64>>,
	/// The scrollback page in flight: its pane and the request's name
	/// ([`Request::HistoryPage`]'s `request`).
	page:       Option<(u64, u64)>,
	/// Names the latest [`Request::HistoryPage`], counting up from 1 across
	/// connections.
	request:    u64,
	/// Counts connections (bumped as one is welcomed or lost): what was
	/// asked on an earlier one must not reach a later one.
	generation: u64,
}

impl Pull {
	/// A new connection's daemon welcomed the window at protocol `version`:
	/// every mirror waits to be synced again, and the daemon hears what the
	/// window shows.
	pub(super) fn welcomed(&mut self, version: u32, out: &mut Vec<Request>) {
		self.on = version >= wire::PULL_LEVEL;
		if version < wire::SURFACE_CHUNKS_LEVEL {
			self.whole = None;
		}
		self.restart();
		self.live = true;
		self.tell_shown(out);
	}

	/// The connection dropped: what was in flight is gone with it, and no
	/// mirror is in sync until the next connection syncs it.
	pub(super) fn lost(&mut self) {
		self.restart();
		self.live = false;
	}

	/// The connection the requests asked for now are for.
	pub(super) const fn generation(&self) -> u64 {
		self.generation
	}

	/// Forgets what was in flight on the last connection. A scrollback page
	/// is due again: a mirror that resumes by replay gets no fresh screen to
	/// start its paging over, and the page may hold a surface's anchor.
	fn restart(&mut self) {
		self.generation += 1;
		self.listed = false;
		self.told = None;
		if let Some((pane, _)) = self.page.take()
			&& let Some(mirror) = self.mirrors.get_mut(&pane)
		{
			mirror.first = true;
		}
		for mirror in self.mirrors.values_mut() {
			mirror.phase = Phase::Due;
			mirror.wanted = false;
			mirror.restarting = false;
		}
	}

	/// The daemon (run `epoch`) lists the panes the window may sync.
	pub(super) fn listed(&mut self, epoch: u64, mut panes: Vec<u64>, out: &mut Vec<Request>) {
		if !self.on {
			return;
		}
		// One this connection synced already (the window just started it)
		// stays. So does one whose screen the window holds: the list alone
		// does not end it (its start may still be on its way), the answer to
		// its sync does ([`Self::synced`]'s `gone`).
		self.mirrors.retain(|pane, m| {
			let kept = m.phase == Phase::Synced || m.held || m.asleep;
			if kept && !panes.contains(pane) {
				panes.push(*pane);
			}
			kept || panes.contains(pane)
		});
		for &pane in &panes {
			let mirror = self.mirrors.entry(pane).or_insert_with(Mirror::due);
			if mirror.phase == Phase::Synced {
				// A pane this connection already synced counts in `epoch`.
				let prev = mirror.cursor.unwrap_or_default();
				mirror.cursor = Some(SyncCursor::new(epoch, prev.seq, prev.numbering));
			} else if mirror.cursor.is_some_and(|c| !c.same_epoch(epoch)) {
				// Output counts of another run say nothing about this one's.
				mirror.cursor = None;
			}
		}
		self.epoch = Some(epoch);
		self.panes = panes;
		self.listed = true;
		self.pump(out);
	}

	/// Pane `pane`'s output up to `seq` reached its mirror. One that waits
	/// for a fresh screen ([`Self::refresh`]) has nothing to resume from
	/// whatever still reaches it.
	pub(super) fn output(&mut self, pane: u64, seq: u64) {
		if self.on
			&& let Some(mirror) = self.mirrors.get_mut(&pane)
			&& (mirror.phase != Phase::Due || mirror.cursor.is_some())
		{
			let epoch = self.epoch.unwrap_or(0);
			mirror.cursor = Some(
				mirror
					.cursor
					.map_or_else(|| SyncCursor::new(epoch, seq, 0), |c| c.with_seq(seq)),
			);
		}
	}

	/// Pane `pane`'s screen came. One from a daemon that pushes puts its
	/// mirror in sync; a pulled one's [`wire::Reply::Synced`] follows. True
	/// when the window needs only its outline.
	#[must_use]
	pub(super) fn snapshot(&mut self, pane: u64) -> bool {
		if !self.on {
			self.mirrors.entry(pane).or_insert_with(Mirror::due).phase = Phase::Synced;
			return false;
		}
		self.drop_page(pane);
		let outline = !self.needs_whole(pane);
		let mirror = self.mirrors.entry(pane).or_insert_with(Mirror::due);
		// A live screen: the pane is awake again, and asks for its images.
		mirror.asleep = false;
		mirror.held = true;
		mirror.outline = outline;
		mirror.blobs.clear();
		outline
	}

	/// Whether the window needs pane `pane`'s whole screen.
	fn needs_whole(&self, pane: u64) -> bool {
		self
			.whole
			.as_ref()
			.is_none_or(|whole| whole.contains(&pane))
	}

	/// Whether pane `pane`'s mirror may be cut down to its outline: it is
	/// whole, the window does not need it so, its daemon sends screens when
	/// asked, and none is on its way.
	pub(super) fn can_outline(&self, pane: u64) -> bool {
		self.on
			&& !self.needs_whole(pane)
			&& self
				.mirrors
				.get(&pane)
				.is_some_and(|m| !m.outline && !m.asleep && m.phase != Phase::Asked)
	}

	/// Pane `pane`'s mirror was cut down to its outline
	/// ([`Self::can_outline`]): no scrollback is due for it.
	pub(super) fn outlined(&mut self, pane: u64, out: &mut Vec<Request>) {
		if let Some(mirror) = self.mirrors.get_mut(&pane) {
			mirror.outline = true;
			mirror.blobs.clear();
			self.drop_page(pane);
			self.pump(out);
		}
	}

	/// Pane `pane`'s screen lacks image blobs `ids`.
	pub(super) fn want_blobs(&mut self, pane: u64, ids: Vec<String>, out: &mut Vec<Request>) {
		if let Some(mirror) = self.mirrors.get_mut(&pane) {
			let asked = ids.iter().map(|id| (self.generation, id.clone()));
			mirror.blobs.extend(asked);
		}
		out.push(Request::Blobs { pane, ids });
	}

	/// Image blob `id` came for pane `pane`.
	pub(super) fn blob(&mut self, pane: u64, id: &str) {
		if let Some(mirror) = self.mirrors.get_mut(&pane) {
			mirror.blobs.retain(|(_, wanted)| wanted != id);
		}
	}

	/// Pane `pane` keeps the screen it had: image blobs that one asked an
	/// earlier connection for, and never got, are asked of this one.
	pub(super) fn kept(&mut self, pane: u64, out: &mut Vec<Request>) {
		let Some(mirror) = self.mirrors.get_mut(&pane) else {
			return;
		};
		let lost = mirror
			.blobs
			.extract_if(.., |(asked, _)| *asked != self.generation);
		let ids: Vec<String> = lost.map(|(_, id)| id).collect();
		if !ids.is_empty() {
			self.want_blobs(pane, ids, out);
		}
	}

	/// Stops waiting for pane `pane`'s scrollback page: it was asked of a
	/// screen the mirror no longer shows.
	fn drop_page(&mut self, pane: u64) {
		self.page.take_if(|(of, _)| *of == pane);
	}

	/// Pane `pane` sleeps: what the window shows of it came
	/// ([`wire::Reply::Hibernated`]), so its mirror is in sync, but the
	/// window holds no live terminal a reconnect must sync again unless the
	/// pane is on screen.
	pub(super) fn hibernated(&mut self, pane: u64, out: &mut Vec<Request>) {
		if !self.on {
			return;
		}
		if !self.panes.contains(&pane) {
			self.panes.push(pane);
		}
		// Neither the cursor nor outstanding scrollback pages from the
		// retired live terminal can be used with a frozen screen. The window
		// may keep the one it has, and what that asked for ([`Self::kept`]).
		let mirror = self.mirrors.entry(pane).or_insert_with(Mirror::due);
		let blobs = std::mem::take(&mut mirror.blobs);
		*mirror = Mirror { phase: Phase::Synced, asleep: true, blobs, ..Mirror::due() };
		if self.page.take_if(|(of, _)| *of == pane).is_some() {
			// No history reply is due to release the one shared page slot.
			self.pump(out);
		}
	}

	/// The window asks the daemon to restart pane `pane`: its screen comes
	/// with the new program, or [`Self::restart_failed`] says that none does.
	/// A reconnect asks for a fresh snapshot rather than replaying against a
	/// discarded inbox.
	pub(super) fn restarting(&mut self, pane: u64) {
		let mirror = self.mirrors.entry(pane).or_insert_with(Mirror::due);
		mirror.cursor = None;
		mirror.held = true;
		mirror.restarting = true;
		if self.on && !self.panes.contains(&pane) {
			self.panes.push(pane);
		}
	}

	/// The daemon could not restart pane `pane`: one not in sync is asked for
	/// again with the next [`Self::pump`].
	pub(super) fn restart_failed(&mut self, pane: u64) {
		if let Some(mirror) = self.mirrors.get_mut(&pane) {
			mirror.restarting = false;
		}
	}

	/// The mirrors of `panes` lost cells the daemon still has: each is synced
	/// again from a fresh screen, not from the output it missed. A sleeping
	/// pane's comes as it wakes, and one whose sync is in flight is left to
	/// it.
	pub(super) fn refresh(&mut self, panes: &[u64], out: &mut Vec<Request>) {
		if !self.on {
			return;
		}
		for pane in panes {
			if let Some(mirror) = self.mirrors.get_mut(pane)
				&& !mirror.asleep
				&& mirror.phase != Phase::Asked
			{
				mirror.cursor = None;
				mirror.phase = Phase::Due;
			}
		}
		self.pump(out);
	}

	/// A new sleeping screen asks for its own images. The daemon never
	/// answers requests for blobs it no longer has.
	pub(super) fn replace_cold_screen(&mut self, pane: u64) {
		if let Some(mirror) = self.mirrors.get_mut(&pane)
			&& mirror.asleep
		{
			mirror.blobs.clear();
		}
	}

	/// The window dropped sleeping pane `pane`'s mirror: it is synced afresh
	/// (no output to resume from) once the window shows the pane again.
	pub(super) fn evict_hibernated(&mut self, pane: u64) {
		let Some(mirror) = self.mirrors.get_mut(&pane).filter(|m| m.asleep) else {
			return;
		};
		mirror.blobs.clear();
		// Leave a sync already in flight alone.
		if mirror.phase == Phase::Synced {
			mirror.phase = Phase::Due;
		}
	}

	/// Pane `pane` is in sync at output `seq` (`lines`: where its first
	/// scrollback page ends, in the daemon's scrollback numbering
	/// `numbering`; `replayed`: its mirror kept its screen, and its paging
	/// goes on as it was), or `gone`. True when that ends a pane whose screen
	/// the window holds: not one started again since it was asked for.
	pub(super) fn synced(
		&mut self,
		pane: u64,
		(seq, lines, numbering): (u64, u64, u64),
		replayed: bool,
		gone: bool,
		out: &mut Vec<Request>,
	) -> bool {
		if !self.on {
			return false;
		}
		let mut ended = false;
		if gone {
			match self.mirrors.get_mut(&pane) {
				// Started since it was asked for.
				Some(mirror) if mirror.phase == Phase::Synced => {},
				Some(mirror) if mirror.restarting => mirror.phase = Phase::Due,
				mirror => {
					ended = mirror.is_some_and(|m| m.held || m.asleep);
					self.forget(pane);
				},
			}
		} else {
			if !self.panes.contains(&pane) {
				// Another window started it.
				self.panes.push(pane);
			}
			let epoch = self.epoch.unwrap_or(0);
			let mirror = self.mirrors.entry(pane).or_insert_with(Mirror::due);
			mirror.restarting = false;
			// Hibernated already completed this sync without a live
			// cursor. Record scrollback numbering so cold HistoryPage
			// requests can run when lines > 0; reconnect still sends
			// have: None while mirror.asleep is true.
			if mirror.asleep {
				if !replayed {
					mirror.cursor = Some(SyncCursor::new(epoch, seq, numbering));
					mirror.before = lines;
					mirror.more = lines > 0;
					mirror.first = mirror.more;
					mirror.wanted = false;
					self.drop_page(pane);
				}
				self.pump(out);
				return false;
			}
			mirror.phase = Phase::Synced;
			mirror.held = true;
			if replayed {
				let prev_numbering = mirror.cursor.map_or(0, |c| c.numbering);
				mirror.cursor = Some(SyncCursor::new(epoch, seq, prev_numbering));
				self.kept(pane, out);
			} else {
				// A fresh screen: its scrollback starts over, and a page in
				// flight is not coming (the daemon renumbered the scrollback
				// under it and sent this screen instead) or is of the last one.
				mirror.cursor = Some(SyncCursor::new(epoch, seq, numbering));
				mirror.before = lines;
				mirror.more = lines > 0;
				mirror.first = mirror.more;
				mirror.wanted = false;
				self.drop_page(pane);
			}
		}
		self.pump(out);
		ended
	}

	/// Pane `pane`'s scrollback page came, answering `request`: older lines
	/// start at `top`, in the daemon's scrollback numbering `numbering`, and
	/// `more` remain (a page nothing asked for, as a daemon that pushes sends
	/// its whole scrollback, changes nothing). False when the page is of a
	/// screen before the one the mirror shows, whose scrollback it must not
	/// join. One naming no request (0, from an older daemon) cannot be told
	/// apart and passes.
	#[must_use]
	pub(super) fn paged(
		&mut self,
		pane: u64,
		request: u64,
		(top, numbering): (u64, u64),
		more: bool,
		out: &mut Vec<Request>,
	) -> bool {
		if (request != 0 && self.page != Some((pane, request)))
			|| self.mirrors.get(&pane).is_some_and(|m| m.outline)
		{
			return false;
		}
		if !self.on || self.page.is_none_or(|(of, _)| of != pane) {
			return true;
		}
		self.page = None;
		if let Some(mirror) = self.mirrors.get_mut(&pane) {
			mirror.before = top;
			if let Some(cursor) = mirror.cursor.as_mut() {
				*cursor = cursor.with_numbering(numbering);
			}
			mirror.more = more;
		}
		self.pump(out);
		true
	}

	/// The window started pane `pane` itself: its blank screen is in sync.
	pub(super) fn spawned(&mut self, pane: u64) {
		let fresh = Mirror {
			phase: Phase::Synced,
			cursor: Some(SyncCursor::new(self.epoch.unwrap_or(0), 0, 0)),
			held: true,
			..Mirror::due()
		};
		self.mirrors.insert(pane, fresh);
		if self.on && !self.panes.contains(&pane) {
			self.panes.push(pane);
		}
	}

	/// The window no longer keeps pane `pane`.
	pub(super) fn forget(&mut self, pane: u64) {
		self.mirrors.remove(&pane);
		self.panes.retain(|&p| p != pane);
		self.drop_page(pane);
	}

	/// The window wants the panes' screens in `order`, the first `shown`
	/// on screen, and needs only those of `whole` whole (`None`: all).
	pub(super) fn prioritize(
		&mut self,
		order: &[u64],
		shown: usize,
		all: bool,
		whole: Option<&[u64]>,
		out: &mut Vec<Request>,
	) {
		let shown = shown.min(order.len());
		if self.all == all
			&& self.order == order
			&& self.shown == shown
			&& self.whole.as_deref() == whole
		{
			return;
		}
		self.whole = whole.map(<[u64]>::to_vec);
		self.all = all;
		self.order.clear();
		self.order.extend_from_slice(order);
		self.shown = shown;
		self.tell_shown(out);
		self.pump(out);
	}

	/// The view scrolled to the top of pane `pane`'s scrollback.
	pub(super) fn want(&mut self, pane: u64, out: &mut Vec<Request>) {
		if !self.on {
			return;
		}
		if let Some(mirror) = self.mirrors.get_mut(&pane)
			&& mirror.more
			&& !mirror.wanted
			&& self.page.is_none_or(|(of, _)| of != pane)
		{
			mirror.wanted = true;
			self.pump(out);
		}
	}

	/// Whether the daemon runs pane `pane` as far as the window knows: one
	/// that lets the window pull lists the panes it runs after each welcome
	/// ([`wire::Reply::Panes`]), and until that list came every pane counts
	/// as running there. Never for a daemon that pushes its screens.
	pub(super) fn runs(&self, pane: u64) -> bool {
		self.on && (!self.listed || self.panes.contains(&pane))
	}

	/// The daemon run the last list of panes came from.
	pub(super) const fn epoch(&self) -> Option<u64> {
		self.epoch
	}

	/// Whether the daemon listed the panes it runs on this connection, and
	/// pane `pane` is none of them.
	#[cfg(native)]
	pub(super) fn lacks(&self, pane: u64) -> bool {
		self.on && self.listed && !self.panes.contains(&pane)
	}

	/// Pane `pane`'s mirror is current.
	pub(super) fn in_sync(&self, pane: u64) -> bool {
		self
			.mirrors
			.get(&pane)
			.is_some_and(|m| m.phase == Phase::Synced)
	}

	/// Tells the daemon which panes the window shows, when that changed
	/// since it last heard on this connection.
	fn tell_shown(&mut self, out: &mut Vec<Request>) {
		if !self.on || !self.live {
			return;
		}
		let shown = &self.order[..self.shown];
		let unchanged = match &self.told {
			Some(told) => told == shown,
			// Nothing shown yet: nothing to say.
			None => shown.is_empty(),
		};
		if !unchanged {
			out.push(Request::Shown { panes: shown.to_vec() });
			self.told = Some(shown.to_vec());
		}
	}

	/// The panes in the order their screens are wanted: the window's order,
	/// then in the daemon's order the mirrors it already holds (they sync
	/// again after a reconnect even without an order), or every other pane
	/// for an explicit request for all. A daemon may also list programs
	/// outside the window: pulling their screens would charge this window
	/// for output no terminal ever parses, its credit never returned.
	fn queue(&self) -> impl Iterator<Item = u64> + '_ {
		let ordered = self.order.iter().filter(|p| self.panes.contains(p));
		let rest = self.panes.iter().filter(|p| {
			(self.all || self.mirrors.get(p).is_some_and(|m| m.held)) && !self.order.contains(p)
		});
		ordered.chain(rest).copied()
	}

	/// The pane's mirror, when it is in sync.
	fn synced_mirror(&self, pane: u64) -> Option<&Mirror> {
		self.mirrors.get(&pane).filter(|m| m.phase == Phase::Synced)
	}

	/// Asks for what is due while there is room in flight.
	pub(super) fn pump(&mut self, out: &mut Vec<Request>) {
		let Some(epoch) = self.epoch.filter(|_| self.on && self.listed) else {
			return;
		};
		// An outline the window needs whole now, also one whose sync was
		// under way as it came to: no replay fills it in.
		let whole = self.whole.as_deref();
		for (pane, mirror) in &mut self.mirrors {
			if mirror.outline
				&& mirror.phase != Phase::Asked
				&& whole.is_none_or(|whole| whole.contains(pane))
			{
				mirror.phase = Phase::Due;
				mirror.cursor = None;
			}
		}
		let on_screen = &self.order[..self.shown];
		let asked = self
			.mirrors
			.values()
			.filter(|m| m.phase == Phase::Asked)
			.count();
		if asked < SYNCS {
			let due: Vec<u64> = self
				.queue()
				.filter(|p| {
					self.mirrors.get(p).is_some_and(|m| {
						m.phase == Phase::Due && !m.restarting && (!m.asleep || on_screen.contains(p))
					})
				})
				.take(SYNCS - asked)
				.collect();
			for pane in due {
				let Some(mirror) = self.mirrors.get_mut(&pane) else {
					continue;
				};
				mirror.phase = Phase::Asked;
				out.push(Request::Sync {
					pane,
					epoch,
					have: mirror
						.cursor
						.filter(|c| !mirror.asleep && c.same_epoch(epoch))
						.map(|c| c.seq),
				});
			}
		}
		if self.page.is_some() {
			return;
		}
		let first = |m: &Mirror| m.first && m.more && !m.outline;
		let wanted = |m: &Mirror| m.wanted && m.more && !m.outline;
		// Sleeping panes off screen wait to be shown, not for their pages.
		let all_synced = self.queue().all(|p| {
			self.synced_mirror(p).is_some() || self.mirrors.get(&p).is_some_and(|m| m.asleep)
		});
		// The first page of a pane on screen, then a page the view scrolled
		// to, then (once every screen came) the others' first pages.
		let next = self.order[..self.shown]
			.iter()
			.copied()
			.find(|&p| self.synced_mirror(p).is_some_and(first))
			.or_else(|| {
				self
					.queue()
					.find(|&p| self.synced_mirror(p).is_some_and(wanted))
			})
			.or_else(|| {
				all_synced
					.then(|| {
						self
							.queue()
							.find(|&p| self.synced_mirror(p).is_some_and(first))
					})
					.flatten()
			});
		let Some(pane) = next else {
			return;
		};
		let Some(mirror) = self.mirrors.get_mut(&pane) else {
			return;
		};
		mirror.first = false;
		mirror.wanted = false;
		self.request += 1;
		self.page = Some((pane, self.request));
		out.push(Request::HistoryPage {
			pane,
			before: mirror.before,
			max: PAGE,
			generation: mirror.cursor.map_or(0, |c| c.numbering),
			request: self.request,
		});
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Every pane syncs, but only those needed whole page their scrollback.
	#[test]
	fn outlines_sync_without_their_scrollback() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::SURFACE_CHUNKS_LEVEL, &mut out);
		pull.listed(7, vec![1, 2, 3, 4], &mut out);
		pull.prioritize(&[1, 2, 3, 4], 1, false, Some(&[1]), &mut out);
		let (mut synced, mut paged) = (Vec::new(), Vec::new());
		while let Some(request) = out.pop() {
			match request {
				Request::Sync { pane, .. } => {
					synced.push(pane);
					assert_eq!(pull.snapshot(pane), pane != 1);
					pull.synced(pane, (5, 100, 1), false, false, &mut out);
				},
				Request::HistoryPage { pane, request, .. } => {
					paged.push(pane);
					assert!(pull.paged(pane, request, (0, 1), false, &mut out));
				},
				_ => {},
			}
		}
		synced.sort_unstable();
		assert_eq!((synced, paged), (vec![1, 2, 3, 4], vec![1]));
	}

	/// An outline needed whole takes a fresh screen, never a replay: also
	/// when that comes up between its screen and its `Synced`, or while the
	/// link is down. One that stays an outline resumes by replay.
	#[test]
	fn an_outline_needed_whole_takes_a_fresh_screen() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::SURFACE_CHUNKS_LEVEL, &mut out);
		pull.listed(7, vec![1, 2], &mut out);
		pull.prioritize(&[1, 2], 0, false, Some(&[]), &mut out);
		assert!(pull.snapshot(1) && pull.snapshot(2));
		pull.synced(2, (9, 0, 2), false, false, &mut out);
		pull.prioritize(&[1, 2], 1, false, Some(&[1]), &mut out);
		out.clear();
		pull.synced(1, (23, 40, 2), false, false, &mut out);
		let fresh = Request::Sync { pane: 1, epoch: 7, have: None };
		assert_eq!(out, std::slice::from_ref(&fresh));
		assert!(!pull.snapshot(1));
		pull.synced(1, (25, 42, 2), false, false, &mut out);
		assert!(matches!(out.last(), Some(Request::HistoryPage { pane: 1, request: 1, .. })));

		assert!(!pull.can_outline(1), "it is needed whole");
		pull.prioritize(&[1, 2], 0, false, Some(&[]), &mut out);
		assert!(pull.can_outline(1));
		pull.outlined(1, &mut out);
		assert!(!pull.can_outline(1));
		assert!(!pull.paged(1, 1, (0, 2), false, &mut out), "the page is of the whole screen");
		pull.lost();
		pull.prioritize(&[1, 2], 1, false, Some(&[1]), &mut out);
		out.clear();
		pull.welcomed(wire::SURFACE_CHUNKS_LEVEL, &mut out);
		pull.listed(7, vec![1, 2], &mut out);
		assert!(out.contains(&fresh));
		assert!(out.contains(&Request::Sync { pane: 2, epoch: 7, have: Some(9) }));
	}

	/// A daemon whose live screens leave out a half received message, as the
	/// host may run after a reconnect, sends every pane's whole: one asked for
	/// again later could miss a frame.
	#[test]
	fn an_older_daemon_sends_no_outlines() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::SURFACE_CHUNKS_LEVEL, &mut out);
		pull.listed(7, vec![1], &mut out);
		pull.prioritize(&[1], 0, false, Some(&[]), &mut out);
		assert!(pull.snapshot(1), "an outline is enough");
		pull.lost();
		out.clear();
		pull.welcomed(wire::SURFACE_CHUNKS_LEVEL - 1, &mut out);
		pull.listed(8, vec![1], &mut out);
		assert!(out.contains(&Request::Sync { pane: 1, epoch: 8, have: None }));
		assert!(!pull.snapshot(1), "its screen comes whole");
		assert!(!pull.can_outline(1));
	}

	/// A window that never says its order (one running only its own panes,
	/// as Tern's cloud jobs do) gets those back in sync after a reconnect;
	/// panes it holds no mirror of wait for an order.
	#[test]
	fn held_mirrors_sync_again_without_an_order() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::PULL_LEVEL, &mut out);
		pull.listed(7, vec![1], &mut out);
		pull.spawned(2);
		assert_eq!(out, []);
		pull.lost();
		pull.welcomed(wire::PULL_LEVEL, &mut out);
		pull.listed(7, vec![1, 2], &mut out);
		assert_eq!(out, [Request::Sync { pane: 2, epoch: 7, have: Some(0) }]);
	}

	/// A pane whose screen the window holds is not ended by a list without it:
	/// it is asked for, and only the daemon's `gone` ends it. A sleeping one
	/// out of sight waits to be shown. A daemon that pushes is asked nothing.
	#[test]
	fn a_list_without_a_held_pane_asks_for_it() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		pull.listed(7, vec![1, 2], &mut out);
		pull.prioritize(&[1, 2], 1, false, None, &mut out);
		pull.synced(1, (3, 0, 0), false, false, &mut out);
		pull.hibernated(2, &mut out);
		pull.lost();
		// Started while the link was down: its start goes out first.
		pull.spawned(3);
		pull.lost();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		out.clear();
		pull.listed(8, Vec::new(), &mut out);
		assert_eq!(out, [Request::Sync { pane: 1, epoch: 8, have: None }, Request::Sync {
			pane:  3,
			epoch: 8,
			have:  None,
		}]);
		assert!([1, 2, 3].into_iter().all(|p| pull.runs(p)), "the list ends none");
		pull.synced(3, (0, 0, 0), false, false, &mut out);
		pull.synced(1, (0, 0, 0), false, true, &mut out);
		assert!(!pull.runs(1) && pull.runs(2) && pull.runs(3));

		let mut pull = Pull::default();
		out.clear();
		pull.welcomed(wire::PULL_LEVEL - 1, &mut out);
		pull.spawned(1);
		pull.listed(8, Vec::new(), &mut out);
		assert_eq!(out, []);
	}

	/// A pane started again while its sync is in flight outlives the answer
	/// to it, and is asked for again after the next reconnect.
	#[test]
	fn an_old_gone_answer_does_not_forget_a_pane_started_again() {
		let sync = |pane, epoch| Request::Sync { pane, epoch, have: None };
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		pull.listed(7, vec![1, 2], &mut out);
		pull.prioritize(&[1, 2], 2, false, None, &mut out);
		// Pane 2's screen came, but the link dropped before its `Synced`.
		pull.synced(1, (3, 0, 0), false, false, &mut out);
		assert!(!pull.snapshot(2), "whole, not an outline");
		pull.lost();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		out.clear();
		pull.listed(8, Vec::new(), &mut out);
		assert_eq!(out, [sync(1, 8), sync(2, 8)]);

		pull.spawned(1);
		pull.restarting(2);
		out.clear();
		assert!(!pull.synced(1, (0, 0, 0), false, true, &mut out));
		assert!(!pull.synced(2, (0, 0, 0), false, true, &mut out));
		assert!(pull.in_sync(1) && pull.runs(1) && pull.runs(2));
		assert_eq!(out, [], "the restart's outcome says whether pane 2 runs");
		pull.restart_failed(2);
		pull.pump(&mut out);
		assert_eq!(out, [sync(2, 8)]);
		assert!(pull.synced(2, (0, 0, 0), false, true, &mut out), "nothing runs there");

		// Another window starts pane 2; the link drops before its `Synced`.
		assert!(!pull.snapshot(2), "whole, not an outline");
		pull.lost();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		out.clear();
		pull.listed(9, Vec::new(), &mut out);
		assert_eq!(out, [sync(1, 9), sync(2, 9)]);
		// A restart asked for on the last connection never reached this one.
		pull.lost();
		pull.restarting(1);
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		pull.listed(9, Vec::new(), &mut out);
		assert!(pull.synced(1, (0, 0, 0), false, true, &mut out));
	}

	#[test]
	fn hibernating_during_a_page_request_releases_scroll_back_for_other_panes() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		pull.listed(7, vec![1, 2], &mut out);
		pull.prioritize(&[1, 2], 2, false, None, &mut out);
		pull.synced(1, (23, 40, 2), false, false, &mut out);
		pull.synced(2, (57, 60, 3), false, false, &mut out);
		assert!(matches!(out.last(), Some(Request::HistoryPage { pane: 1, .. })));
		out.clear();
		pull.hibernated(1, &mut out);
		assert!(matches!(out.as_slice(), [Request::HistoryPage {
			pane: 2,
			before: 60,
			generation: 3,
			..
		}]));
	}

	#[test]
	fn reconnect_after_hibernation_never_resumes_the_retired_live_screen() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		pull.listed(7, vec![1], &mut out);
		pull.prioritize(&[1], 1, false, None, &mut out);
		pull.synced(1, (23, 40, 2), false, false, &mut out);
		pull.hibernated(1, &mut out);
		pull.lost();
		out.clear();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		pull.listed(7, vec![1], &mut out);
		assert_eq!(out, [Request::Shown { panes: vec![1] }, Request::Sync {
			pane:  1,
			epoch: 7,
			have:  None,
		}]);
	}

	/// A sleeping pane whose mirror the window dropped off screen is not
	/// synced again in the background, only once the window shows it, and
	/// then afresh.
	#[test]
	fn a_dropped_sleeping_mirror_syncs_again_only_when_shown() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		pull.listed(7, vec![1, 2], &mut out);
		pull.prioritize(&[1, 2], 2, false, None, &mut out);
		pull.hibernated(2, &mut out);
		pull.synced(2, (5, 0, 0), false, false, &mut out);
		pull.synced(1, (3, 0, 0), false, false, &mut out);
		pull.evict_hibernated(2);
		out.clear();
		pull.prioritize(&[1, 2], 1, false, None, &mut out);
		assert_eq!(out, [Request::Shown { panes: vec![1] }]);
		out.clear();
		pull.lost();
		pull.welcomed(wire::HIBERNATE_LEVEL, &mut out);
		pull.listed(7, vec![1, 2], &mut out);
		assert_eq!(out, [Request::Shown { panes: vec![1] }, Request::Sync {
			pane:  1,
			epoch: 7,
			have:  Some(3),
		}]);
		out.clear();
		pull.prioritize(&[2, 1], 1, false, None, &mut out);
		assert!(out.contains(&Request::Sync { pane: 2, epoch: 7, have: None }));
	}

	/// A page in flight when the connection dropped is asked for again once
	/// the mirror resumes by replay: no fresh screen starts its paging over.
	/// One that came is not.
	#[test]
	fn a_page_lost_with_its_connection_is_asked_for_again() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::PULL_LEVEL, &mut out);
		pull.listed(7, vec![1], &mut out);
		pull.prioritize(&[1], 1, false, None, &mut out);
		pull.synced(1, (3, 500, 2), false, false, &mut out);
		let page =
			|request| Request::HistoryPage { pane: 1, before: 500, max: PAGE, generation: 2, request };
		assert_eq!(out.last(), Some(&page(1)));
		let resume = |pull: &mut Pull| {
			let mut out = Vec::new();
			pull.lost();
			pull.welcomed(wire::PULL_LEVEL, &mut out);
			pull.listed(7, vec![1], &mut out);
			out.clear();
			pull.synced(1, (3, 0, 0), true, false, &mut out);
			out
		};
		assert_eq!(resume(&mut pull), [page(2)]);
		assert!(pull.paged(1, 2, (400, 2), true, &mut out));
		assert_eq!(resume(&mut pull), []);
	}

	/// The daemon answers a page whose numbering moved (a resize rewrapped
	/// the scrollback) with a fresh screen: paging starts over from it
	/// rather than waiting for a page that never comes.
	#[test]
	fn a_fresh_screen_in_place_of_a_page_starts_paging_over() {
		let mut pull = Pull::default();
		let mut out = Vec::new();
		pull.welcomed(wire::PULL_LEVEL, &mut out);
		pull.listed(7, vec![1], &mut out);
		pull.prioritize(&[1], 1, false, None, &mut out);
		pull.synced(1, (3, 500, 2), false, false, &mut out);
		assert_eq!(
			out.last(),
			Some(&Request::HistoryPage {
				pane:       1,
				before:     500,
				max:        PAGE,
				generation: 2,
				request:    1,
			})
		);
		out.clear();
		assert!(pull.paged(1, 1, (400, 2), true, &mut out));
		pull.want(1, &mut out);
		assert_eq!(out, [Request::HistoryPage {
			pane:       1,
			before:     400,
			max:        PAGE,
			generation: 2,
			request:    2,
		}]);
		out.clear();
		// The daemon rewrapped the scrollback: the screen comes again, in
		// its new numbering, which the next page request gives.
		pull.synced(1, (9, 900, 5), false, false, &mut out);
		assert_eq!(out, [Request::HistoryPage {
			pane:       1,
			before:     900,
			max:        PAGE,
			generation: 5,
			request:    3,
		}]);
		// A replay leaves paging where it was.
		out.clear();
		assert!(pull.paged(1, 3, (800, 5), true, &mut out));
		pull.synced(1, (10, 0, 0), true, false, &mut out);
		pull.want(1, &mut out);
		assert_eq!(out, [Request::HistoryPage {
			pane:       1,
			before:     800,
			max:        PAGE,
			generation: 5,
			request:    4,
		}]);
	}
}
