//! What the side tabs are grouped by ([`TabGrouping`]): the groups
//! ([`Session::side_groups`]), which of them are folded, and the status a
//! tab counts as ([`TabStatus`]).
//!
//! Grouping is a view over the tabs: a tab's session, the tabs' and
//! sessions' order and the tab numbers stay as they are. Every grouping
//! lists one host's tabs together, as the host heads between them carry its
//! connection and Retry.
//!
//! A split tab goes by its most urgent pane's status, and by the directory
//! of its first pane that has one, in reading order: not the focused one's,
//! as moving focus between two panes would move the tab.

use std::{
	borrow::Cow,
	cmp::Ordering,
	path::{Path, PathBuf},
	sync::Arc,
};

use stencil_files::sort::natural_cmp;
use stencil_hash::HashSet;
use stencil_i18n::tr;
use stencil_term::status::{Records, State};
use tern_icons::Icon;

use super::{
	Alert, Pane, Session, Tab,
	hosts::{self, HostId, host_of},
	place::Place,
};
use crate::{gitremotes::GitRemotes, settings::TabGrouping};

/// What a tab's programs say they do (OSC 7501, or the `OSC 9;4` progress
/// standing in), most urgent first. A command that reports neither has no
/// status, however long it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TabStatus {
	/// Waits on the user.
	Blocked,
	/// Failed and stopped.
	Failed,
	/// Works.
	Working,
	/// Finished a piece of work.
	Completed,
	/// Rests, waiting for the next instruction.
	Idle,
	/// Reports nothing.
	Unreported,
}

impl TabStatus {
	/// Pane `p`'s. A failure or finish outlives the program that reported it
	/// ([`Records::reported`] ends at the shell's prompt), so it counts only
	/// until then or until the user saw it.
	fn of(p: &Pane) -> Self {
		let holds =
			|alert| p.signals.alert == Some(alert) || p.statuses().is_some_and(Records::reported);
		match p.state() {
			Some(State::Blocked) if !p.hibernated => Self::Blocked,
			Some(State::Working) if !p.hibernated => Self::Working,
			Some(State::Error) if holds(Alert::Failed) => Self::Failed,
			Some(State::Done) if holds(Alert::Finished) => Self::Completed,
			Some(State::Idle) => Self::Idle,
			_ => Self::Unreported,
		}
	}

	/// Its word in the saved folds.
	pub const fn key(self) -> &'static str {
		match self {
			Self::Blocked => "blocked",
			Self::Failed => "failed",
			Self::Working => "working",
			Self::Completed => "completed",
			Self::Idle => "idle",
			Self::Unreported => "none",
		}
	}

	/// Its group's name.
	fn label(self) -> Cow<'static, str> {
		match self {
			Self::Blocked => tr!("core.tab_status.blocked"),
			Self::Failed => tr!("core.tab_status.failed"),
			Self::Working => tr!("core.tab_status.working"),
			Self::Completed => tr!("core.tab_status.completed"),
			Self::Idle => tr!("core.tab_status.idle"),
			Self::Unreported => tr!("core.tab_status.no_status"),
		}
	}
}

/// A directory: on the pane's own machine, or on the one its `ssh` reached.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DirAt {
	/// The machine reached from the pane.
	ssh:  Option<String>,
	path: PathBuf,
}

/// What a group of side tabs is, under its host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GroupKey {
	/// A session, by its space id.
	Session(u64),
	/// Tabs with one status.
	Status(HostId, TabStatus),
	/// Tabs in one directory (`None`: in none).
	Directory(HostId, Option<DirAt>),
	/// Tabs in checkouts of one repository, by its remote's
	/// [`stencil_git::forge::remote_key`] (`None`: of none).
	Remote(HostId, Option<Arc<str>>),
}

impl GroupKey {
	/// The host its tabs are on.
	pub fn host(&self) -> HostId {
		match self {
			Self::Session(space) => host_of(*space),
			Self::Status(host, _) | Self::Directory(host, _) | Self::Remote(host, _) => *host,
		}
	}

