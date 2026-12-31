//! Glimpses: a block shown over its tab for a look ([`Where::Glimpse`]).
//!
//! A tab shows at most one, and the window one at a time, in no split and
//! over no leaf. It remembers the leaf focused when it opened (its owner),
//! where focus goes back when it leaves. Opening another glimpse ends it,
//! and so does showing another tab; ending closes the block unless it
//! holds work ([`Session::disposable`]: unsaved text, a program, a
//! database), which stays beside its owner instead (in a tab of its own
//! when the owner has its tab to itself, [`Session::indivisible`]). Kept
//! ([`Session::keep_glimpse`]), it goes where a block opened that way
//! would; dropped on a pane ([`Session::land_glimpse`]), where a moved pane
//! would land. A page loads in the private store while it is a glimpse and
//! in the one a new page starts in once it is not
//! ([`Session::detach_glimpse`]): a look runs its scripts where nothing the
//! user is signed in to is. Restarts forget a glimpse, except one holding work,
//! which comes back as a `PiP` over its owner (`session::attach`).
//! A terminal Glimpse instead hides without ending its shell. The tab
//! owns that shell even when hidden, and restores it hidden after a restart.
//!
//! The view (`view::glimpse`) draws it centered over the stage, dims the
//! blocks under it, and closes it on a press outside it.

use stencil_webview::WebProfile;

use super::{LaunchRole, Session, Tab, file::Where, hosts, pip};
use crate::layout::{Axis, Corner, Node, Pip, Place};

/// A tab's glimpse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glimpse {
	/// The block shown.
	pub pane:  u64,
	/// The focused leaf when it opened; anchors the tab's layout.
	pub owner: u64,
	/// The block to refocus, which may be floating over `owner`.
	return_to: u64,
}

impl Session {
	/// The active tab's glimpse.
	pub fn glimpse(&self) -> Option<Glimpse> {
		self.tab()?.glimpse
	}

	/// Whether pane `id` is a tab's interactive Glimpse shell, visible or
	/// hidden.
	pub fn is_terminal_glimpse(&self, id: u64) -> bool {
		self.tabs.iter().any(|t| t.terminal_glimpse == Some(id))
	}

	/// Hides the visible terminal Glimpse, or shows the tab's shell, starting
	/// it in the focused block's directory the first time.
	pub fn toggle_terminal_glimpse(&mut self) {
		if self.hide_terminal_glimpse() {
			return;
		}
		let Some(tab) = self.tab() else {
			return;
		};
		let id = if let Some(id) = tab.terminal_glimpse {
			id
		} else {
			let (at, space) = (self.nav.active, tab.space);
			let cwd = self.implicit_launch_dir();
			let id = self.add_pane_on(space, cwd, None, LaunchRole::Auto, None, Some(at));
			self.tabs[at].terminal_glimpse = Some(id);
			id
		};
		self.open_glimpse(id);
	}

	/// Hides the active tab's terminal Glimpse without closing its shell.
	/// Returns whether a terminal Glimpse was visible.
	pub fn hide_terminal_glimpse(&mut self) -> bool {
		let Some(tab) = self.tab() else {
			return false;
		};
		if !tab
			.glimpse
			.is_some_and(|g| tab.terminal_glimpse == Some(g.pane))
		{
			return false;
		}
		self.dismiss_glimpse(self.nav.active);
		self.touch();
		true
	}

	/// Tab `at`'s last leaf leaves it for elsewhere: its terminal Glimpse
	/// becomes the tab's block, so moving a block never ends a shell. Returns
	/// whether there was one.
	pub(super) fn promote_terminal_glimpse(&mut self, at: usize) -> bool {
		let tab = &mut self.tabs[at];
		let Some(id) = tab.terminal_glimpse.take() else {
			return false;
		};
		tab.glimpse.take_if(|g| g.pane == id);
		tab.root = Node::Leaf(id);
		tab.focus = id;
		tab.zoomed = false;
		tracing::debug!(id, tab = tab.id, "terminal glimpse took its tab over");
		true
	}

	/// Whether pane `id` is a tab's glimpse.
	pub fn is_glimpse(&self, id: u64) -> bool {
		self
			.tabs
			.iter()
			.any(|t| t.glimpse.is_some_and(|g| g.pane == id))
	}

