//! Git blame engine: porcelain parsing, relative-time formatting, and
//! `(repo, path, HEAD)` caching for instant file switching.

#[cfg(native)]
use std::{
	collections::VecDeque,
	path::{Path, PathBuf},
	sync::{Arc, LazyLock},
};

#[cfg(native)]
use parking_lot::Mutex;
use stencil_hash::HashMap;

#[cfg(native)]
use crate::{GitConfig, GitError, Repo};

/// The 40-zero SHA git blame emits for uncommitted working-tree lines.
pub const UNCOMMITTED_SHA: &str = "0000000000000000000000000000000000000000";

/// Blame metadata for a single line of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameLine {
	/// Full 40-character commit SHA (all zeroes when [`Self::uncommitted`]).
	pub sha:         String,
	/// Author display name (`author`).
	pub author:      String,
	/// Author email without surrounding `<` / `>` (`author-mail`).
	pub author_mail: String,
	/// Author timestamp in Unix seconds (`author-time`).
	pub author_time: i64,
	/// First line of the commit message (`summary`).
	pub summary:     String,
	/// 1-based line number in the original commit.
	pub orig_line:   u32,
	/// 1-based line number in the final file.
	pub final_line:  u32,
	/// Whether this line has not yet been committed (`00000000…`).
	pub uncommitted: bool,
}

impl BlameLine {
	/// Short 7-character commit hash (empty for uncommitted lines).
	#[must_use]
	pub fn short_sha(&self) -> &str {
		if self.uncommitted {
			""
		} else {
			let end = self.sha.len().min(7);
			&self.sha[..end]
		}
	}
}

/// Parsed blame result for an entire file, indexed by 0-based line number.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlameFile {
	/// One entry per line of the file, ordered by [`BlameLine::final_line`].
	pub lines: Vec<BlameLine>,
}

impl BlameFile {
	/// Blame entry for 0-based `line`.
	#[must_use]
	pub fn line(&self, line: usize) -> Option<&BlameLine> {
		self.lines.get(line)
	}
}

/// Returns true if `sha` is git's all-zeroes uncommitted sentinel.
#[must_use]
pub fn is_uncommitted_sha(sha: &str) -> bool {
	!sha.is_empty() && sha.bytes().all(|b| b == b'0')
}

/// Cached per-commit metadata encountered during porcelain parsing.
#[derive(Clone, Debug, Default)]
struct CommitMeta {
	author:      String,
	author_mail: String,
	author_time: i64,
	summary:     String,
}

/// Parses the stdout of `git blame --porcelain` into a [`BlameFile`].
///
/// Porcelain format emits commit header fields (`author`, `author-mail`,
/// `author-time`, `summary`, …) only on the first appearance of each SHA and
/// omits them on subsequent lines attributed to the same commit. Each line
/// record ends with a tab-prefixed source content line (`\t…`).
#[must_use]
pub fn parse_porcelain(output: &str) -> BlameFile {
	let mut commits: HashMap<String, CommitMeta> = HashMap::default();
	let mut lines = Vec::new();

	let mut current_sha: Option<String> = None;
	let mut orig_line: u32 = 0;
	let mut final_line: u32 = 0;
	let mut meta = CommitMeta::default();
	let mut has_meta = false;

	for raw in output.lines() {
		// Content line (`\t<source>`) terminates the current entry.
		if raw.starts_with('\t') {
			if let Some(sha) = current_sha.take() {
				let entry_meta = if has_meta {
					let m = std::mem::take(&mut meta);
					commits.insert(sha.clone(), m.clone());
					m
				} else {
					commits.get(&sha).cloned().unwrap_or_default()
				};
				let uncommitted = is_uncommitted_sha(&sha);
				lines.push(BlameLine {
					sha,
					author: entry_meta.author,
					author_mail: entry_meta.author_mail,
					author_time: entry_meta.author_time,
					summary: entry_meta.summary,
					orig_line,
					final_line,
					uncommitted,
				});
			}
			has_meta = false;
			continue;
		}

		if current_sha.is_none() {
			// Header line: `<40-hex-sha> <orig_line> <final_line> [<num_lines>]`
			if let Some((sha, orig, fin)) = parse_header_line(raw) {
				current_sha = Some(sha.to_owned());
				orig_line = orig;
				final_line = fin;
				meta = CommitMeta::default();
				has_meta = false;
			}
			continue;
		}

		// Metadata lines for the current commit.
		if let Some(val) = raw.strip_prefix("author ") {
			val.clone_into(&mut meta.author);
			has_meta = true;
		} else if let Some(val) = raw.strip_prefix("author-mail ") {
			strip_angle_brackets(val).clone_into(&mut meta.author_mail);
			has_meta = true;
		} else if let Some(val) = raw.strip_prefix("author-time ") {
			if let Ok(ts) = val.trim().parse::<i64>() {
				meta.author_time = ts;
				has_meta = true;
			}
		} else if let Some(val) = raw.strip_prefix("summary ") {
			val.clone_into(&mut meta.summary);
			has_meta = true;
		}
	}

	// Ensure lines are ordered by 1-based `final_line` even if porcelain
	// emitted hunks out of order.
	if lines.windows(2).any(|w| w[0].final_line > w[1].final_line) {
		lines.sort_by_key(|l| l.final_line);
	}

	BlameFile { lines }
}