	/// The session it is.
	pub const fn session(&self) -> Option<u64> {
		match self {
			Self::Session(space) => Some(*space),
			_ => None,
		}
	}

	/// Whether it holds the tabs without a directory, remote or status.
	const fn rest(&self) -> bool {
		matches!(
			self,
			Self::Status(_, TabStatus::Unreported) | Self::Directory(_, None) | Self::Remote(_, None)
		)
	}
}

/// A group of side tabs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideGroup {
	/// What it is.
	pub key:  GroupKey,
	/// Its head's icon: a repository's code host.
	pub icon: Option<Icon>,
	/// Its name.
	pub name: String,
	/// What its name abbreviates.
	pub full: Option<String>,
	/// Its tabs, as indices into [`Session::tabs`].
	pub tabs: Vec<usize>,
}

/// The window's side by side state of its groups.
#[derive(Default)]
pub struct SideGroups {
	/// The directory and remote groups folded, for as long as the window
	/// lasts. Sessions keep their own folds ([`super::Space::folded`]) and
	/// statuses theirs in the settings.
	folded:  HashSet<GroupKey>,
	/// The repositories of the tabs' directories.
	remotes: GitRemotes,
}

/// A repository's icon and name from its remote's key: a known code host by
/// its mark, any other by its address.
fn repository(remote: &str) -> (Icon, &str) {
	match remote.split_once('/') {
		Some(("github.com", path)) => (Icon::Github, path),
		Some(("gitlab.com", path)) => (Icon::Gitlab, path),
		_ => (Icon::Branch, remote),
	}
}

impl Session {
	/// Tab `tab`'s status: its most urgent pane's.
	pub fn tab_status(&self, tab: &Tab) -> TabStatus {
		tab.root
			.leaves()
			.into_iter()
			.filter_map(|id| self.pane(id))
			.map(TabStatus::of)
			.min()
			.unwrap_or(TabStatus::Unreported)
	}

	/// The group tab `tab` belongs to now.
	pub fn group_key(&self, tab: &Tab) -> GroupKey {
		let host = host_of(tab.space);
		match self.settings.tab_grouping {
			TabGrouping::Session => GroupKey::Session(tab.space),
			TabGrouping::Status => GroupKey::Status(host, self.tab_status(tab)),
			TabGrouping::Directory => GroupKey::Directory(host, self.dir_of(tab)),
			TabGrouping::Remote => GroupKey::Remote(
				host,
				self
					.checkout_dir(tab)
					.and_then(|dir| self.side_groups.remotes.get(host, dir))
					.cloned(),
			),
		}
	}

	/// Whether tab `tab`'s [`Self::group_key`] isn't known yet: its remote is
	/// still to be read.
	pub fn group_unread(&self, tab: &Tab) -> bool {
		self.settings.tab_grouping == TabGrouping::Remote
			&& self
				.checkout_dir(tab)
				.is_some_and(|dir| !self.side_groups.remotes.has_read(host_of(tab.space), dir))
	}