	/// The leaf under pane `id`: a `PiP`'s or the glimpse's owner, the
	/// Workplane a sheet or tile lies on, else `id`.
	pub(super) fn leaf_under(&self, id: u64) -> u64 {
		self
			.tabs
			.iter()
			.find_map(|t| t.glimpse.filter(|g| g.pane == id))
			.map_or_else(|| self.tab_of(id).map_or(id, |at| self.tabs[at].leaf_of(id)), |g| g.owner)
	}

	/// Shows new block `id` or the active tab's terminal Glimpse over its
	/// focused leaf, dismissing the previous glimpse. Only the terminal
	/// takes focus. `None` without a tab or for a block of another host.
	pub(super) fn open_glimpse(&mut self, id: u64) -> Option<u64> {
		if hosts::host_of(self.tab()?.id) != hosts::host_of(id) {
			return None;
		}
		for at in 0..self.tabs.len() {
			self.dismiss_glimpse(at);
		}
		let tab = self.tab_mut()?;
		let owner = tab.focused_leaf();
		let return_to = if tab.terminal_glimpse == Some(id) {
			std::mem::replace(&mut tab.focus, id)
		} else {
			owner
		};
		tab.glimpse = Some(Glimpse { pane: id, owner, return_to });
		tracing::debug!(id, owner, "glimpse opened");
		self.touch();
		Some(id)
	}

	/// Keeps the active tab's glimpse where `how` says, as a block opened
	/// that way goes ([`Self::put`]; `Default` beside its owner), and
	/// focuses it. Its id; `None` without a glimpse, or for `how`
	/// [`Where::Glimpse`].
	pub fn keep_glimpse(&mut self, how: Where) -> Option<u64> {
		if how == Where::Glimpse {
			return None;
		}
		let g = self.glimpse()?;
		self.detach_glimpse(self.nav.active, g.pane);
		self.put(Some(g.owner), g.pane, how);
		tracing::debug!(id = g.pane, ?how, "glimpse kept");
		Some(g.pane)
	}

	/// Lands the glimpse dropped on pane `target` at `place`, as a block
	/// opened there would: an edge splits `target` on that side, the center
	/// opens it over `target` until it closes ([`Where::Over`]), a corner
	/// floats it over `target` there. False, nothing changed, for a target
	/// that is no leaf of a tab on the glimpse's host.
	pub(super) fn land_glimpse(&mut self, target: u64, place: Place) -> bool {
		let Some(g) = self.tabs.iter().find_map(|t| t.glimpse) else {
			return false;
		};
		let (Some(from), Some(to)) = (self.tab_of(g.pane), self.tab_of(target)) else {
			return false;
		};
		if !self.tabs[to].root.contains(target) || hosts::host_of(target) != hosts::host_of(g.pane) {
			return false;
		}
		self.detach_glimpse(from, g.pane);
		match place {
			Place::Edge(dir) => self.split_file(target, g.pane, dir),
			Place::Swap => self.open_over(target, g.pane),
			Place::Float(corner) => {
				let Some(at) = self.panes.iter().position(|p| p.id == g.pane) else {
					return false;
				};
				let pane = self.panes.remove(at);
				self.new_pip(pane, target, Some(corner));
			},
		}
		tracing::debug!(id = g.pane, target, ?place, "glimpse landed");
		true
	}

	/// Detaches a glimpse for an explicit close or move, even if it is hidden.
	/// However a glimpse becomes a lasting block, its page leaves the private
	/// store.
	pub(super) fn detach_glimpse(&mut self, at: usize, pane: u64) -> bool {
		let tab = &mut self.tabs[at];
		let terminal = tab.terminal_glimpse.take_if(|id| *id == pane).is_some();
		let shown = Self::take_glimpse(tab, pane);
		if shown {
			self.leave_private(pane);
		}
		shown || terminal
	}

	/// Takes the visible glimpse off the stage and returns focus.
	fn take_glimpse(tab: &mut Tab, pane: u64) -> bool {
		let Some(g) = tab.glimpse.take_if(|g| g.pane == pane) else {
			return false;
		};
		if tab.focus == pane {
			tab.focus = g.restored_focus(tab);
		}
		true
	}

