//! Tern's own index of an agent's sessions, for agents that can load a
//! session but can't list them (Gemini): `<state dir>/sessions/<agent>.json`
//! holds each session's id, title, folder and last use, newest first, at most
//! [`CAP`] of them. The chat records a session when it is created, titled or
//! prompted and forgets it when it is deleted; the sessions picker lists it.

use std::{
	fs, io,
	path::{Path, PathBuf},
};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stencil_acp::acp;

/// The most sessions an index keeps (the newest).
pub const CAP: usize = 500;

/// Why the index couldn't be written.
#[derive(Debug, thiserror::Error)]
pub enum Error {
	/// Creating the directory or writing or renaming the file failed.
	#[error("{}", stencil_i18n::tr!("sessions.writing", path = path.display().to_string(), error = source.to_string()))]
	Io {
		/// The file or directory.
		path:   PathBuf,
		/// What failed.
		source: io::Error,
	},
	/// The index didn't serialize.
	#[error("{}", stencil_i18n::tr!("sessions.encoding", error = _0.to_string()))]
	Json(#[from] serde_json::Error),
}

/// One indexed session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
	/// The session id.
	pub id:         String,
	/// Its title, once known.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub title:      Option<String>,
	/// The folder it runs in.
	pub cwd:        PathBuf,
	/// When it was last created, titled or prompted (RFC 3339).
	pub updated_at: String,
}

impl Record {
	/// When it was last used; the epoch when unreadable.
	fn at(&self) -> Timestamp {
		self.updated_at.parse().unwrap_or(Timestamp::UNIX_EPOCH)
	}
}

/// The file's shape.
#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
	/// Newest first.
	#[serde(default)]
	sessions: Vec<Record>,
}

/// One agent's session index. Each change re-reads the file and applies
/// itself under a per-agent lock file (`<agent>.lock`), so chats of the same
/// agent in other panes never overwrite each other's sessions.
#[derive(Debug)]
pub struct Index {
	/// The file.
	path:    PathBuf,
	/// Newest first, at most [`CAP`], as of the last read or change.
	records: Vec<Record>,
}

impl Index {
	/// The index of agent `agent` under `state_dir`, empty when the file is
	/// missing or unreadable.
	pub fn open(state_dir: &Path, agent: &str) -> Self {
		let path = agent_file(state_dir, "sessions", agent);
		let records = read(&path);
		Self { path, records }
	}

	/// Records session `id` in `cwd` as used `now`, newest first, with
	/// `title` when given (the one it had otherwise).
	pub fn touch(
		&mut self,
		id: &str,
		cwd: &Path,
		title: Option<&str>,
		now: Timestamp,
	) -> Result<(), Error> {
		self
			.change(|records| {
				let old = records
					.iter()
					.position(|r| r.id == id)
					.map(|at| records.remove(at));
				let title = title
					.map(str::to_owned)
					.or_else(|| old.and_then(|r| r.title));
				records.insert(0, Record {
					id: id.to_owned(),
					title,
					cwd: cwd.to_path_buf(),
					updated_at: now.to_string(),
				});
				true
			})
			.map(|_| ())
	}

	/// Forgets session `id`; whether it was indexed.
	pub fn remove(&mut self, id: &str) -> Result<bool, Error> {
		self.change(|records| {
			let before = records.len();
			records.retain(|r| r.id != id);
			records.len() != before
		})
	}

	/// Whether session `id` is indexed.
	pub fn holds(&self, id: &str) -> bool {
		self.records.iter().any(|r| r.id == id)
	}

	/// The indexed sessions, newest first: those in `cwd` when given, else
	/// all.
	pub fn sessions(&self, cwd: Option<&Path>) -> Vec<acp::SessionInfo> {
		self
			.records
			.iter()
			.filter(|r| cwd.is_none_or(|cwd| r.cwd == cwd))
			.map(|r| {
				acp::SessionInfo::new(acp::SessionId::new(r.id.as_str()), r.cwd.clone())
					.title(r.title.clone())
					.updated_at(r.updated_at.clone())
			})
			.collect()
	}

	/// Holding the lock, reads the file, applies `apply` to its records and,
	/// when it says they changed, writes them back (newest first, at most
	/// [`CAP`]): a temporary file beside it, then renamed over it. Returns
	/// what `apply` said.
	fn change(&mut self, apply: impl FnOnce(&mut Vec<Record>) -> bool) -> Result<bool, Error> {
		let io = |path: &Path| {
			let path = path.to_path_buf();
			move |source| Error::Io { path, source }
		};
		if let Some(dir) = self.path.parent() {
			fs::create_dir_all(dir).map_err(io(dir))?;
		}
		let lock_path = self.path.with_extension("lock");
		let lock = fs::OpenOptions::new()
			.create(true)
			.truncate(false)
			.write(true)
			.open(&lock_path)
			.map_err(io(&lock_path))?;
		lock.lock().map_err(io(&lock_path))?;
		let mut records = read(&self.path);
		let changed = apply(&mut records);
		order(&mut records);
		if changed {
			let bytes = serde_json::to_vec_pretty(&File { sessions: records.clone() })?;
			let mut tmp = self.path.clone().into_os_string();
			tmp.push(format!(".{}.tmp", std::process::id()));
			let tmp = PathBuf::from(tmp);
			fs::write(&tmp, bytes).map_err(io(&tmp))?;
			if let Err(source) = fs::rename(&tmp, &self.path) {
				let _ = fs::remove_file(&tmp);
				return Err(Error::Io { path: self.path.clone(), source });
			}
		}
		self.records = records;
		// The lock goes with `lock`.
		Ok(changed)
	}
}