	/// The side tabs' groups in the list's order ([`TabGrouping`]): sessions
	/// in switcher order, empty ones too; statuses by urgency; directories
	/// and remotes by name. Tabs keep the sessions' order within a group.
	/// `key` says which group a tab is listed in, among those of the grouping
	/// set.
	pub fn side_groups(&self, key: impl Fn(&Tab) -> GroupKey) -> Vec<SideGroup> {
		let by = self.settings.tab_grouping;
		if by == TabGrouping::Session {
			return self
				.listed_spaces()
				.into_iter()
				.map(|sp| SideGroup {
					key:  GroupKey::Session(sp.id),
					icon: None,
					name: sp.name.clone(),
					full: None,
					tabs: self.space_tabs(sp.id),
				})
				.collect();
		}
		let mut groups: Vec<SideGroup> = Vec::new();
		for space in self.listed_spaces() {
			for index in self.space_tabs(space.id) {
				let key = key(&self.tabs[index]);
				if let Some(group) = groups.iter_mut().find(|g| g.key == key) {
					group.tabs.push(index);
				} else {
					groups.push(self.side_group(key, index));
				}
			}
		}
		// The spaces came host by host, so each host's groups are a run.
		for host in groups.chunk_by_mut(|a, b| a.key.host() == b.key.host()) {
			host.sort_by(|a, b| match (&a.key, &b.key) {
				(GroupKey::Status(_, a), GroupKey::Status(_, b)) => a.cmp(b),
				_ => a
					.key
					.rest()
					.cmp(&b.key.rest())
					.then_with(|| natural_cmp(a.name.as_bytes(), b.name.as_bytes()))
					.then_with(|| match (&a.full, &b.full) {
						(Some(a), Some(b)) => natural_cmp(a.as_bytes(), b.as_bytes()),
						_ => Ordering::Equal,
					}),
			});
		}
		groups
	}

	/// The group `key`, named, holding tab `index`.
	fn side_group(&self, key: GroupKey, index: usize) -> SideGroup {
		let (icon, name, full) = match &key {
			GroupKey::Status(_, status) => (None, status.label().into_owned(), None),
			GroupKey::Directory(host, Some(at)) => match &at.ssh {
				None => {
					// Without its checkout, which is known only for the panes on
					// screen: a worktree's name would change on its first visit.
					let place = Place::of(&at.path, &self.home_on(*host), None);
					(None, place.label, Some(place.path))
				},
				Some(ssh) => {
					let path = format!("{ssh}:{}", at.path.display());
					(None, path.clone(), Some(path))
				},
			},
			GroupKey::Directory(_, None) => (None, tr!("core.vtabs.no_directory").into_owned(), None),
			GroupKey::Remote(_, Some(remote)) => {
				let (icon, name) = repository(remote);
				(Some(icon), name.to_owned(), Some(remote.to_string()))
			},
			GroupKey::Remote(_, None) => (None, tr!("core.vtabs.no_remote").into_owned(), None),
			GroupKey::Session(_) => unreachable!("a session names itself"),
		};
		SideGroup { key, icon, name, full, tabs: vec![index] }
	}

