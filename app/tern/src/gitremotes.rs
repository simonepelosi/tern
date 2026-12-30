//! Which repository each side tab's directory is a checkout of, for the
//! side tabs grouped by git remote ([`crate::session::grouping`]).
//!
//! One small file read a directory ([`stencil_git::forge::remote_at`]) and
//! no git process, unlike [`crate::gitinfo`], which runs `git status` and so
//! follows only the panes on screen. This machine's directories are read on
//! the utility pool, a remote host's by its daemon
//! ([`GitLink::remotes`]), which answers with normalized names, so
//! credentials in a remote's address never leave it.
//!
//! The list names the directories it shows ([`GitRemotes::watch`]); each is
//! read once, and again after a command finished there
//! ([`GitRemotes::refresh`]). What was read stays shown meanwhile.

use std::{
	path::{Path, PathBuf},
	sync::Arc,
};

use stencil_hash::HashMap;
use stencil_thread::Wake;

use crate::{
	daemon::client::GitLink,
	session::hosts::{self, HostId},
};

/// What was asked, and each directory's remote; `None` when nobody could say
/// (the link dropped).
type Answer = (HostId, Vec<PathBuf>, Option<Vec<Option<String>>>);

/// One directory's remote.
#[derive(Default)]
struct Known {
	remote: Option<Arc<str>>,
	/// It was read: `remote` says what was found.
	read:   bool,
	/// To read: not read yet, or a command finished there since.
	due:    bool,
	/// A read is out.
	asked:  bool,
}

/// The remotes of the directories the list shows, and their reads.
pub struct GitRemotes {
	known: HashMap<HostId, HashMap<PathBuf, Known>>,
	tx:    flume::Sender<Answer>,
	rx:    flume::Receiver<Answer>,
}

impl Default for GitRemotes {
	fn default() -> Self {
		let (tx, rx) = flume::unbounded();
		Self { known: HashMap::default(), tx, rx }
	}
}

impl GitRemotes {
	/// `dir`'s remote on `host` (`github.com/owner/repo`): `None` outside a
	/// checkout, without a network remote, or not read yet.
	pub fn get(&self, host: HostId, dir: &Path) -> Option<&Arc<str>> {
		self.known.get(&host)?.get(dir)?.remote.as_ref()
	}

	/// Whether `dir` on `host` was read, so [`Self::get`] can say.
	pub fn has_read(&self, host: HostId, dir: &Path) -> bool {
		self
			.known
			.get(&host)
			.and_then(|dirs| dirs.get(dir))
			.is_some_and(|known| known.read)
	}

	/// Whether no read is out.
	pub fn settled(&self) -> bool {
		!self
			.known
			.values()
			.flat_map(HashMap::values)
			.any(|known| known.asked)
	}

	/// Reads `dir` on `host` again, if the list shows it, and with it what
	/// else shows its remote: another directory or worktree of the same
	/// repository changes with it.
	pub fn refresh(&mut self, host: HostId, dir: &Path) {
		let Some(dirs) = self.known.get_mut(&host) else {
			return;
		};
		let Some(remote) = dirs.get(dir).map(|known| known.remote.clone()) else {
			return;
		};
		for known in dirs.values_mut().filter(|known| known.remote == remote) {
			known.due = true;
		}
	}

