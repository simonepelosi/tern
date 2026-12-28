//! Handing program panes from one of this process's windows to another
//! ([`Handoff`]): the quick terminal keeping its shell as a tab of the main
//! window, a pane or a whole tab moved to another window (Move pane to
//! window…, Move tab to window…).
//!
//! The programs never stop: they run in this machine's daemon, which both
//! windows attach to under window keys of their own. The giving window
//! takes the panes out of its structure ([`Session::release_pane`],
//! [`Session::release_tab`]) and forgets their mirrors without ending them;
//! the taking window puts them in a new tab ([`Session::adopt_pane`]),
//! a moved tab keeping its splits, and publishes a structure naming them.
//! The daemon then moves the panes to the taking window's key and lists
//! them to that key's windows again ([`crate::daemon::wire::HANDOFF_LEVEL`]),
//! which sync their screens and scrollback as for any pane they run, while
//! the giving key's windows hear no more of them.

use super::{Alert, Pane, Session, Tab, TabColor, hosts, pip};
use crate::{
	layout::{Node, Pip},
	limits::Limits,
};

/// Program panes on their way from one of this process's windows to
/// another ([`Session::release_pane`] or [`Session::release_tab`] →
/// [`Session::adopt_pane`]).
///
/// It holds the panes as the giving window knew them (directory, command,
/// title, alerts, note) without their terminals: the taking window's own
/// daemon connection brings the screens. Dropped instead of adopted, the
/// programs run on in the daemon, out of every window.
#[must_use = "panes released and never adopted run on out of every window"]
pub struct Handoff {
	/// The panes, their terminals dropped.
	panes: Vec<Pane>,
	/// The tab they made up, when a whole tab moves; `None`: one pane,
	/// which gets a tab of its own.
	tab:   Option<Shape>,
}

/// A tab moving whole ([`Session::release_tab`]): what it keeps besides
/// its panes.
struct Shape {
	/// Its id, which stays (ids are the daemon's, unique across windows).
	id:     u64,
	/// The name the user gave it.
	name:   Option<String>,
	/// Its color label.
	color:  Option<TabColor>,
	/// Its resource ceilings.
	limits: Limits,
	/// Its split tree.
	root:   Node,
	/// Its focused pane.
	focus:  u64,
	/// The focused pane fills it.
	zoomed: bool,
	/// Its pictures in picture.
	pips:   Vec<Pip>,
}

impl Session {
	/// Whether pane `pane` (tagged id) can move to another window of this
	/// process ([`Session::release_pane`]): a program this machine's daemon
	/// runs, alive, not a tmux client Tern follows (its mirrors stay with
	/// this window's key), and the daemon lists a pane to the window it
	/// moves to ([`crate::daemon::client::Client::hands_off`]).
	pub fn can_hand_off(&self, pane: u64) -> bool {
		let Some(p) = self.pane(pane) else {
			return false;
		};
		hosts::host_of(pane) == hosts::LOCAL
			&& p.body.is_program()
			&& p.alive()
			&& p.tmux.is_none()
			&& self
				.host(hosts::LOCAL)
				.and_then(|h| h.link.client.as_ref())
				.is_some_and(crate::daemon::client::Client::hands_off)
	}

	/// Whether tab `tab` (id) can move whole to another window of this
	/// process ([`Session::release_tab`]): each of its blocks can
	/// ([`Session::can_hand_off`]), and no block lies over it (a glimpse, a
	/// block opened over one of its panes).
	pub fn can_hand_off_tab(&self, tab: u64) -> bool {
		let Some(t) = self.tab_by_id(tab) else {
			return false;
		};
		let blocks = t.blocks();
		t.glimpse.is_none()
			&& blocks.iter().all(|&id| self.can_hand_off(id))
			&& !self
				.nav
				.covers
				.iter()
				.any(|(block, under)| blocks.contains(block) || blocks.contains(under))
	}