	/// The panes of `tab` that work in a directory, in reading order.
	fn panes_in_dirs<'a>(&'a self, tab: &Tab) -> impl Iterator<Item = &'a Pane> + use<'a> {
		tab.root
			.leaves()
			.into_iter()
			.filter_map(|id| self.pane(id))
			.filter(|p| !p.is_carly() && !p.dir.path.as_os_str().is_empty())
	}

	/// The directory `tab` goes by.
	fn dir_of(&self, tab: &Tab) -> Option<DirAt> {
		let dir = &self.panes_in_dirs(tab).next()?.dir;
		Some(DirAt { ssh: dir.host.clone(), path: dir.path.clone() })
	}

	/// The directory `tab`'s repository is looked for in: on the pane's own
	/// machine, as the one an `ssh` reached can't be read.
	fn checkout_dir(&self, tab: &Tab) -> Option<&Path> {
		self.panes_in_dirs(tab).find_map(Self::pane_dir)
	}

	/// Reads the remotes the list groups by, while it does; [`Self::poll_git`]
	/// takes them.
	pub fn watch_remotes(&mut self) {
		let mut remotes = std::mem::take(&mut self.side_groups.remotes);
		let dirs = if self.settings.tab_grouping == TabGrouping::Remote {
			self
				.tabs
				.iter()
				.filter_map(|tab| Some((host_of(tab.space), self.checkout_dir(tab)?)))
				.collect()
		} else {
			Vec::new()
		};
		let link = |host| self.hosts.iter().find(|h| h.id == host)?.git.as_ref();
		remotes.watch(dirs, link, &self.waker_for(crate::view::services::Capability::Git));
		self.side_groups.remotes = remotes;
	}

	/// Whether the remotes [`Self::watch_remotes`] asked for are in.
	pub fn remotes_settled(&self) -> bool {
		self.side_groups.remotes.settled()
	}

	/// Takes the remotes read since; whether one changed.
	pub(super) fn poll_remotes(&mut self) -> bool {
		self.side_groups.remotes.poll()
	}

	/// A command finished in pane `id`, which may have changed its checkout's
	/// remotes.
	pub(super) fn refresh_remotes(remotes: &mut SideGroups, id: u64, dir: &Path) {
		remotes.remotes.refresh(hosts::host_of(id), dir);
	}

	/// Whether group `key` is folded.
	pub fn group_folded(&self, key: &GroupKey) -> bool {
		match key {
			GroupKey::Session(space) => self.space_of(*space).is_some_and(|s| s.folded),
			GroupKey::Status(_, status) => self
				.settings
				.tab_statuses_folded
				.iter()
				.any(|s| s == status.key()),
			key => self.side_groups.folded.contains(key),
		}
	}

	/// Folds (or unfolds) `groups`. A status folds on every host.
	pub fn fold_groups(&mut self, groups: &[GroupKey], folded: bool) {
		let mut saves = false;
		for key in groups {
			if self.group_folded(key) == folded {
				continue;
			}
			match key {
				GroupKey::Session(space) => self.set_folded(*space, folded),
				GroupKey::Status(_, status) => {
					let folds = &mut self.settings.tab_statuses_folded;
					if folded {
						folds.push(status.key().to_owned());
					} else {
						folds.retain(|s| s != status.key());
					}
					saves = true;
				},
				key if folded => {
					self.side_groups.folded.insert(key.clone());
				},
				key => {
					self.side_groups.folded.remove(key);
				},
			}
		}
		if saves {
			self.save_settings();
		}
	}
}

#[cfg(all(test, native))]
mod tests {
	use stencil_term::{Inbox, Screen, Terminal};

	use super::*;
	use crate::{
		layout::Axis,
		session::tests::Played,
		settings::{Settings, TabOrientation},
	};

	fn session(by: TabGrouping) -> Session {
		let settings =
			Settings { tabs: TabOrientation::Vertical, tab_grouping: by, ..Settings::default() };
		Session::new(settings, PathBuf::from("/tmp"), true)
	}

	/// Pane `id`'s terminal shows `output`.
	fn print(s: &mut Session, id: u64, output: &[u8]) {
		let mut screen = Screen::new(80, 24);
		screen.feed(output);
		let term = Terminal::remote(screen, Played, &Inbox::new());
		s.pane_mut(id).expect("the pane").term = Some(term);
	}

	/// Each group's name and how many tabs it holds.
	fn listed(s: &Session) -> Vec<(String, usize)> {
		s.side_groups(|tab| s.group_key(tab))
			.into_iter()
			.map(|g| (g.name, g.tabs.len()))
			.collect()
	}

	fn keys(s: &Session) -> Vec<GroupKey> {
		let groups = s.side_groups(|tab| s.group_key(tab));
		groups.into_iter().map(|g| g.key).collect()
	}

	fn names(s: &Session) -> Vec<String> {
		listed(s).into_iter().map(|(name, _)| name).collect()
	}

	#[test]
	fn a_tab_counts_as_its_most_urgent_pane() {
		let mut s = session(TabGrouping::Status);
		let first = s.focus_id().expect("a pane");
		assert_eq!(names(&s), ["No status"]);
		print(&mut s, first, b"\x1b]7501;state=working:app=omp\x07");
		assert_eq!(names(&s), ["Working"]);
		s.split(Axis::Row);
		let second = s.focus_id().expect("a second pane");
		print(&mut s, second, b"\x1b]7501;state=blocked:app=omp\x07");
		assert_eq!(names(&s), ["Blocked"], "the split's waiting pane");
		s.pane_mut(second).expect("the pane").hibernated = true;
		assert_eq!(names(&s), ["Working"], "a sleeping pane waits on nobody");
	}

