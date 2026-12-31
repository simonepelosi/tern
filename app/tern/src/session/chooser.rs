//! Chooser blocks: what a new tab or split opens while Settings › General ›
//! New tabs and splits open is Ask every time
//! ([`crate::settings::NewBlocks::Ask`]).
//!
//! A chooser runs nothing. It stands where the block will, in the directory
//! and on the host that block would have started in, and lists the block
//! types (`view::chooser`). The one picked opens as its command opens it,
//! and takes the chooser's place ([`Session::await_choice`]): the next block
//! placed beside it (or in a tab of its own) while the chooser has focus
//! lands in its slot instead, and the chooser ends. A block that arrives
//! later (a dialog, a host still to answer) lands there too, unless focus
//! moved on meanwhile. Closing it (Esc, ⌘W) closes it as any block.

use super::{Body, Pane, Session, hosts};

/// What a chooser block calls itself (its header, tab and palette rows).
pub const TITLE: &str = "New block";

impl Pane {
	/// Whether it is a chooser block.
	pub const fn is_chooser(&self) -> bool {
		matches!(self.body, Body::Chooser)
	}
}

impl Session {
	/// Chooser `id`'s choice is about to run: it takes focus, so the choice
	/// starts in its directory on its host, and the block the choice opens
	/// takes its place ([`Self::take_choice`]), now or when it arrives.
	pub fn await_choice(&mut self, id: u64) {
		if self.pane(id).is_none_or(|p| !p.is_chooser()) {
			return;
		}
		self.focus(id);
		self.nav.choosing = Some(id);
	}

	/// The choice ran. When focus left the chooser without a block taking
	/// its place (the choice showed a block that was open already), the
	/// chooser closes; while it keeps focus (a dialog or a host still to
	/// answer), it waits on.
	pub fn settle_choice(&mut self) {
		let Some(id) = self.nav.choosing else {
			return;
		};
		if self.focus_id() == Some(id) {
			return;
		}
		self.nav.choosing = None;
		if self.pane(id).is_some() {
			tracing::debug!(id, "block chooser closed: its choice was open already");
			self.close_pane(id);
		}
	}

	/// Puts new block `pane` (added, placed nowhere yet) where the chooser
	/// waiting for a block is ([`Self::await_choice`]), while that chooser
	/// has focus in a tab and is on `pane`'s host; whether it did. A block
	/// placed after focus moved on ends the wait: the chooser stays. A
	/// block that has its tab to itself ([`Self::indivisible`]) takes only
	/// the place of a chooser alone in its tab; one sharing its tab closes
	/// once the block shows elsewhere ([`Self::settle_choice`]).
	pub(super) fn take_choice(&mut self, pane: u64) -> bool {
		let Some(id) = self.nav.choosing else {
			return false;
		};
		if self.focus_id() != Some(id) {
			self.nav.choosing = None;
			return false;
		}
		let Some(at) = self.tab_of(id) else {
			return false;
		};
		if hosts::host_of(id) != hosts::host_of(pane)
			|| (self.indivisible(pane) && !self.tabs[at].holds_only(id))
		{
			return false;
		}
		tracing::debug!(chooser = id, pane, "chosen block took the chooser's place");
		self.nav.choosing = None;
		self.swap_pane(id, pane);
		self.touch();
		true
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::super::Session;
	use crate::{
		layout::Axis,
		settings::{AgentPlacement, BlockKind, NewBlocks, Settings},
	};

	fn asking() -> Session {
		let settings = Settings { new_blocks: NewBlocks::Ask, ..Settings::default() };
		Session::new(settings, PathBuf::from("/tmp"), true)
	}

	fn chooser(s: &Session) -> u64 {
		let pane = s.focused().expect("a focused block");
		assert!(pane.is_chooser(), "the focused block is a chooser");
		pane.id
	}

	#[test]
	fn new_tabs_and_splits_ask_and_the_choice_takes_the_choosers_place() {
		let mut s = asking();
		chooser(&s);
		s.new_tab_in(PathBuf::from("/usr"));
		let first = chooser(&s);
		assert_eq!(s.focused().map(|p| p.dir.path.clone()), Some(PathBuf::from("/usr")));
		s.split_in(Axis::Row, PathBuf::from("/var"));
		let second = chooser(&s);
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![first, second]));

		s.await_choice(second);
		s.new_block(BlockKind::Shell);
		s.settle_choice();
		let shell = s.focused().expect("the shell");
		assert!(shell.body.is_program() && shell.agent.command.is_none());
		assert_eq!(shell.dir.path, PathBuf::from("/var"), "it starts where the chooser stood");
		let shell = shell.id;
		assert!(s.pane(second).is_none(), "the chooser ended");
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![first, shell]), "in its slot");
	}

	#[test]
	fn an_agent_meant_for_its_own_tab_still_takes_the_choosers_place() {
		let mut s = asking();
		s.settings.agent_placement = AgentPlacement::NewTab;
		let id = chooser(&s);
		let tabs = s.tabs.len();
		s.await_choice(id);
		s.new_block(BlockKind::Agent);
		s.settle_choice();
		assert_eq!(s.tabs.len(), tabs, "no tab of its own");
		let agent = s.focused().expect("the agent");
		assert_eq!(agent.agent.command.as_deref(), Some(crate::settings::DEFAULT_AGENT));
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![agent.id]));
	}

	#[test]
	fn a_late_block_lands_in_the_chooser_until_focus_moves_on() {
		let mut s = asking();
		let id = chooser(&s);
		// The choice opened nothing yet (a host still to answer).
		s.await_choice(id);
		s.settle_choice();
		assert_eq!(s.focus_id(), Some(id), "it waits");
		s.new_block(BlockKind::Shell);
		assert!(s.pane(id).is_none(), "the late block took its place");

		s.split_in(Axis::Row, PathBuf::from("/tmp"));
		let waiting = chooser(&s);
		s.await_choice(waiting);
		s.settle_choice();
		s.focus_cycle(1);
		assert_ne!(s.focus_id(), Some(waiting));
		s.new_block(BlockKind::Shell);
		assert!(s.pane(waiting).is_some(), "focus moved on: the block opened beside");
		assert_eq!(s.tab().map(|t| t.root.leaves().len()), Some(3));
	}

	#[test]
	fn a_choice_shown_elsewhere_closes_the_chooser() {
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let shell = s.focus_id().expect("the shell");
		s.settings.new_blocks = NewBlocks::Ask;
		s.split_in(Axis::Row, PathBuf::from("/tmp"));
		let id = chooser(&s);
		s.await_choice(id);
		// The choice focused a block that was open already.
		s.focus(shell);
		s.settle_choice();
		assert!(s.pane(id).is_none());
		assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![shell]));
	}

	#[test]
	fn a_launch_command_runs_in_place_of_the_fresh_chooser() {
		let mut s = asking();
		let id = chooser(&s);
		s.launch_in(PathBuf::from("/usr"), Some(String::from("htop")));
		assert!(s.pane(id).is_none());
		let pane = s.focused().expect("the launched block");
		assert!(pane.body.is_program());
		assert_eq!(pane.agent.command.as_deref(), Some("htop"));
		assert_eq!(pane.dir.path, PathBuf::from("/usr"));
		assert_eq!(s.tabs.len(), 1, "the launch opened no second tab");
	}
}