/// The records in `path`, newest first, at most [`CAP`]; none when it is
/// missing or unreadable.
fn read(path: &Path) -> Vec<Record> {
	let mut records = match fs::read(path) {
		Ok(bytes) => match serde_json::from_slice::<File>(&bytes) {
			Ok(file) => file.sessions,
			Err(err) => {
				tracing::warn!(%err, path = %path.display(), "the session index didn't parse");
				Vec::new()
			},
		},
		Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
		Err(err) => {
			tracing::warn!(%err, path = %path.display(), "reading the session index failed");
			Vec::new()
		},
	};
	order(&mut records);
	records
}

/// Newest first (stable for equal times), at most [`CAP`].
fn order(records: &mut Vec<Record>) {
	records.sort_by_key(|r| std::cmp::Reverse(r.at()));
	records.truncate(CAP);
}

/// `<state_dir>/<folder>/<agent>.json`, the agent id kept to file-name-safe
/// characters.
pub fn agent_file(state_dir: &Path, folder: &str, agent: &str) -> PathBuf {
	let name: String = agent
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
				c
			} else {
				'_'
			}
		})
		.collect();
	state_dir.join(folder).join(format!("{name}.json"))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `secs` after the epoch.
	fn at(secs: i64) -> Timestamp {
		Timestamp::from_second(secs).expect("a timestamp")
	}

	#[test]
	fn touched_sessions_go_first_and_keep_their_title() {
		let dir = tempfile::tempdir().unwrap();
		let (here, there) = (Path::new("/work/app"), Path::new("/work/lib"));
		let mut index = Index::open(dir.path(), "gemini");
		assert!(index.sessions(None).is_empty());
		index.touch("s1", here, None, at(10)).unwrap();
		index
			.touch("s2", there, Some("Fix the build"), at(20))
			.unwrap();
		index.touch("s1", here, Some("Add tests"), at(30)).unwrap();
		index.touch("s2", there, None, at(40)).unwrap();
		let ids: Vec<String> = index
			.sessions(None)
			.into_iter()
			.map(|s| s.session_id.0.to_string())
			.collect();
		assert_eq!(ids, ["s2", "s1"]);
		let all = index.sessions(None);
		assert_eq!(all[0].title.as_deref(), Some("Fix the build"));
		assert_eq!(all[0].cwd, there);
		assert_eq!(all[0].updated_at.as_deref(), Some("1970-01-01T00:00:40Z"));
		let local = index.sessions(Some(here));
		assert_eq!(local.len(), 1);
		assert_eq!(local[0].title.as_deref(), Some("Add tests"));
		assert!(index.remove("s1").unwrap());
		assert!(!index.remove("s1").unwrap());
		assert!(index.sessions(Some(here)).is_empty());
	}

	#[test]
	fn the_index_survives_a_reopen_and_keeps_the_newest() {
		let dir = tempfile::tempdir().unwrap();
		let mut index = Index::open(dir.path(), "my agent");
		for n in 0..(CAP + 20) {
			let secs = i64::try_from(n).unwrap();
			index
				.touch(&format!("s{n}"), Path::new("/w"), None, at(secs))
				.unwrap();
		}
		let file = dir.path().join("sessions").join("my_agent.json");
		assert!(file.is_file());
		let tmp = fs::read_dir(file.parent().unwrap())
			.unwrap()
			.filter(|e| {
				e.as_ref()
					.unwrap()
					.file_name()
					.to_string_lossy()
					.ends_with(".tmp")
			})
			.count();
		assert_eq!(tmp, 0, "the temporary file is renamed away");
		let reopened = Index::open(dir.path(), "my agent");
		let sessions = reopened.sessions(None);
		assert_eq!(sessions.len(), CAP);
		assert_eq!(&*sessions[0].session_id.0, "s519");
		assert_eq!(&*sessions[CAP - 1].session_id.0, "s20");
	}

	#[test]
	fn an_unreadable_index_starts_empty() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("sessions").join("gemini.json");
		fs::create_dir_all(file.parent().unwrap()).unwrap();
		fs::write(&file, b"not json").unwrap();
		assert!(Index::open(dir.path(), "gemini").sessions(None).is_empty());
	}

	#[test]
	fn interleaved_handles_merge_instead_of_overwriting() {
		let dir = tempfile::tempdir().unwrap();
		let w = Path::new("/w");
		let mut a = Index::open(dir.path(), "gemini");
		let mut b = Index::open(dir.path(), "gemini");
		a.touch("s1", w, None, at(10)).unwrap();
		b.touch("s2", w, None, at(20)).unwrap();
		a.touch("s3", w, None, at(30)).unwrap();
		let ids = |index: &Index| -> Vec<String> {
			index
				.sessions(None)
				.into_iter()
				.map(|s| s.session_id.0.to_string())
				.collect()
		};
		assert_eq!(ids(&a), ["s3", "s2", "s1"]);
		assert_eq!(ids(&Index::open(dir.path(), "gemini")), ["s3", "s2", "s1"]);
		// `a` still holds s1; touching another session there doesn't bring
		// back the one `b` removed.
		assert!(b.remove("s1").unwrap());
		a.touch("s2", w, None, at(40)).unwrap();
		assert_eq!(ids(&a), ["s2", "s3"]);
		assert_eq!(ids(&Index::open(dir.path(), "gemini")), ["s2", "s3"]);
	}
}
