//! The code host behind a repository: which repository a remote names
//! ([`remote_key`], [`github_repo`]), and the GitHub token API calls
//! authenticate with.

/// `(owner, repo)` of a github.com remote URL: `https://github.com/o/r.git`,
/// `ssh://git@github.com/o/r`, scp-style `git@github.com:o/r.git`; `None`
/// for other hosts or malformed paths.
pub fn github_repo(url: &str) -> Option<(String, String)> {
	let url = url.trim();
	let (authority, path) = match url.split_once("://") {
		Some((_, rest)) => rest.split_once('/')?,
		None => url.split_once(':')?,
	};
	let host = authority
		.rsplit_once('@')
		.map_or(authority, |(_, host)| host);
	let host = host.split_once(':').map_or(host, |(host, _)| host);
	if !["github.com", "www.github.com", "ssh.github.com"]
		.iter()
		.any(|known| host.eq_ignore_ascii_case(known))
	{
		return None;
	}
	let path = path.trim_matches('/');
	let path = path.strip_suffix(".git").unwrap_or(path);
	let (owner, repo) = path.split_once('/')?;
	let valid = |part: &str| !part.is_empty() && !part.contains(['/', '?', '#', ' ']);
	(valid(owner) && valid(repo)).then(|| (owner.to_owned(), repo.to_owned()))
}

/// Each remote's name and fetch URL in git config text `config`, in order.
#[cfg(not(target_arch = "wasm32"))]
pub fn remotes(config: &str) -> Vec<(String, String)> {
	let mut out = Vec::new();
	let mut remote: Option<String> = None;
	for line in config.lines() {
		let line = line.trim();
		if let Some(section) = line.strip_prefix('[') {
			remote = section
				.strip_prefix("remote")
				.map(str::trim_start)
				.and_then(|s| s.strip_prefix('"'))
				.and_then(|s| s.split_once('"'))
				.map(|(name, _)| name.to_owned());
			continue;
		}
		let Some(name) = &remote else {
			continue;
		};
		if let Some((key, value)) = line.split_once('=')
			&& key.trim().eq_ignore_ascii_case("url")
		{
			out.push((name.clone(), value.trim().to_owned()));
		}
	}
	out
}

/// `host/path` of a network git remote, the same for every way of writing it.
///
/// Credentials, scheme, port and `.git` are dropped, the host is in lowercase
/// (a github.com path too, which ignores case). `None` for local paths and
/// `file://` remotes, which name no repository elsewhere.
///
/// A host's other name is another key, as `ssh.github.com` for GitHub:
/// Tern's cloud keys stored environments by it, so a key never changes.
/// [`remote_at`] names those alike.
#[cfg(not(target_arch = "wasm32"))]
pub fn remote_key(remote: &str) -> Option<String> {
	if remote.is_empty() || remote.chars().any(char::is_whitespace) {
		return None;
	}
	if remote.contains("://") {
		let url = url::Url::parse(remote).ok()?;
		if url.scheme() == "file" {
			return None;
		}
		return host_path(url.host_str()?, url.path());
	}
	// Git's scp spelling: [user@]host:path. Slashes in the host are local
	// paths.
	let (authority, path) = remote.split_once(':')?;
	let host = authority.rsplit('@').next()?;
	if host.is_empty()
		|| authority.contains(['/', '\\'])
		|| (host.len() == 1 && host.bytes().all(|b| b.is_ascii_alphabetic()))
		|| host.contains(['?', '#'])
	{
		return None;
	}
	host_path(host, path)
}

#[cfg(not(target_arch = "wasm32"))]
fn host_path(host: &str, path: &str) -> Option<String> {
	let path = path.trim_matches('/');
	let path = path
		.strip_suffix(".git")
		.unwrap_or(path)
		.trim_end_matches('/');
	if path.is_empty() {
		return None;
	}
	let mut key = String::with_capacity(host.len() + 1 + path.len());
	key.extend(host.chars().flat_map(char::to_lowercase));
	key.push('/');
	if host.eq_ignore_ascii_case("github.com") {
		key.extend(path.chars().flat_map(char::to_lowercase));
	} else {
		key.push_str(path);
	}
	Some(key)
}

/// The [`remote_key`] of the checkout holding `dir`: its `origin`'s, else its
/// first remote's.
///
/// Every worktree and subdirectory of a repository answers the same, and so
/// do the addresses GitHub and GitLab give for SSH over the HTTPS port. Reads
/// the repository's git config and runs no git.
#[cfg(not(target_arch = "wasm32"))]
pub fn remote_at(dir: &std::path::Path) -> Option<String> {
	let info = stencil_vcs::git::discover_info(dir).ok()??;
	let config = std::fs::read_to_string(info.common_dir.join("config")).ok()?;
	let remotes = remotes(&config);
	let (_, url) = remotes
		.iter()
		.find(|(name, _)| name == "origin")
		.or_else(|| remotes.first())?;
	let key = remote_key(url)?;
	Some(match key.split_once('/') {
		Some(("ssh.github.com", path)) => format!("github.com/{}", path.to_lowercase()),
		Some(("altssh.gitlab.com", path)) => format!("gitlab.com/{path}"),
		_ => key,
	})
}

/// The GitHub token API calls send: `GITHUB_TOKEN` or `GH_TOKEN` when set,
/// else what `gh auth token` prints (desktop only; asked at most every few
/// minutes). Starts a process: call it off the UI thread.
pub fn github_token() -> Option<String> {
	["GITHUB_TOKEN", "GH_TOKEN"]
		.iter()
		.filter_map(|name| std::env::var(name).ok())
		.map(|token| token.trim().to_owned())
		.find(|token| !token.is_empty())
		.or_else(gh_token)
}