/// Parses `<sha> <orig_line> <final_line> [<num_lines>]`.
fn parse_header_line(line: &str) -> Option<(&str, u32, u32)> {
	let mut parts = line.split_ascii_whitespace();
	let sha = parts.next()?;
	if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
		return None;
	}
	let orig: u32 = parts.next()?.parse().ok()?;
	let fin: u32 = parts.next()?.parse().ok()?;
	Some((sha, orig, fin))
}

/// Strips optional surrounding `<` and `>` from an email field.
fn strip_angle_brackets(s: &str) -> &str {
	let s = s.trim();
	s.strip_prefix('<')
		.and_then(|rest| rest.strip_suffix('>'))
		.unwrap_or(s)
}

/// Formats `author_time` relative to `now_secs` as human-readable text
/// (e.g. `"just now"`, `"5 mins ago"`, `"3 days ago"`, `"2 months ago"`).
#[must_use]
pub fn format_relative_time(author_time: i64, now_secs: i64) -> String {
	let delta = now_secs.saturating_sub(author_time);
	if delta < 60 {
		return String::from("just now");
	}
	let mins = delta / 60;
	if mins < 60 {
		return if mins == 1 {
			String::from("1 min ago")
		} else {
			format!("{mins} mins ago")
		};
	}
	let hours = delta / 3_600;
	if hours < 24 {
		return if hours == 1 {
			String::from("1 hour ago")
		} else {
			format!("{hours} hours ago")
		};
	}
	let days = delta / 86_400;
	if days < 30 {
		return if days == 1 {
			String::from("1 day ago")
		} else {
			format!("{days} days ago")
		};
	}
	let months = days / 30;
	if months < 12 {
		return if months == 1 {
			String::from("1 month ago")
		} else {
			format!("{months} months ago")
		};
	}
	let years = days / 365;
	if years <= 1 {
		String::from("1 year ago")
	} else {
		format!("{years} years ago")
	}
}

/// Compact relative time for the gutter blame lane (e.g. `"now"`, `"5m"`,
/// `"3d"`, `"2mo"`, `"1y"`).
#[must_use]
pub fn format_relative_short(author_time: i64, now_secs: i64) -> String {
	let delta = now_secs.saturating_sub(author_time);
	if delta < 60 {
		return String::from("now");
	}
	let mins = delta / 60;
	if mins < 60 {
		return format!("{mins}m");
	}
	let hours = delta / 3_600;
	if hours < 24 {
		return format!("{hours}h");
	}
	let days = delta / 86_400;
	if days < 30 {
		return format!("{days}d");
	}
	let months = days / 30;
	if months < 12 {
		return format!("{months}mo");
	}
	let years = (days / 365).max(1);
	format!("{years}y")
}