	/// A finish stays its program's word until the shell prompts again, then
	/// only until it was seen: hours later the tab is no longer Completed.
	#[test]
	fn a_finish_lasts_until_the_prompt_or_until_seen() {
		let mut s = session(TabGrouping::Status);
		let id = s.focus_id().expect("a pane");
		print(&mut s, id, b"\x1b]7501;state=done:app=omp\x07");
		assert_eq!(names(&s), ["Completed"]);
		print(
			&mut s,
			id,
			b"\x1b]133;C;cmdline=omp\x07\x1b]7501;state=done:app=omp\x07\x1b]133;D;0\x07\x1b]133;A\x07",
		);
		assert_eq!(names(&s), ["No status"], "old news");
		s.pane_mut(id).expect("the pane").signals.alert = Some(Alert::Finished);
		assert_eq!(names(&s), ["Completed"], "not seen yet");
	}

	#[test]
	fn statuses_list_by_urgency_and_leave_tab_numbers_alone() {
		let mut s = session(TabGrouping::Session);
		let reports: [&[u8]; 4] = [
			b"\x1b]7501;state=idle:app=omp\x07",
			b"\x1b]7501;state=working:app=omp\x07",
			b"\x1b]7501;state=error:app=omp\x07",
			b"\x1b]7501;state=blocked:app=omp\x07",
		];
		for (i, report) in reports.into_iter().enumerate() {
			if i > 0 {
				s.new_tab();
			}
			let id = s.focus_id().expect("a pane");
			print(&mut s, id, report);
		}
		let numbered = s.numbered_tabs();
		for by in TabGrouping::ALL {
			s.settings.tab_grouping = by;
			assert_eq!(s.numbered_tabs(), numbered, "{by:?}");
			let tabs: usize = listed(&s).iter().map(|(_, n)| n).sum();
			assert_eq!(tabs, 4, "{by:?} lists every tab once");
		}
		assert_eq!(names(&s), ["Blocked", "Failed", "Working", "Idle"]);
	}

	#[test]
	fn a_tab_goes_by_its_first_directory_wherever_focus_is() {
		let mut s = session(TabGrouping::Directory);
		let first = s.focus_id().expect("a pane");
		s.pane_mut(first).expect("the pane").dir.path = PathBuf::from("/srv/item10");
		s.split(Axis::Row);
		let second = s.focus_id().expect("a second pane");
		s.pane_mut(second).expect("the pane").dir.path = PathBuf::from("/srv/item2");
		assert_eq!(names(&s), ["/srv/item10"]);
		s.focus(first);
		assert_eq!(names(&s), ["/srv/item10"]);

		s.new_tab();
		let id = s.focus_id().expect("a pane");
		s.pane_mut(id).expect("the pane").dir.path = PathBuf::from("/srv/item2");
		s.new_tab();
		let id = s.focus_id().expect("a pane");
		let dir = &mut s.pane_mut(id).expect("the pane").dir;
		(dir.host, dir.path) = (Some(String::from("devbox")), PathBuf::from("/srv/item2"));
		assert_eq!(
			names(&s),
			["/srv/item2", "/srv/item10", "devbox:/srv/item2"],
			"by number, and another machine's directory apart"
		);
	}