	/// Takes pane `pane` (tagged id) out of this window without ending its
	/// program and publishes the structure without it. If it was its tab's
	/// only block the tab goes; if that leaves the window without a tab, a
	/// fresh shell tab takes its place (the window never closes for it).
	/// `None`, changing nothing, for a pane that can't move
	/// ([`Session::can_hand_off`]): an unknown id, another host's pane, a
	/// block that runs no program here (file, browser, git, … blocks), a
	/// program that exited or could not start, a window without a daemon
	/// that hands panes off.
	///
	/// The view calls it to move a pane to another window of this process
	/// (the quick terminal's ⌘⏎ keeping its shell in the main window, Move
	/// pane to window…), then [`Session::adopt_pane`] on that window.
	pub fn release_pane(&mut self, pane: u64) -> Option<Handoff> {
		if !self.can_hand_off(pane) {
			return None;
		}
		let space = self.pane_space(pane)?;
		tracing::debug!(id = pane, space, "pane released to another window");
		// A block opened over a pane gives that pane its slot back.
		if !self.uncover(pane) {
			match self.tab_of(pane) {
				Some(at) => {
					let tab = &self.tabs[at];
					let lone = tab.root == Node::Leaf(pane);
					let leaf = tab.pip(pane).is_none() && tab.glimpse.is_none_or(|g| g.pane != pane);
					if lone {
						if !self.hand_over_pips(at, pane, pip::OVER_MOVED) {
							self.remove_tab(at);
						}
					} else {
						if leaf {
							self.hand_over_pips(at, pane, pip::OVER_MOVED);
						}
						// What hung off a sheet stays here, in a tab of its own.
						let tiles = self.detach(pane);
						self.part(at, pane, tiles, pip::OVER_MOVED);
					}
				},
				None => {
					self.unpark(pane);
				},
			}
		}
		let moving = self.let_go_pane(pane)?;
		self.released();
		Some(Handoff { panes: vec![moving], tab: None })
	}

	/// Takes tab `tab` (id) out of this window whole, without ending its
	/// programs, and publishes the structure without it; a fresh shell tab
	/// takes its place when it was the window's last. `None`, changing
	/// nothing, for a tab that can't move ([`Session::can_hand_off_tab`]).
	///
	/// The view calls it for Move tab to window…, then
	/// [`Session::adopt_pane`] on the window it goes to, where the tab keeps
	/// its splits, pictures in picture, focus, name, color and limits.
	pub fn release_tab(&mut self, tab: u64) -> Option<Handoff> {
		if !self.can_hand_off_tab(tab) {
			return None;
		}
		let at = self.tab_index(tab)?;
		tracing::debug!(id = tab, "tab released to another window");
		let Tab { id, name, color, limits, root, focus, zoomed, pips, .. } = self.remove_tab(at);
		let shape = Shape { id, name, color, limits, root, focus, zoomed, pips };
		let panes = shape
			.root
			.leaves()
			.into_iter()
			.chain(shape.pips.iter().map(|p| p.pane))
			.filter_map(|pane| self.let_go_pane(pane))
			.collect();
		self.released();
		Some(Handoff { panes, tab: Some(shape) })
	}

	/// Pane `pane`, already out of every tab, leaves this window for
	/// another: returned without its terminal, its daemon mirror forgotten
	/// and plugins told it closed here.
	fn let_go_pane(&mut self, pane: u64) -> Option<Pane> {
		self
			.nav
			.covers
			.retain(|&(block, under)| block != pane && under != pane);
		let at = self.panes.iter().position(|p| p.id == pane)?;
		let mut moving = self.panes.remove(at);
		// The omp session its screen reported goes along: the next window's
		// screen starts without it.
		#[cfg(desktop)]
		{
			moving.agent.listed_omp_session = moving.omp_session().map(str::to_owned);
		}
		// Its inbox entries stay behind, and with them what tells an agent's
		// end from a plain command's once the command's own alert is the mark:
		// the agent's alert goes along as the mark instead.
		let outcome = match moving.signals.alert {
			Some(Alert::Done(0)) => Some(Alert::Finished),
			// A failure its progress alone showed is no agent's.
			Some(Alert::Done(_)) if moving.signals.said_failed => Some(Alert::Failed),
			_ => None,
		};
		if let Some(outcome) = outcome
			&& self
				.inbox
				.entries()
				.iter()
				.any(|e| e.pane == pane && e.alert == outcome)
		{
			moving.signals.alert = Some(outcome);
		}
		moving.term = None;
		self.let_go(pane);
		self
			.plugin
			.events
			.push(crate::plugins::Event::PaneClosed { pane });
		Some(moving)
	}