	/// Moves block `id`'s private pages, and the one its source goes back to,
	/// to the store a new page starts in; one the user moved to another store
	/// stays there.
	pub(super) fn leave_private(&mut self, id: u64) {
		let Some(pane) = self.pane(id) else {
			return;
		};
		let private = |profile: &WebProfile| *profile == WebProfile::Private;
		let page = pane.file().and_then(|b| b.page.as_ref());
		if !page.is_some_and(|(profile, _)| private(profile))
			&& !pane
				.tabs()
				.is_some_and(|tabs| tabs.iter().any(|(_, page)| private(&page.profile)))
		{
			return;
		}
		let profile = self.new_page_profile(&pane.dir.path, hosts::host_of(id));
		let Some(pane) = self.pane_mut(id) else {
			return;
		};
		if let Some((look, _)) = pane.file_mut().and_then(|b| b.page.as_mut()) {
			*look = profile;
		} else if let Some(tabs) = pane.tabs_mut() {
			for page in tabs.pages_mut().filter(|page| private(&page.profile)) {
				page.move_to(profile.clone());
			}
		}
	}

	/// Ends tab `at`'s glimpse; one holding work ([`Self::disposable`]) is
	/// kept beside its owner instead, or, its owner having its tab to itself
	/// ([`Self::indivisible`]), in a tab of its own after every tab.
	fn dismiss_glimpse(&mut self, at: usize) {
		let Some(g) = self.tabs.get(at).and_then(|t| t.glimpse) else {
			return;
		};
		let tab = &mut self.tabs[at];
		Self::take_glimpse(tab, g.pane);
		if tab.terminal_glimpse == Some(g.pane) {
			return;
		}
		self.leave_private(g.pane);
		if self.disposable(g.pane) {
			tracing::debug!(id = g.pane, "glimpse ended");
			self.end(&[g.pane]);
			return;
		}
		let id = self.id_on(hosts::host_of(g.pane));
		let root = &self.tabs[at].root;
		let owner = Some(g.owner)
			.filter(|&o| root.contains(o))
			.or_else(|| root.leaves().first().copied())
			.unwrap_or(g.owner);
		if self.indivisible(owner) {
			tracing::debug!(id = g.pane, owner, "glimpse holding work kept in a tab of its own");
			self.push_tab(Tab::alone(id, self.tabs[at].space, g.pane));
			return;
		}
		self.tabs[at].root.split(owner, g.pane, id, Axis::Row);
		tracing::debug!(id = g.pane, owner, "glimpse holding work kept beside its owner");
	}

	/// Whether ending block `id` loses nothing: a clean file block (not a
	/// note), a browser page, a git block, the task manager, a screen or a
	/// profile. A glimpse of anything else holds work it never ends on its
	/// own.
	pub(super) fn disposable(&self, id: u64) -> bool {
		self.pane(id).is_some_and(|p| match p.file() {
			Some(block) => block.replaceable(),
			None => {
				p.page().is_some()
					|| p.git().is_some()
					|| p.procs().is_some()
					|| p.screen().is_some()
					|| p.profile().is_some()
			},
		})
	}

	/// Holds glimpses to their rules after a change ([`Self::touch`]): one on
	/// a tab not shown is dismissed, one whose block closed is forgotten,
	/// one whose owner left the tree takes the tab's focused leaf (or its
	/// first). A glimpse whose tab went without it ends, or, holding work,
	/// lands beside the focused pane.
	pub(super) fn settle_glimpse(&mut self) {
		let shown = self.tab().map(|t| t.id);
		for at in 0..self.tabs.len() {
			let Some(g) = self.tabs[at].glimpse else {
				continue;
			};
			if self.pane(g.pane).is_none() {
				self.detach_glimpse(at, g.pane);
			} else if Some(self.tabs[at].id) != shown {
				self.dismiss_glimpse(at);
			} else if !self.tabs[at].root.contains(g.owner) {
				let tab = &mut self.tabs[at];
				let owner = Some(tab.focused_leaf())
					.filter(|&l| tab.root.contains(l))
					.or_else(|| tab.root.leaves().first().copied());
				if let (Some(owner), Some(glimpse)) = (owner, tab.glimpse.as_mut()) {
					glimpse.owner = owner;
				}
			}
		}
		let held = self.tabs.iter().find_map(|t| t.glimpse.map(|g| g.pane));
		let gone = std::mem::replace(&mut self.nav.glimpsed, held).filter(|&p| {
			Some(p) != held && self.pane(p).is_some() && self.tab_of(p).is_none() && !self.parked(p)
		});
		if let Some(gone) = gone {
			if self.disposable(gone) {
				tracing::debug!(id = gone, "glimpse ended with its tab");
				self.end(&[gone]);
			} else {
				tracing::debug!(id = gone, "glimpse holding work outlived its tab");
				self.leave_private(gone);
				let focus = self.focus_id();
				self.open_beside(focus, gone);
			}
		}
	}