/// `gh auth token` for github.com, remembered for [`GH_TTL`] (signing in or
/// out shows within it).
#[cfg(desktop)]
fn gh_token() -> Option<String> {
	use std::time::Instant;

	use parking_lot::Mutex;

	/// The last answer and when it was asked.
	static LAST: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);
	let mut last = LAST.lock();
	if let Some((asked, token)) = &*last
		&& asked.elapsed() < GH_TTL
	{
		return token.clone();
	}
	let token = ask_gh();
	*last = Some((Instant::now(), token.clone()));
	token
}

/// Off desktop there is no `gh` to ask.
#[cfg(not(desktop))]
const fn gh_token() -> Option<String> {
	None
}

/// How long a `gh auth token` answer stands.
#[cfg(desktop)]
const GH_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// Runs `gh auth token --hostname github.com`; `None` when `gh` is missing,
/// signed out or fails.
#[cfg(desktop)]
fn ask_gh() -> Option<String> {
	use std::process::{Command, Stdio};

	const ARGS: [&str; 4] = ["auth", "token", "--hostname", "github.com"];
	let mut command = Command::new("gh");
	stencil_vcs::git::program::with_login_path(&mut command);
	stencil_os::console::windowless(&mut command)
		.args(ARGS)
		.env("GH_PROMPT_DISABLED", "1")
		.env("GH_NO_UPDATE_NOTIFIER", "1")
		.stdin(Stdio::null());
	match crate::run(command, "gh", &ARGS, None) {
		Ok(out) => {
			let token = String::from_utf8_lossy(&out).trim().to_owned();
			(!token.is_empty()).then_some(token)
		},
		Err(error) => {
			tracing::debug!(%error, "no token from gh");
			None
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An owned `(owner, repo)`.
	fn pair(owner: &str, repo: &str) -> (String, String) {
		(owner.to_owned(), repo.to_owned())
	}

	/// Clones over any address, linked worktrees and subdirectories of one
	/// repository name it alike, without the token its address holds.
	#[test]
	fn a_checkouts_remote_reads_the_same_for_every_clone_of_it() {
		let tmp = tempfile::tempdir().expect("tmp");
		let git = tmp.path().join("repo/.git");
		let sub = tmp.path().join("repo/src");
		for dir in [git.join("objects"), git.join("refs"), git.join("worktrees/fix"), sub.clone()] {
			std::fs::create_dir_all(dir).expect("dir");
		}
		std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
		let config = |text: &str| std::fs::write(git.join("config"), text).expect("config");
		let origin = |url: &str| {
			config(&format!(
				"[remote \"upstream\"]\n\turl = https://github.com/other/fork\n[remote \
				 \"origin\"]\n\turl = {url}\n"
			));
			remote_at(&sub)
		};
		for url in [
			"git@github.com:Stencil-HQ/Tern.git",
			"https://user:token@github.com/stencil-hq/tern",
			"ssh://git@github.com:22/stencil-hq/tern.git",
			"ssh://git@ssh.github.com:443/Stencil-HQ/tern.git",
		] {
			assert_eq!(origin(url).as_deref(), Some("github.com/stencil-hq/tern"), "{url}");
		}
		assert_eq!(
			origin("git@gitlab.com:group/sub/Repo.git").as_deref(),
			Some("gitlab.com/group/sub/Repo")
		);
		assert_eq!(origin("file:///srv/tern.git"), None, "a local origin names no host");

		let tree = tmp.path().join("fix");
		std::fs::create_dir_all(&tree).expect("worktree");
		let linked = git.join("worktrees/fix");
		std::fs::write(tree.join(".git"), format!("gitdir: {}\n", linked.display())).expect(".git");
		std::fs::write(linked.join("commondir"), "../..\n").expect("commondir");
		std::fs::write(linked.join("HEAD"), "ref: refs/heads/fix\n").expect("HEAD");
		config("[remote \"fork\"]\n\turl = git@git.example.com:team/tern.git\n");
		assert_eq!(remote_at(&tree).as_deref(), Some("git.example.com/team/tern"));
		assert_eq!(remote_at(&tree), remote_at(&sub));
		config("[core]\n\tbare = false\n");
		assert_eq!(remote_at(&sub), None, "no remotes");
		assert_eq!(remote_at(tmp.path()), None, "no checkout");
	}

	#[test]
	fn github_repo_parses_https_ssh_and_scp_remotes() {
		assert_eq!(
			github_repo("https://github.com/rust-lang/rust.git"),
			Some(pair("rust-lang", "rust"))
		);
		assert_eq!(github_repo("https://user:tok@github.com/o/r/"), Some(pair("o", "r")));
		assert_eq!(github_repo("git@github.com:o/r.git"), Some(pair("o", "r")));
		assert_eq!(github_repo("ssh://git@github.com/o/r"), Some(pair("o", "r")));
		assert_eq!(github_repo("ssh://git@ssh.github.com:443/o/r.git"), Some(pair("o", "r")));
		assert_eq!(github_repo(" GitHub.com:o/r "), Some(pair("o", "r")));
		assert_eq!(github_repo("https://gitlab.com/o/r.git"), None);
		assert_eq!(github_repo("git@bitbucket.org:o/r.git"), None);
		assert_eq!(github_repo("https://github.com/o"), None);
		assert_eq!(github_repo("https://github.com/o/r/tree/main"), None);
		assert_eq!(github_repo("/local/path/repo"), None);
	}
}