	/// Panes left this window ([`Session::release_pane`],
	/// [`Session::release_tab`]): a window left without a tab gets a fresh
	/// shell tab, and the structure without them is published.
	fn released(&mut self) {
		if self.tabs.is_empty() {
			let cwd = self.tab_dir();
			self.open_tab_running(self.space, cwd, None);
		}
		self.touch();
		self.publish();
	}

	/// Shows `handoff`'s panes in a new tab of this window's current
	/// session (a moved tab as it was, else the pane alone), focused, and
	/// publishes it; their screens come from this window's own daemon
	/// connection as the daemon moves the panes to this window's key.
	///
	/// The view calls it on the window the panes go to, with what
	/// [`Session::release_pane`] or [`Session::release_tab`] gave on the
	/// window they left. The panes wait without a terminal (never started
	/// here: their programs run in the daemon) until the daemon lists them
	/// to this window, which then syncs their screens and scrollback
	/// ([`Session::poll`] puts them on them). A current session on another
	/// host gives way to this machine's first session (a new one when there
	/// is none): the programs run here. A window without this machine's
	/// daemon cannot show them: the programs run on out of every window,
	/// and the miss is logged.
	///
	/// If this window already mirrors any of `handoff`'s panes (same shared
	/// session pool, when the handoff arrives before the source's layout
	/// update), moves them cleanly into this window's current session in one
	/// atomic layout edit rather than dropping or duplicating their placement.
	pub fn adopt_pane(&mut self, handoff: Handoff) {
		let Handoff { panes, tab } = handoff;
		let space = if hosts::host_of(self.space) == hosts::LOCAL {
			self.space
		} else {
			let first = self.host_spaces(hosts::LOCAL).first().map(|s| s.id);
			first.unwrap_or_else(|| self.new_space_on(hosts::LOCAL, None))
		};
		let Some(first) = panes.first().map(|p| p.id) else {
			return;
		};
		let same_pool = panes.iter().all(|p| self.pane(p.id).is_some());
		if same_pool {
			if let Some(Shape { id, .. }) = &tab
				&& self.tab_by_id(*id).is_some()
			{
				let moved = self.move_tab_to_space(*id, space);
				self.focus(first);
				if moved {
					self.publish();
				}
				return;
			}
			if tab.is_none() && panes.len() == 1 {
				let moved = self.move_pane_to_space(first, space);
				self.focus(first);
				if moved {
					self.publish();
				}
				return;
			}
		}
		let Some(daemon) = self.host(hosts::LOCAL).and_then(|h| h.link.client.clone()) else {
			tracing::warn!(
				panes = panes.len(),
				"no daemon here to show the panes handed over: they run on unseen"
			);
			return;
		};
		// Detach any stale mirror references in this window if the handoff
		// arrived before the source's removal layout update.
		for pane in &panes {
			if self.pane(pane.id).is_some() {
				if let Some(at) = self.tab_of(pane.id) {
					let lone = self.tabs[at].root == Node::Leaf(pane.id);
					if lone {
						self.remove_tab(at);
					} else {
						let tiles = self.detach(pane.id);
						self.part(at, pane.id, tiles, pip::OVER_MOVED);
					}
				} else {
					self.unpark(pane.id);
				}
				self.panes.retain(|p| p.id != pane.id);
			}
			daemon.forget(hosts::native(pane.id));
		}
		for pane in panes {
			self.push_pane(pane);
		}
		let tab = match tab {
			Some(Shape { id, name, color, limits, root, focus, zoomed, pips }) => {
				if let Some(at) = self.tab_index(id) {
					self.remove_tab(at);
				}
				Tab { pips, name, color, limits, root, focus, zoomed, ..Tab::alone(id, space, focus) }
			},
			None => Tab {
				id: self.id_on(hosts::LOCAL),
				space,
				name: None,
				color: None,
				limits: Limits::NONE,
				root: Node::Leaf(first),
				focus: first,
				zoomed: false,
				pips: Vec::new(),
				sheets: Vec::new(),
				glimpse: None,
			},
		};
		let (id, focus) = (tab.id, tab.focus);
		tracing::debug!(id, space, "tab created for panes handed over");
		self
			.plugin
			.events
			.push(crate::plugins::Event::TabCreated { tab: id });
		self.tabs.push(tab);
		self.focus(focus);
		self.publish();
	}
}