#[cfg(native)]
impl Repo {
	/// Runs `git blame --porcelain -- <rel_path>` and parses the result.
	pub fn blame(&self, rel_path: &str) -> Result<BlameFile, GitError> {
		let _span = tracing::debug_span!("git_blame", path = rel_path).entered();
		let out = self.git(&["blame", "--porcelain", "--", rel_path])?;
		Ok(parse_porcelain(&out))
	}

	/// Returns the current `HEAD` commit SHA, or `"UNBORN"` on an unborn branch.
	pub fn head_oid(&self) -> String {
		self
			.git(&["rev-parse", "--verify", "HEAD"])
			.map_or_else(|_| String::from("UNBORN"), |s| s.trim().to_owned())
	}
}

/// Maximum number of `(repo, path, HEAD)` blame files held in memory.
#[cfg(native)]
const CACHE_CAP: usize = 128;

/// Cache key: `(worktree root, repo-relative path, HEAD SHA)`.
#[cfg(native)]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlameCacheKey {
	/// Worktree root directory.
	pub repo: PathBuf,
	/// Path relative to `repo`.
	pub path: String,
	/// `HEAD` OID when blamed.
	pub head: String,
}

/// Bounded FIFO/LRU cache of parsed [`BlameFile`]s keyed by `(repo, path,
/// HEAD)`.
#[cfg(native)]
pub struct BlameCache {
	inner: Mutex<BlameCacheInner>,
}

#[cfg(native)]
struct BlameCacheInner {
	entries: HashMap<BlameCacheKey, Arc<BlameFile>>,
	order:   VecDeque<BlameCacheKey>,
	cap:     usize,
}

#[cfg(native)]
impl BlameCache {
	/// Creates a cache holding at most `cap` blame files.
	#[must_use]
	pub fn new(cap: usize) -> Self {
		Self {
			inner: Mutex::new(BlameCacheInner {
				entries: HashMap::default(),
				order:   VecDeque::new(),
				cap:     cap.max(1),
			}),
		}
	}

	/// Looks up a cached blame file.
	#[must_use]
	pub fn get(&self, key: &BlameCacheKey) -> Option<Arc<BlameFile>> {
		self.inner.lock().entries.get(key).cloned()
	}

	/// Inserts `blame` under `key`, evicting the oldest entry if full.
	pub fn insert(&self, key: BlameCacheKey, blame: Arc<BlameFile>) {
		let mut inner = self.inner.lock();
		if let Some(existing) = inner.entries.get_mut(&key) {
			*existing = blame;
			return;
		}
		while inner.entries.len() >= inner.cap {
			let Some(oldest) = inner.order.pop_front() else {
				break;
			};
			inner.entries.remove(&oldest);
		}
		inner.order.push_back(key.clone());
		inner.entries.insert(key, blame);
	}

	/// Removes all cached blame entries for `repo_root` and `rel_path` (e.g.
	/// after saving edits to the file).
	pub fn invalidate_file(&self, repo_root: &Path, rel_path: &str) {
		let mut inner = self.inner.lock();
		inner
			.entries
			.retain(|k, _| !(k.repo == repo_root && k.path == rel_path));
		inner
			.order
			.retain(|k| !(k.repo == repo_root && k.path == rel_path));
	}

	/// Removes all cached blame entries for `repo_root`.
	pub fn invalidate_repo(&self, repo_root: &Path) {
		let mut inner = self.inner.lock();
		inner.entries.retain(|k, _| k.repo != repo_root);
		inner.order.retain(|k| k.repo != repo_root);
	}

	/// Returns the cached blame for `(repo, rel_path, head)` or runs
	/// `git blame --porcelain` and caches the result.
	pub fn get_or_load(
		&self,
		repo: &Repo,
		rel_path: &str,
		head: &str,
	) -> Result<Arc<BlameFile>, GitError> {
		let key = BlameCacheKey {
			repo: repo.root.clone(),
			path: rel_path.to_owned(),
			head: head.to_owned(),
		};
		if let Some(cached) = self.get(&key) {
			return Ok(cached);
		}
		let parsed = Arc::new(repo.blame(rel_path)?);
		self.insert(key, Arc::clone(&parsed));
		Ok(parsed)
	}
}