	/// Names every directory the list shows: those not read are, the others
	/// are forgotten. `link` is a remote host's; `wake` wakes the window for
	/// [`Self::poll`].
	pub fn watch<'a>(
		&mut self,
		dirs: Vec<(HostId, &Path)>,
		link: impl Fn(HostId) -> Option<&'a GitLink>,
		wake: &Wake,
	) {
		if dirs.is_empty() {
			self.known.clear();
			return;
		}
		self.known.retain(|host, known| {
			known.retain(|dir, _| dirs.iter().any(|(h, d)| h == host && d == dir));
			!known.is_empty()
		});
		for (host, dir) in dirs {
			let known = self.known.entry(host).or_default();
			if !known.contains_key(dir) {
				known.insert(dir.to_owned(), Known { due: true, ..Known::default() });
			}
		}
		for (&host, known) in &mut self.known {
			let link = link(host);
			if !hosts::on_this_machine(host) && !link.is_some_and(GitLink::names_remotes) {
				continue;
			}
			let ask: Vec<PathBuf> = known
				.iter_mut()
				.filter(|(_, known)| known.due && !known.asked)
				.map(|(dir, known)| {
					(known.due, known.asked) = (false, true);
					dir.clone()
				})
				.collect();
			if ask.is_empty() {
				continue;
			}
			let (tx, wake) = (self.tx.clone(), wake.clone());
			if let Some(link) = link.filter(|_| !hosts::on_this_machine(host)) {
				let asked = ask.clone();
				link.remotes(
					&ask,
					Box::new(move |found| {
						let _ = tx.send((host, asked, found));
						wake.wake();
					}),
				);
				continue;
			}
			#[cfg(native)]
			stencil_thread::pool(stencil_thread::Qos::Utility).spawn(move || {
				let found = ask
					.iter()
					.map(|dir| stencil_git::forge::remote_at(dir))
					.collect();
				let _ = tx.send((host, ask, Some(found)));
				wake.wake();
			});
		}
	}

	/// Takes the reads that ended; whether that calls for another look: what
	/// is known changed, or a directory is to be read again.
	pub fn poll(&mut self) -> bool {
		let mut changed = false;
		while let Ok((host, asked, found)) = self.rx.try_recv() {
			let Some(known) = self.known.get_mut(&host) else {
				continue;
			};
			// A host too busy to look answers short.
			let found = found.filter(|found| found.len() == asked.len());
			let lost = found.is_none();
			let mut found = found.unwrap_or_default().into_iter();
			for dir in asked {
				let remote = found.next().flatten();
				let Some(known) = known.get_mut(&dir) else {
					continue;
				};
				known.asked = false;
				if lost {
					// The next render asks again: one for this would ask a busy
					// host without end.
					known.due = true;
					continue;
				}
				changed |= known.due;
				if !known.read || known.remote.as_deref() != remote.as_deref() {
					(known.remote, known.read) = (remote.map(Arc::from), true);
					changed = true;
				}
			}
		}
		changed
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A read that said nothing (the host was too busy to look) or came from
	/// before a command finished there is due again, and what was known stays
	/// shown meanwhile. Only the latter wakes the window for it: a busy host
	/// would be asked without end.
	#[test]
	fn an_ask_that_said_nothing_new_enough_is_due_again() {
		let (host, dir) = (hosts::LOCAL + 1, PathBuf::from("/srv/x"));
		let mut remotes = GitRemotes::default();
		let answer = |remotes: &mut GitRemotes, refreshed: bool, found: &[&str]| {
			let known = remotes.known.entry(host).or_default();
			let known = known.entry(dir.clone()).or_default();
			(known.due, known.asked) = (false, true);
			if refreshed {
				remotes.refresh(host, &dir);
			}
			let found = found.iter().map(|&r| Some(r.to_owned())).collect();
			let sent = remotes.tx.send((host, vec![dir.clone()], Some(found)));
			sent.expect("the receiver lives");
			let look = remotes.poll();
			let known = &remotes.known[&host][&dir];
			assert!(!known.asked);
			(look, known.due, remotes.get(host, &dir).map(|r| r.to_string()))
		};
		let shown = Some(String::from("github.com/o/r"));
		assert_eq!(answer(&mut remotes, false, &["github.com/o/r"]), (true, false, shown.clone()));
		assert_eq!(answer(&mut remotes, false, &["github.com/o/r"]), (false, false, shown.clone()));
		assert_eq!(answer(&mut remotes, true, &["github.com/o/r"]), (true, true, shown.clone()));
		assert_eq!(answer(&mut remotes, false, &[]), (false, true, shown));
	}
}