#[cfg(all(test, desktop))]
mod tests {
	use std::sync::Arc;

	use bytes::Bytes;
	use parking_lot::Mutex;
	use stencil_thread::Wake;

	use super::*;
	use crate::{
		daemon::{
			client::{self, Client, Welcome},
			identity::Identity,
			wire::{HANDOFF_LEVEL, Reply, Request},
		},
		layout::Axis,
		session::{attach::Structure, file::Where},
		settings::Settings,
	};

	/// A window of key `key` attached to a daemon of the handoff level that
	/// kept nothing for it (a fresh shell tab), its ids from block `ids`;
	/// what it sends is recorded.
	fn window(key: &str, ids: u64) -> (Session, Client, Arc<Mutex<Vec<Request>>>) {
		let (client, sent) = client::recording(HANDOFF_LEVEL, None);
		let welcome = Welcome {
			ids,
			layout: None,
			identity: Identity::local(),
			conn: 1,
			build: None,
			version: HANDOFF_LEVEL,
			plugins: None,
			window: Some(key.to_owned()),
		};
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut s = Session::new(settings, std::env::temp_dir(), true);
		s.set_window_key(key.to_owned());
		s.attach(client.clone(), welcome);
		s.set_wake(Wake::Noop);
		(s, client, sent)
	}

	/// The panes (native ids) the last structure in `sent` names.
	fn published(sent: &Mutex<Vec<Request>>) -> Vec<u64> {
		let sent = sent.lock();
		let json = sent
			.iter()
			.rev()
			.find_map(|r| match r {
				Request::Layout(json) => Some(json.clone()),
				_ => None,
			})
			.expect("a structure published");
		let structure: Structure = serde_json::from_str(&json).expect("a structure");
		structure.panes.iter().map(|p| p.id).collect()
	}

	/// Whether `sent` started or ended pane `pane` (native id).
	fn touched(sent: &Mutex<Vec<Request>>, pane: u64) -> bool {
		sent.lock().iter().any(|r| match r {
			Request::Spawn(spawn) => spawn.pane == pane,
			Request::Kill { pane: p } => *p == pane,
			_ => false,
		})
	}

