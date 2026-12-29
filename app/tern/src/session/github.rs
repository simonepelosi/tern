//! GitHub blocks in the session: panes showing a github.com repository's
//! pull requests, issues or Actions runs (`view::github`).
//!
//! A [`GitHubBlock`] keeps the page it shows ([`Target`]), the pages Back
//! and Forward return to, and the title its view last read for it, so a
//! restart or another window shows the same page under the same name.

use serde::{Deserialize, Serialize};

use super::{Body, Pane, Session, file::Where, hosts::HostId};
use crate::{
	daemon::client::GitHubFound,
	github::{Page, Target},
};

/// How many pages Back remembers.
const HISTORY: usize = 64;

/// A GitHub block's page and history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubBlock {
	/// The page shown.
	pub target:  Target,
	/// The pages Back returns to, the latest last.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub back:    Vec<Target>,
	/// The pages Forward returns to, the next last.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub forward: Vec<Target>,
	/// What its view last named the page (`#91 Fix the flaky park tests`);
	/// empty until it read it.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub title:   String,
}

impl GitHubBlock {
	/// A block on `target`.
	pub const fn new(target: Target) -> Self {
		Self { target, back: Vec::new(), forward: Vec::new(), title: String::new() }
	}

	/// Shows `target`. Another page goes on the Back list; the same page on
	/// another tab, filter or job replaces it. False when it already shows.
	pub fn navigate(&mut self, target: Target) -> bool {
		if self.target == target {
			return false;
		}
		let previous = std::mem::replace(&mut self.target, target);
		if !previous.same_page(&self.target) {
			self.back.push(previous);
			if self.back.len() > HISTORY {
				self.back.remove(0);
			}
			self.title.clear();
		}
		self.forward.clear();
		true
	}

	/// Back to the previous page; false when there is none.
	pub fn back(&mut self) -> bool {
		let Some(previous) = self.back.pop() else {
			return false;
		};
		self
			.forward
			.push(std::mem::replace(&mut self.target, previous));
		self.title.clear();
		true
	}

	/// Forward to the next page; false when there is none.
	pub fn forward(&mut self) -> bool {
		let Some(next) = self.forward.pop() else {
			return false;
		};
		self.back.push(std::mem::replace(&mut self.target, next));
		self.title.clear();
		true
	}

	/// Its title: what its view read, else the page's kind and number.
	pub fn name(&self) -> &str {
		if !self.title.is_empty() {
			return &self.title;
		}
		match self.target.page() {
			Page::Pulls => "Pull requests",
			Page::Issues => "Issues",
			Page::Runs => "Actions",
			Page::Pull => "Pull request",
			Page::Issue => "Issue",
			Page::Run => "Workflow run",
		}
	}

	/// The glyph lists of blocks show for it, by its page's kind (as its
	/// tab's, [`crate::program::Program::glyph`]).
	pub const fn icon(&self) -> tern_icons::Icon {
		crate::program::Program::GitHub(self.target.page()).glyph()
	}
}

impl Pane {
	/// A GitHub block showing `block`'s page, working in `cwd` (the folder
	/// it was opened from).
	pub(super) fn github_block(id: u64, cwd: std::path::PathBuf, block: GitHubBlock) -> Self {
		Self { body: Body::GitHub(Box::new(block)), ..Self::new(id, cwd, None) }
	}

	/// A GitHub block's state.
	pub fn github(&self) -> Option<&GitHubBlock> {
		match &self.body {
			Body::GitHub(block) => Some(block),
			_ => None,
		}
	}

	/// A GitHub block's state, mutably.
	pub fn github_mut(&mut self) -> Option<&mut GitHubBlock> {
		match &mut self.body {
			Body::GitHub(block) => Some(block),
			_ => None,
		}
	}

	/// Whether it is a GitHub block.
	pub const fn is_github(&self) -> bool {
		matches!(self.body, Body::GitHub(_))
	}
}

impl Session {
	/// Shows `target` in a GitHub block, which takes focus: the focused
	/// one, else one in the focused pane's tab, else a new block placed
	/// `how` on the current host. Its id.
	pub fn open_github(&mut self, target: Target, how: Where) -> u64 {
		let tab = self.focus_id().map(|f| self.tab_of(f));
		let reuse = self
			.focused()
			.filter(|p| p.is_github())
			.map(|p| p.id)
			.or_else(|| {
				let tab = tab??;
				self
					.panes
					.iter()
					.filter(|p| p.is_github() && self.tab_of(p.id) == Some(tab))
					.map(|p| p.id)
					.next()
			});
		if let Some(id) = reuse
			&& !matches!(how, Where::Tab)
		{
			self.navigate_github(id, target);
			self.focus(id);
			return id;
		}
		let host = self.current_host();
		let focus = self.focus_id();
		let cwd = self
			.focused()
			.map_or_else(super::home_dir, |p| p.dir.path.clone());
		let id = self.id_on(host);
		tracing::debug!(id, url = %target.url(), "github block opened");
		self.push_pane(Pane::github_block(id, cwd, GitHubBlock::new(target)));
		self.put(focus, id, how);
		id
	}

	/// Asks host `at`, where pane `id`'s directory is, for the github.com
	/// repository of the checkout there
	/// ([`crate::daemon::client::GitLink::github`]); `done` hears it, or why
	/// the host cannot say, on any thread.
	pub fn find_github(&self, at: HostId, id: u64, done: GitHubFound) {
		let host = self.host(at);
		match (host.and_then(|h| h.git.as_ref()), self.pane(id)) {
			(Some(git), Some(pane)) => git.github(&pane.dir.path, done),
			_ => done(Err(stencil_i18n::tr!(
				"cli.session_hosts.is_not_connected",
				name = host.map_or("", |h| h.name.as_str()),
			))),
		}
	}

	/// Shows `target` in GitHub block `id`; false when it is none or shows
	/// it already.
	pub fn navigate_github(&mut self, id: u64, target: Target) -> bool {
		let Some(block) = self.pane_mut(id).and_then(Pane::github_mut) else {
			return false;
		};
		if !block.navigate(target) {
			return false;
		}
		self.touch();
		true
	}

	/// Changes GitHub block `id` through `f` and marks the session changed.
	pub fn update_github<R>(&mut self, id: u64, f: impl FnOnce(&mut GitHubBlock) -> R) -> Option<R> {
		let out = f(self.pane_mut(id)?.github_mut()?);
		self.touch();
		Some(out)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::github::{PullTab, Repo, State};

	fn pull(number: u64, tab: PullTab) -> Target {
		Target::Pull { repo: Repo::new("o", "r"), number, tab }
	}

	#[test]
	fn tabs_replace_and_pages_stack() {
		let list =
			Target::Pulls { repo: Repo::new("o", "r"), state: State::Open, query: String::new() };
		let mut block = GitHubBlock::new(list.clone());
		assert!(block.navigate(pull(1, PullTab::Conversation)));
		assert!(block.navigate(pull(1, PullTab::Files)));
		assert!(!block.navigate(pull(1, PullTab::Files)));
		assert_eq!(block.back, [list.clone()]);
		assert!(block.back());
		assert_eq!(block.target, list);
		assert!(block.forward());
		assert_eq!(block.target, pull(1, PullTab::Files));
		assert!(!block.forward());
		// A new page drops what Forward held.
		assert!(block.back());
		assert!(block.navigate(pull(2, PullTab::Conversation)));
		assert!(block.forward.is_empty());
	}
}