/// Process-wide blame cache shared across file views.
#[cfg(native)]
pub fn shared_cache() -> &'static BlameCache {
	static CACHE: LazyLock<BlameCache> = LazyLock::new(|| BlameCache::new(CACHE_CAP));
	&CACHE
}

/// Blames `rel_path` in `repo`, returning a cached result for the current
/// `HEAD` when available.
#[cfg(native)]
pub fn cached_blame(repo: &Repo, rel_path: &str) -> Result<Arc<BlameFile>, GitError> {
	let head = repo.head_oid();
	shared_cache().get_or_load(repo, rel_path, &head)
}

/// Discovers the repository containing `abs_path` and runs cached blame on it,
/// returning `(repo_root, rel_path, blame)`.
#[cfg(native)]
pub fn blame_path(
	abs_path: &Path,
	config: GitConfig,
) -> Result<(PathBuf, String, Arc<BlameFile>), GitError> {
	let dir = abs_path.parent().unwrap_or(abs_path);
	let repo = Repo::open(dir, config)?;
	let canonical_root = std::fs::canonicalize(&repo.root).unwrap_or_else(|_| repo.root.clone());
	let canonical_file = std::fs::canonicalize(abs_path).unwrap_or_else(|_| abs_path.to_path_buf());
	let rel = canonical_file
		.strip_prefix(&canonical_root)
		.or_else(|_| abs_path.strip_prefix(&repo.root))
		.map_err(|_| {
			GitError::Invalid(format!("path {} is outside repository", abs_path.display()))
		})?;
	let rel_str = rel.to_string_lossy().replace('\\', "/");
	let blame = cached_blame(&repo, &rel_str)?;
	Ok((repo.root, rel_str, blame))
}

#[cfg(test)]
mod tests {
	use super::*;