	/// A split tab moved to another window keeps its panes' unseen marks,
	/// which came without their inbox entries: a bell there replaces none.
	#[test]
	fn a_bell_keeps_the_mark_a_pane_brought_from_another_window() {
		let (mut from, client, _) = window("from", 1 << 20);
		let (mut to, ..) = window("", 2 << 20);
		let marked = from.focus_id().expect("a shell");
		from.split(Axis::Row);
		client.hear(Reply::Panes { epoch: 1, panes: Vec::new() });
		from.poll();
		from.record(marked, Alert::Finished, String::from("Ready"));
		let tab = from.tab().expect("the split tab").id;
		to.adopt_pane(from.release_tab(tab).expect("the tab goes"));
		let mark = |s: &Session| s.pane(marked).and_then(|p| p.signals.alert);
		assert_ne!(to.focus_id(), Some(marked), "the other pane has the focus");
		assert_eq!((mark(&to), to.inbox.len()), (Some(Alert::Finished), 0));
		to.record(marked, Alert::Bell, String::new());
		assert_eq!((mark(&to), to.inbox.len()), (Some(Alert::Finished), 1));
		// Taking the bell out, back in (Undo) or away leaves the mark.
		let bell = to.inbox.entries()[0].seq;
		let taken = to.take_entries(&[bell]);
		assert_eq!((mark(&to), to.inbox.len()), (Some(Alert::Finished), 0));
		to.restore_entries(taken);
		assert_eq!((mark(&to), to.inbox.len()), (Some(Alert::Finished), 1));
		to.dismiss_entry(bell);
		assert_eq!((mark(&to), to.inbox.len()), (Some(Alert::Finished), 0));
		to.record(marked, Alert::Waiting, String::new());
		assert_eq!(mark(&to), Some(Alert::Waiting));
	}

	/// The command an agent ran as marks its pane over the agent's own
	/// outcome, which only the entries left behind tell from a plain
	/// command's: the outcome moves as the mark.
	#[test]
	fn an_agents_outcome_moves_to_another_window_as_its_mark() {
		for (outcome, said_failed, end, moved) in [
			(Some(Alert::Finished), false, Alert::Done(0), Alert::Finished),
			(Some(Alert::Failed), true, Alert::Done(1), Alert::Failed),
			// Failed progress alone, and plain commands.
			(Some(Alert::Failed), false, Alert::Done(1), Alert::Done(1)),
			(None, false, Alert::Done(0), Alert::Done(0)),
			(None, false, Alert::Done(1), Alert::Done(1)),
		] {
			let (mut from, client, _) = window("from", 1 << 20);
			let (mut to, ..) = window("", 2 << 20);
			let marked = from.focus_id().expect("a shell");
			from.split(Axis::Row);
			client.hear(Reply::Panes { epoch: 1, panes: Vec::new() });
			from.poll();
			if let Some(outcome) = outcome {
				from.record(marked, outcome, String::from("Ready"));
			}
			from
				.pane_mut(marked)
				.expect("the shell")
				.signals
				.said_failed = said_failed;
			from.record(marked, end, String::from("omp"));
			let tab = from.tab().expect("the split tab").id;
			to.adopt_pane(from.release_tab(tab).expect("the tab goes"));
			assert_eq!(
				to.pane(marked).and_then(|p| p.signals.alert),
				Some(moved),
				"{outcome:?} (said: {said_failed}), then {end:?}"
			);
		}
	}

