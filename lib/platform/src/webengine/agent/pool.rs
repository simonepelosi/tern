//! Blocks before their pages and after them ([`Host::page`]).
//!
//! Ready: blocks of the default profile opened ahead (`about:blank`, laid
//! out as the last page was), so that a new page of that profile is a
//! viewport, a presentation and a load away, its block open already. The
//! host opens them as it starts ahead of the first page
//! ([`start_ahead`](super::start_ahead));
//! a page that takes one up (or opens a block of its own) has the pool
//! filled again a while later ([`REFILL`]), off its load's path. Private
//! stores get none: each of their pages has a store of its own.
//!
//! Parked: the page of a web view that went stays open, hidden and not
//! presented ([`Inner::retire`]), for [`PARKED_FOR`], [`PARKED`] at most
//! (each holds its web process: 150–280 MB). A new web view of its profile
//! made for the address it shows takes it up as it is: presented again, no
//! load, its history kept. Erasing its profile's data, another page parking
//! past the cap, or its host going closes it.
//!
//! A thread of the pool's own, started with its first deadline, wakes the
//! main thread when one passes ([`Incoming::Due`]).

use std::{
	cell::{Cell, RefCell},
	rc::Rc,
	time::{Duration, Instant},
};

use stencil_thread::{Builder, Qos, Wake};

use super::{
	Host, Incoming,
	page::{Inner, Page, View},
};

/// The profile ready blocks keep their data in: the default store's
/// ([`engine::store_dir`](super::super::engine::store_dir)).
const READY_PROFILE: &str = "default";

/// How many ready blocks the pool keeps: one costs the host a view and a
/// few MB (its web process starts with its first load).
const READY: usize = 2;

/// How long after a page took a block the pool fills again: the page's load
/// goes first.
const REFILL: Duration = Duration::from_secs(2);

/// How long a parked page waits for a web view to take it up.
const PARKED_FOR: Duration = Duration::from_secs(180);

/// How many pages wait parked at most.
const PARKED: usize = 2;

/// A host's blocks ahead of their pages, and the pages left parked.
#[derive(Default)]
pub(super) struct Pool {
	/// The ready blocks, oldest first.
	ready:  RefCell<Vec<Rc<Inner>>>,
	/// The parked pages and when each parked, oldest first.
	parked: RefCell<Vec<(Rc<Inner>, Instant)>>,
	/// When the ready blocks fill again, once due.
	refill: Cell<Option<Instant>>,
	/// What the host's pages were last laid out at: CSS px and device
	/// scale.
	layout: Cell<Option<(u32, u32, f64)>>,
	/// The deadlines for the pool's thread, once it runs.
	timer:  RefCell<Option<flume::Sender<Instant>>>,
}

impl Host {
	/// Web view `view`'s page, keeping its data in `profile` (`None`: a
	/// store of its own) and made for `url`: the parked page that shows
	/// it, else a ready block, else a block opened now.
	pub(super) fn take(self: &Rc<Self>, profile: Option<&str>, url: &str, view: View) -> Page {
		if let Some(profile) = profile
			&& !url.is_empty()
		{
			let parked = {
				let mut parked = self.pool.parked.borrow_mut();
				let at = parked.iter().position(|(page, _)| page.shows(profile, url));
				at.map(|at| parked.remove(at).0)
			};
			if let Some(page) = parked {
				tracing::debug!(block = page.block(), "a parked web page was taken up");
				return Page::resume(page, view);
			}
		}
		self.refill_after(REFILL);
		let ready = profile
			.filter(|profile| *profile == READY_PROFILE)
			.and_then(|_| {
				let mut ready = self.pool.ready.borrow_mut();
				ready.retain(|page| !page.closed());
				(!ready.is_empty()).then(|| ready.remove(0))
			});
		match ready {
			Some(page) => {
				tracing::debug!(block = page.block(), "a ready web block was taken up");
				Page::take_up(page, view)
			},
			None => Page::open(self, profile, self.scale(), view),
		}
	}

	/// Opens the ready blocks the pool lacks, laid out as the last page
	/// was.
	pub(super) fn fill(self: &Rc<Self>) {
		if self.ended() {
			return;
		}
		let missing = {
			let mut ready = self.pool.ready.borrow_mut();
			ready.retain(|page| !page.closed());
			READY.saturating_sub(ready.len())
		};
		if missing == 0 {
			return;
		}
		tracing::debug!(count = missing, "opening ready web blocks");
		let layout = self.pool.layout.get();
		for _ in 0..missing {
			let page = Inner::open(self, Some(READY_PROFILE), self.scale());
			if let Some((width, height, scale)) = layout {
				page.lay_out(width, height, scale);
			}
			self.pool.ready.borrow_mut().push(page);
		}
	}