	const SAMPLE_PORCELAIN: &str = "\
1111111111111111111111111111111111111111 1 1 2
author Can
author-mail <can@stencil.so>
author-time 1700000000
author-tz +0000
committer Can
committer-mail <can@stencil.so>
committer-time 1700000000
committer-tz +0000
summary Fix frame pacing: avoid extra layout
filename src/main.rs
\tfn main() {
1111111111111111111111111111111111111111 2 2
\t    println!(\"hello\");
0000000000000000000000000000000000000000 3 3 1
author Not Committed Yet
author-mail <not.committed.yet>
author-time 1700259200
author-tz +0000
committer Not Committed Yet
committer-mail <not.committed.yet>
committer-time 1700259200
committer-tz +0000
summary Version of src/main.rs from the working tree
previous 1111111111111111111111111111111111111111 src/main.rs
filename src/main.rs
\t    let x = 42;
2222222222222222222222222222222222222222 10 4 1
author Ada Lovelace
author-mail <ada@example.com>
author-time 1699000000
author-tz -0500
committer Ada Lovelace
committer-mail <ada@example.com>
committer-time 1699000000
committer-tz -0500
summary Initial engine
filename src/main.rs
\t}
";

	#[test]
	fn parses_porcelain_with_repeated_commits_and_uncommitted() {
		let file = parse_porcelain(SAMPLE_PORCELAIN);
		assert_eq!(file.lines.len(), 4);

		let l0 = &file.lines[0];
		assert_eq!(l0.sha, "1111111111111111111111111111111111111111");
		assert_eq!(l0.short_sha(), "1111111");
		assert_eq!(l0.author, "Can");
		assert_eq!(l0.author_mail, "can@stencil.so");
		assert_eq!(l0.author_time, 1_700_000_000);
		assert_eq!(l0.summary, "Fix frame pacing: avoid extra layout");
		assert_eq!(l0.orig_line, 1);
		assert_eq!(l0.final_line, 1);
		assert!(!l0.uncommitted);

		// Second line repeats commit 1111... without repeating headers.
		let l1 = &file.lines[1];
		assert_eq!(l1.sha, l0.sha);
		assert_eq!(l1.author, "Can");
		assert_eq!(l1.author_mail, "can@stencil.so");
		assert_eq!(l1.author_time, 1_700_000_000);
		assert_eq!(l1.summary, "Fix frame pacing: avoid extra layout");
		assert_eq!(l1.orig_line, 2);
		assert_eq!(l1.final_line, 2);
		assert!(!l1.uncommitted);

		// Third line is uncommitted.
		let l2 = &file.lines[2];
		assert!(l2.uncommitted);
		assert_eq!(l2.short_sha(), "");
		assert_eq!(l2.final_line, 3);

		// Fourth line is a distinct commit with different orig_line vs
		// final_line.
		let l3 = &file.lines[3];
		assert_eq!(l3.author, "Ada Lovelace");
		assert_eq!(l3.author_mail, "ada@example.com");
		assert_eq!(l3.orig_line, 10);
		assert_eq!(l3.final_line, 4);
		assert!(!l3.uncommitted);
	}

	#[test]
	fn parses_empty_output() {
		let file = parse_porcelain("");
		assert!(file.lines.is_empty());
	}

	#[test]
	fn relative_time_formatting() {
		let now = 1_700_000_000;
		assert_eq!(format_relative_time(now, now), "just now");
		assert_eq!(format_relative_time(now + 100, now), "just now");
		assert_eq!(format_relative_time(now - 60, now), "1 min ago");
		assert_eq!(format_relative_time(now - 300, now), "5 mins ago");
		assert_eq!(format_relative_time(now - 3_600, now), "1 hour ago");
		assert_eq!(format_relative_time(now - 7_200, now), "2 hours ago");
		assert_eq!(format_relative_time(now - 86_400, now), "1 day ago");
		assert_eq!(format_relative_time(now - 3 * 86_400, now), "3 days ago");
		assert_eq!(format_relative_time(now - 35 * 86_400, now), "1 month ago");
		assert_eq!(format_relative_time(now - 65 * 86_400, now), "2 months ago");
		assert_eq!(format_relative_time(now - 400 * 86_400, now), "1 year ago");
		assert_eq!(format_relative_time(now - 800 * 86_400, now), "2 years ago");

		assert_eq!(format_relative_short(now - 10, now), "now");
		assert_eq!(format_relative_short(now - 300, now), "5m");
		assert_eq!(format_relative_short(now - 7_200, now), "2h");
		assert_eq!(format_relative_short(now - 3 * 86_400, now), "3d");
		assert_eq!(format_relative_short(now - 65 * 86_400, now), "2mo");
		assert_eq!(format_relative_short(now - 800 * 86_400, now), "2y");
	}

	#[cfg(native)]
	#[test]
	fn cache_keys_by_repo_path_and_head_and_evicts() {
		let cache = BlameCache::new(2);
		let k1 = BlameCacheKey {
			repo: PathBuf::from("/repo"),
			path: String::from("a.rs"),
			head: String::from("aaa"),
		};
		let k2 = BlameCacheKey {
			repo: PathBuf::from("/repo"),
			path: String::from("a.rs"),
			head: String::from("bbb"),
		};
		let k3 = BlameCacheKey {
			repo: PathBuf::from("/repo"),
			path: String::from("b.rs"),
			head: String::from("bbb"),
		};
		let b1 = Arc::new(parse_porcelain(SAMPLE_PORCELAIN));
		let b2 = Arc::new(BlameFile::default());
		cache.insert(k1.clone(), Arc::clone(&b1));
		cache.insert(k2.clone(), Arc::clone(&b2));
		assert_eq!(cache.get(&k1).map(|b| b.lines.len()), Some(4));
		assert_eq!(cache.get(&k2).map(|b| b.lines.len()), Some(0));

		// Inserting a 3rd entry evicts the oldest (k1).
		cache.insert(k3.clone(), Arc::clone(&b1));
		assert!(cache.get(&k1).is_none());
		assert!(cache.get(&k2).is_some());
		assert!(cache.get(&k3).is_some());

		cache.invalidate_file(Path::new("/repo"), "b.rs");
		assert!(cache.get(&k3).is_none());
		assert!(cache.get(&k2).is_some());

		cache.invalidate_repo(Path::new("/repo"));
		assert!(cache.get(&k2).is_none());
	}
}