	/// The `PiP` a restart brings tab `tab`'s glimpse back as: one holding
	/// work floats over its owner; a disposable one is forgotten.
	pub(super) fn saved_glimpse(&self, tab: &Tab) -> Option<Pip> {
		let g = tab
			.glimpse
			.filter(|g| tab.terminal_glimpse != Some(g.pane) && !self.disposable(g.pane))?;
		let pane = self.pane(g.pane)?;
		Some(Pip {
			pane:       g.pane,
			owner:      g.owner,
			corner:     Corner::BottomRight,
			size:       pip::default_size(pane),
			focus_size: None,
			stashed:    None,
			raised:     g.pane,
			home:       None,
			natural:    None,
		})
	}

	/// Whether a restart forgets block `id`: a disposable glimpse.
	pub(super) fn forgets(&self, id: u64) -> bool {
		self.is_glimpse(id) && self.disposable(id)
	}

	/// Tab `tab`'s focused block as a restart sees it: the owner while a
	/// glimpse it forgets has focus.
	pub(super) fn saved_focus(&self, tab: &Tab) -> u64 {
		match tab.glimpse {
			Some(g)
				if g.pane == tab.focus
					&& (tab.terminal_glimpse == Some(g.pane) || self.disposable(g.pane)) =>
			{
				g.restored_focus(tab)
			},
			_ => tab.focus,
		}
	}
}