	/// Keeps `page`, whose web view went, parked ([`Inner::retire`]): the
	/// oldest parked page closes when there would be more than [`PARKED`].
	pub(super) fn park(&self, page: Rc<Inner>) {
		let now = Instant::now();
		let closing = {
			let mut parked = self.pool.parked.borrow_mut();
			parked.push((page, now));
			let over = parked.len().saturating_sub(PARKED);
			parked
				.drain(..over)
				.map(|(page, _)| page)
				.collect::<Vec<_>>()
		};
		for page in closing {
			tracing::debug!(block = page.block(), "a parked web page closed: too many parked");
			page.close();
		}
		self.tend_at(now + PARKED_FOR);
	}

	/// A page was laid out at `width` × `height` CSS px drawn at `scale`:
	/// the next ready blocks are.
	pub(super) fn laid_out(&self, width: u32, height: u32, scale: f64) {
		self.pool.layout.set(Some((width, height, scale)));
	}

	/// Closes the pages parked in `profile`: its data is being erased, and
	/// they would show what is gone.
	pub(super) fn unpark(&self, profile: &str) {
		let closing: Vec<_> = self
			.pool
			.parked
			.borrow_mut()
			.extract_if(.., |(page, _)| page.keeps(profile))
			.collect();
		for (page, _) in closing {
			tracing::debug!(block = page.block(), "a parked web page closed: its data is erased");
			page.close();
		}
	}

	/// Closes `page` if it is still parked: it cannot be silenced
	/// ([`Inner::silence`]).
	pub(super) fn evict(&self, page: &Rc<Inner>) {
		let parked = {
			let mut parked = self.pool.parked.borrow_mut();
			let at = parked
				.iter()
				.position(|(parked, _)| Rc::ptr_eq(parked, page));
			at.map(|at| parked.remove(at).0)
		};
		if let Some(page) = parked {
			tracing::debug!(block = page.block(), "a parked web page closed: it cannot be muted");
			page.close();
		}
	}

	/// The host is gone: its blocks went with it.
	pub(super) fn empty(&self) {
		self.pool.ready.take();
		self.pool.parked.take();
		self.pool.refill.set(None);
		self.pool.timer.take();
	}

	/// A deadline of the pool passed: the pages parked longer than
	/// [`PARKED_FOR`] close, and the ready blocks fill when due.
	pub(super) fn tend(self: &Rc<Self>) {
		let now = Instant::now();
		let expired: Vec<_> = self
			.pool
			.parked
			.borrow_mut()
			.extract_if(.., |(_, since)| now.duration_since(*since) >= PARKED_FOR)
			.collect();
		for (page, _) in expired {
			tracing::debug!(block = page.block(), "a parked web page closed: nobody took it up");
			page.close();
		}
		if self.pool.refill.get().is_some_and(|at| at <= now) {
			self.pool.refill.set(None);
			self.fill();
		}
	}

	/// Has the ready blocks fill `delay` from now (the latest call wins).
	fn refill_after(&self, delay: Duration) {
		let at = Instant::now() + delay;
		self.pool.refill.set(Some(at));
		self.tend_at(at);
	}

	/// Has the pool's thread wake the main thread to [`tend`](Self::tend)
	/// the pool at `at`, starting the thread with the first deadline.
	fn tend_at(&self, at: Instant) {
		let mut timer = self.pool.timer.borrow_mut();
		if timer.is_none() && !self.ended() {
			let (deadlines, due) = flume::unbounded();
			let (heard, wake) = (self.heard.clone(), self.wake.clone());
			let spawned = Builder::new("web-host-pool", Qos::Utility)
				.spawn(move || keep_time(&due, &heard, &wake));
			match spawned {
				Ok(_) => *timer = Some(deadlines),
				Err(error) => tracing::warn!(%error, "the web host's pool keeps no time"),
			}
		}
		if let Some(timer) = timer.as_ref()
			&& timer.send(at).is_err()
		{
			tracing::debug!("the web host's pool thread is gone");
		}
	}

	/// The scale the host draws new blocks at before their pages lay them
	/// out: the display's.
	fn scale(&self) -> f64 {
		#[cfg(not(target_os = "linux"))]
		{
			self.clock.map_or(1.0, |clock| clock.scale)
		}
		#[cfg(target_os = "linux")]
		{
			1.0
		}
	}
}

/// The pool's thread: wakes the main thread to tend the pool
/// ([`Incoming::Due`]) as each deadline sent passes, until the pool lets
/// its sender go.
fn keep_time(deadlines: &flume::Receiver<Instant>, heard: &flume::Sender<Incoming>, wake: &Wake) {
	let mut due: Vec<Instant> = Vec::new();
	loop {
		let asked = match due.iter().min() {
			Some(&next) => deadlines.recv_deadline(next),
			None => deadlines
				.recv()
				.map_err(|_| flume::RecvTimeoutError::Disconnected),
		};
		match asked {
			Ok(at) => due.push(at),
			Err(flume::RecvTimeoutError::Timeout) => {
				let now = Instant::now();
				due.retain(|at| *at > now);
				if heard.send(Incoming::Due).is_err() {
					return;
				}
				wake.wake();
			},
			Err(flume::RecvTimeoutError::Disconnected) => return,
		}
	}
}