	/// The quick terminal's shell kept in the main window: the quick window
	/// lets it go without ending it and gets a fresh shell; the main window
	/// shows it focused in a tab of its own, never starts it, and takes its
	/// screen once its daemon lists the pane to it.
	#[test]
	fn a_pane_handed_to_another_window_runs_on_and_takes_its_screen_there() {
		let (mut quick, quick_client, quick_sent) = window("quick", 1 << 20);
		let (mut main, main_client, main_sent) = window("", 2 << 20);
		let kept = quick.focus_id().expect("the quick window's shell");
		let own = main.focus_id().expect("the main window's shell");
		assert_ne!(kept, own, "each window takes ids from a block of its own");
		let native = hosts::native(kept);
		// Each window starts its shell: its daemon runs none yet.
		for (s, client) in [(&mut quick, &quick_client), (&mut main, &main_client)] {
			client.hear(Reply::Panes { epoch: 1, panes: Vec::new() });
			s.poll();
		}
		assert!(quick.pane(kept).is_some_and(|p| p.term.is_some()), "the shell runs");
		// Blocks that run no program here stay.
		let web = quick.new_browser("https://example.com/", Where::Beside);
		assert!(quick.release_pane(web).is_none());
		assert!(quick.release_pane(own).is_none(), "another window's pane");
		quick.close_pane(web);

		quick_sent.lock().clear();
		let handoff = quick.release_pane(kept).expect("the shell goes");
		assert!(quick.pane(kept).is_none());
		assert!(quick.release_pane(kept).is_none(), "gone from here");
		let fresh = quick.focus_id().expect("a fresh shell in its place");
		assert_ne!(fresh, kept);
		assert!(quick.pane(fresh).is_some_and(|p| p.agent.command.is_none()));
		assert!(touched(&quick_sent, hosts::native(fresh)), "the fresh shell starts");
		assert!(!published(&quick_sent).contains(&native));
		quick.poll();

		main.adopt_pane(handoff);
		assert_eq!(main.focus_id(), Some(kept));
		assert_eq!(main.tab().map(|t| &t.root), Some(&Node::Leaf(kept)));
		assert_eq!(main.tabs.len(), 2, "a tab of its own");
		assert!(published(&main_sent).contains(&native));
		main.poll();
		assert!(main.pane(kept).is_some_and(|p| p.term.is_none()), "it waits for its screen");

		// The daemon took it for the main window's key.
		main_client.hear(Reply::Panes { epoch: 1, panes: vec![hosts::native(own), native] });
		main.poll();
		let asked = main_sent
			.lock()
			.iter()
			.any(|r| matches!(r, Request::Sync { pane, .. } if *pane == native));
		assert!(asked, "its screen is asked for");
		let screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config::default());
		main_client.hear(Reply::Snapshot {
			pane:       native,
			cols:       80,
			rows:       24,
			exited:     None,
			keep_open:  false,
			screen:     Bytes::from(screen.save()),
			instance:   0,
			restart_id: 0,
		});
		main_client.hear(Reply::Synced {
			pane:       native,
			seq:        3,
			lines:      0,
			replayed:   false,
			gone:       false,
			generation: 0,
			child_pid:  None,
		});
		main.poll();
		assert!(main.pane(kept).is_some_and(|p| p.term.is_some()), "it shows its screen");
		assert!(!touched(&quick_sent, native), "never ended where it was");
		assert!(!touched(&main_sent, native), "never started where it went");
	}

	/// Within a shared session pool, even if `adopt_pane` runs on a window
	/// that still holds the source layout (mirroring the moved pane before the
	/// source's layout update arrived), it moves the pane into the destination
	/// session cleanly without losing its placement.
	#[test]
	fn adopting_a_pane_already_mirrored_in_same_pool_moves_it_into_destination_session() {
		let (mut dst, dst_client, dst_sent) = window("", 1 << 20);
		dst_client.hear(Reply::Panes { epoch: 1, panes: Vec::new() });
		dst.poll();
		let space_a = dst.space;
		let pane_a = dst.focus_id().expect("pane in space A");
		let space_b = dst.new_space(Some(String::from("dest")));
		dst.switch_space(space_b);
		dst.new_tab();
		assert_eq!(dst.space, space_b);
		assert_eq!(dst.pane_space(pane_a), Some(space_a));

		// Simulate a handoff arriving while `dst` still holds `pane_a` in
		// `space_a` (before any removal layout from the source): build the
		// Handoff from a mirror session holding the same pane id.
		let (mut src, src_client, _) = window("", 1 << 20);
		src_client.hear(Reply::Panes { epoch: 1, panes: Vec::new() });
		src.poll();
		assert_eq!(src.focus_id(), Some(pane_a));
		let handoff = src.release_pane(pane_a).expect("handoff with pane_a");
		dst_sent.lock().clear();
		dst.adopt_pane(handoff);

		assert_eq!(dst.pane_space(pane_a), Some(space_b), "pane moved into destination session");
		assert_eq!(dst.focus_id(), Some(pane_a));
		assert!(published(&dst_sent).contains(&hosts::native(pane_a)));
	}
}