impl Glimpse {
	/// The original block if it still belongs to the tab, otherwise its leaf.
	fn restored_focus(self, tab: &Tab) -> u64 {
		if tab.holds(self.return_to) {
			self.return_to
		} else if tab.root.contains(self.owner) {
			self.owner
		} else {
			tab.root.leaves()[0]
		}
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::{
		layout::{Dir, Node},
		session::{
			Pane,
			file::{FileRef, Open},
		},
		settings::Settings,
	};

	/// A session whose tab is `a | b`, focus on `b`.
	fn two() -> (Session, u64, u64) {
		let mut s = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let a = s.focus_id().expect("a pane");
		s.split(Axis::Row);
		let b = s.focus_id().expect("a second pane");
		(s, a, b)
	}

	/// Glimpses file `name`; the block showing it.
	fn glimpse(s: &mut Session, name: &str) -> u64 {
		let file = FileRef { host: hosts::LOCAL, path: PathBuf::from("/tmp").join(name) };
		s.open_file(&Open::new(file, Where::Glimpse))
			.expect("opens")
			.id
	}

	/// Gives file block `id` unsaved text.
	fn edit(s: &mut Session, id: u64) {
		s.pane_mut(id)
			.and_then(Pane::file_mut)
			.expect("a file block")
			.dirty = true;
	}

	#[test]
	fn a_glimpse_floats_over_the_tab_leaving_layout_and_focus_alone() {
		let (mut s, a, b) = two();
		let g = glimpse(&mut s, "one.rs");
		let tab = s.tab().expect("tab");
		assert_eq!(tab.root.leaves(), [a, b]);
		assert_eq!(tab.focus, b);
		assert_eq!(s.glimpse(), Some(Glimpse { pane: g, owner: b, return_to: b }));
		assert!(tab.visible().contains(&g));
		// The next look shows its file in the same clean block.
		assert_eq!(glimpse(&mut s, "two.rs"), g);
		assert!(
			s.pane(g)
				.and_then(Pane::file)
				.is_some_and(|f| f.file.path.ends_with("two.rs"))
		);
	}

	#[test]
	fn a_glimpse_holding_work_is_kept_beside_its_owner_never_ended() {
		let (mut s, a, b) = two();
		let g = glimpse(&mut s, "one.rs");
		edit(&mut s, g);
		let h = glimpse(&mut s, "two.rs");
		assert_ne!(h, g, "unsaved text is never retargeted");
		assert_eq!(s.tab().expect("tab").root.leaves(), [a, b, g]);
		assert_eq!(s.glimpse().map(|x| x.pane), Some(h));
		// Showing another tab ends the clean one.
		s.new_tab();
		assert!(s.pane(h).is_none());
		assert!(s.tabs.iter().all(|t| t.glimpse.is_none()));
	}

	#[test]
	fn focus_returns_to_the_owner_when_a_focused_glimpse_closes() {
		let (mut s, _, b) = two();
		let g = glimpse(&mut s, "one.rs");
		s.focus(g);
		let tab = s.tab().expect("tab");
		assert_eq!(tab.focus, g);
		assert_eq!(tab.focused_leaf(), b);
		s.close_pane(g);
		assert!(s.pane(g).is_none());
		assert_eq!(s.focus_id(), Some(b));
	}

	#[test]
	fn kept_and_dropped_glimpses_land_as_new_blocks_there_would() {
		let (mut s, a, b) = two();
		let g = glimpse(&mut s, "one.rs");
		assert_eq!(s.keep_glimpse(Where::Beside), Some(g));
		assert_eq!(s.tab().expect("tab").root.leaves(), [a, b, g]);
		assert_eq!(s.focus_id(), Some(g));
		assert_eq!(s.glimpse(), None);
		let h = glimpse(&mut s, "two.rs");
		assert!(s.move_pane(h, a, Place::Edge(Dir::Left)));
		assert_eq!(s.tab().expect("tab").root.leaves(), [h, a, b, g]);
		let f = glimpse(&mut s, "three.rs");
		assert!(s.move_pane(f, b, Place::Float(Corner::TopLeft)));
		let tab = s.tab().expect("tab");
		assert_eq!(tab.pip(f).map(|p| (p.owner, p.corner)), Some((b, Corner::TopLeft)));
		let o = glimpse(&mut s, "four.rs");
		assert!(s.move_pane(o, b, Place::Swap));
		assert!(s.tab().expect("tab").root.contains(o));
		assert!(s.parked(b), "the pane under it waits until it closes");
	}

	#[test]
	fn opening_the_glimpsed_file_somewhere_keeps_the_glimpse_there() {
		let (mut s, a, b) = two();
		let g = glimpse(&mut s, "one.rs");
		let file = FileRef { host: hosts::LOCAL, path: PathBuf::from("/tmp/one.rs") };
		let opened = s.open_file(&Open::new(file, Where::Tab)).expect("opens");
		assert_eq!(opened.id, g);
		assert_eq!(s.tab().expect("new tab").root, Node::Leaf(g));
		assert_eq!(s.tabs[0].root.leaves(), [a, b]);
	}

	/// The next look takes the card over from an HTML file's page, as from a
	/// file; a web page, or a page among other tabs, is no look at a file.
	#[test]
	fn the_next_look_takes_the_card_over_from_a_files_page_only() {
		use stencil_kit::browser::{Page, TabEdit, Tabs};

		let (mut s, ..) = two();
		let look = |s: &mut Session, url: &str| {
			let g = glimpse(s, "one.html");
			s.bind_file_body(g, crate::session::Body::Browser(Tabs::new(Page::new(url.to_owned()))));
			g
		};
		let page = look(&mut s, "file:///tmp/one.html?tab=2#top");
		assert_eq!(s.page_file(page).map(|f| f.path), Some(PathBuf::from("/tmp/one.html")));
		assert_eq!(s.pane(page).map(Pane::label).as_deref(), Some("one.html"));
		assert_eq!(glimpse(&mut s, "two.rs"), page);
		assert!(
			s.pane(page)
				.and_then(Pane::file)
				.is_some_and(|f| f.file.path.ends_with("two.rs"))
		);

		for url in ["https://example.com/one.html", "file:///tmp/drawing.svg"] {
			let web = look(&mut s, url);
			assert_eq!(s.page_file(web), None, "{url}");
			assert_ne!(glimpse(&mut s, "two.rs"), web, "{url}");
		}
		let tabbed = look(&mut s, "file:///tmp/one.html");
		s.edit_tabs(tabbed, TabEdit::New);
		assert_ne!(glimpse(&mut s, "two.rs"), tabbed);
	}

	/// A page is private while glimpsed, no restart brings it back, and each
	/// way to a lasting block takes its tabs to the store new pages start in,
	/// but one the user moved elsewhere.
	#[test]
	fn a_kept_page_leaves_the_private_store_with_its_tabs() {
		use stencil_kit::browser::{Page, Tabs};

		let (mut s, a, b) = two();
		let named = |name: &str| WebProfile::Named(name.to_owned());
		s.settings.browser_data = crate::settings::BrowserData::Profile(String::from("Work"));
		let work = s.new_page_profile(std::path::Path::new("/tmp"), hosts::LOCAL);
		assert_ne!(work, WebProfile::Default);
		let drops = [
			None,
			Some((a, Place::Edge(Dir::Left))),
			Some((b, Place::Float(Corner::TopLeft))),
			Some((b, Place::Swap)),
		];
		let first = s.nav.active;
		for drop in drops {
			s.select_tab(first);
			let g = glimpse(&mut s, "one.html");
			let page =
				Page { profile: WebProfile::Private, ..Page::new("file:///tmp/one.html".into()) };
			s.bind_file_body(g, crate::session::Body::Browser(Tabs::new(page)));
			assert!(s.open_web_tab(g, "file:///tmp/two.html", 0));
			assert!(s.open_web_tab(g, "https://example.com/", 0));
			let last = s.pane_mut(g).and_then(Pane::tabs_mut).expect("a page");
			last
				.pages_mut()
				.last()
				.expect("a tab")
				.move_to(named("mine"));
			let saved = s.structure(hosts::LOCAL);
			assert!(saved.panes.iter().all(|p| p.id != g), "a restart forgets it");
			let kept = match drop {
				Some((target, place)) => s.move_pane(g, target, place),
				None => s.keep_glimpse(Where::Tab).is_some(),
			};
			assert!(kept, "{drop:?}");
			let tabs = s.pane(g).and_then(Pane::tabs).expect("a page");
			let stores: Vec<_> = tabs.iter().map(|(_, page)| page.profile.clone()).collect();
			assert_eq!(stores.iter().filter(|p| **p == work).count(), 2, "{stores:?}");
			assert!(stores.contains(&named("mine")), "{stores:?}");
		}
	}

	#[test]
	fn a_glimpse_ends_with_its_tab() {
		let (mut s, ..) = two();
		s.new_tab();
		let g = glimpse(&mut s, "one.rs");
		s.close_tab(s.nav.active);
		assert!(s.pane(g).is_none());
	}

	#[test]
	fn a_terminal_glimpse_gives_focus_back_to_the_floating_block_that_opened_it() {
		let (mut s, _, owner) = two();
		let pip = s.new_browser("https://example.com/", Where::Pip);
		assert_eq!(s.focus_id(), Some(pip));
		s.toggle_terminal_glimpse();
		let terminal = s.glimpse().expect("shell shows").pane;
		assert_eq!(s.focus_id(), Some(terminal));
		assert_eq!(s.tab().expect("tab").focused_leaf(), owner);
		assert!(s.hide_terminal_glimpse());
		assert_eq!(s.focus_id(), Some(pip));
		assert!(!s.visible().contains(&terminal));
		assert!(s.pane(terminal).is_some());
		s.toggle_terminal_glimpse();
		s.close_focused();
		assert_eq!(s.focus_id(), Some(pip));
		assert!(s.pane(terminal).is_none());
	}

	#[test]
	fn replacing_a_terminal_glimpse_with_a_file_keeps_its_shell_until_the_tab_closes() {
		let (mut s, ..) = two();
		s.toggle_terminal_glimpse();
		let terminal = s.glimpse().expect("a shell").pane;
		let file = glimpse(&mut s, "one.rs");
		assert_eq!(s.glimpse().expect("a file").pane, file);
		assert!(!s.visible().contains(&terminal));
		assert_eq!(s.pane_space(terminal), Some(s.space));
		s.close_tab(s.nav.active);
		assert!(s.pane(terminal).is_none(), "closing the tab ends its hidden shell");
	}

	#[test]
	fn restarts_forget_a_clean_glimpse_and_bring_unsaved_text_back_floating() {
		let (mut s, ..) = two();
		let shells = s.structure(hosts::LOCAL).panes.len();
		let g = glimpse(&mut s, "one.rs");
		s.focus(g);
		let saved = s.structure(hosts::LOCAL);
		assert_eq!(saved.panes.len(), shells);
		assert!(saved.tabs[0].pips.is_empty());
		assert!(
			saved.panes.iter().any(|p| p.id == saved.tabs[0].focus),
			"focus is saved on a block that comes back"
		);
		edit(&mut s, g);
		let saved = s.structure(hosts::LOCAL);
		assert_eq!(saved.panes.len(), shells + 1);
		assert_eq!(saved.tabs[0].pips.len(), 1);
	}
}