	/// A known code host shows by its mark and any other by its address; the
	/// tabs of one repository share a group whatever their checkout.
	#[test]
	fn repositories_are_named_by_owner_and_host() {
		let named = |remote| {
			let (icon, name) = repository(remote);
			(icon.name(), name.to_owned())
		};
		assert_eq!(named("github.com/ryanskidmore/tern"), ("github", "ryanskidmore/tern".into()));
		assert_eq!(named("gitlab.com/group/sub/app"), ("gitlab", "group/sub/app".into()));
		assert_eq!(
			named("gitlab.example.com/team/app"),
			("branch", "gitlab.example.com/team/app".into())
		);

		let tmp = tempfile::tempdir().expect("tmp");
		let mut s = session(TabGrouping::Remote);
		for (i, (dir, url)) in [
			("a", "git@github.com:Me/App.git"),
			("b", "https://token@github.com/me/app"),
			("c", "ssh://git@git.example.com:2222/team/lib.git"),
			("d", ""),
		]
		.into_iter()
		.enumerate()
		{
			let git = tmp.path().join(dir).join(".git");
			for sub in ["objects", "refs"] {
				std::fs::create_dir_all(git.join(sub)).expect("dir");
			}
			std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
			let config = if url.is_empty() {
				String::new()
			} else {
				format!("[remote \"origin\"]\n\turl = {url}\n")
			};
			std::fs::write(git.join("config"), config).expect("config");
			if i > 0 {
				s.new_tab();
			}
			let id = s.focus_id().expect("a pane");
			s.pane_mut(id).expect("the pane").dir.path = tmp.path().join(dir);
		}
		let settle = |s: &mut Session| {
			s.watch_remotes();
			for _ in 0..500 {
				if s.poll_remotes() {
					return;
				}
				std::thread::sleep(std::time::Duration::from_millis(2));
			}
			panic!("the remotes were never read");
		};
		assert_eq!(listed(&s), [(String::from("No remote"), 4)], "none read yet");
		settle(&mut s);
		let want = |groups: &[(&str, usize)]| {
			groups
				.iter()
				.map(|&(name, n)| (name.to_owned(), n))
				.collect::<Vec<_>>()
		};
		assert_eq!(
			listed(&s),
			want(&[("git.example.com/team/lib", 1), ("me/app", 2), ("No remote", 1)])
		);

		// `git remote add` in the last tab.
		let id = s.focus_id().expect("a pane");
		let dir = tmp.path().join("d");
		std::fs::write(dir.join(".git/config"), "[remote \"x\"]\n\turl = github.com:me/app\n")
			.expect("config");
		Session::refresh_remotes(&mut s.side_groups, id, &dir);
		settle(&mut s);
		assert_eq!(listed(&s), want(&[("git.example.com/team/lib", 1), ("me/app", 3)]));

		// `git remote set-url` at a checkout's root moves the tab in a
		// directory below it too.
		s.new_tab();
		let below = s.focus_id().expect("a pane");
		std::fs::create_dir(dir.join("src")).expect("dir");
		s.pane_mut(below).expect("the pane").dir.path = dir.join("src");
		settle(&mut s);
		assert_eq!(listed(&s), want(&[("git.example.com/team/lib", 1), ("me/app", 4)]));
		std::fs::write(dir.join(".git/config"), "[remote \"x\"]\n\turl = github.com:me/new\n")
			.expect("config");
		Session::refresh_remotes(&mut s.side_groups, id, &dir);
		settle(&mut s);
		assert_eq!(
			listed(&s),
			want(&[("git.example.com/team/lib", 1), ("me/app", 2), ("me/new", 2)])
		);
	}

	#[test]
	fn folds_are_kept_per_grouping() {
		let mut s = session(TabGrouping::Status);
		let statuses = keys(&s);
		s.fold_groups(&statuses, true);
		assert_eq!(s.settings.tab_statuses_folded, ["none"]);
		s.settings.tab_grouping = TabGrouping::Directory;
		let dirs = keys(&s);
		assert!(!s.group_folded(&dirs[0]));
		s.fold_groups(&dirs, true);
		s.settings.tab_grouping = TabGrouping::Status;
		assert!(s.group_folded(&statuses[0]));
		s.fold_groups(&statuses, false);
		assert!(s.settings.tab_statuses_folded.is_empty());
		assert!(s.group_folded(&dirs[0]));
	}
}
