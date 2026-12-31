//! Environment and remote URL diagnostics.
//!
//! Pure, UI-free helpers that detect cross-filesystem WSL/Windows paths (which
//! suffer severe `git status` and I/O slowdowns over the 9P bridge) and common
//! SSH remote URL pitfalls (missing or non-standard usernames, host-alias
//! migration hints).

use std::path::Path;

use stencil_i18n::tr;

/// A WSL ↔ Windows cross-filesystem repository performance warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrossFsWarning {
	/// Which direction the repository crosses the WSL/Windows boundary.
	pub direction: CrossFsDirection,
	/// Human-readable summary of the performance impact and recommended fix.
	pub detail:    String,
}

/// Direction of a WSL ↔ Windows cross-filesystem access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossFsDirection {
	/// Running inside WSL while opening a repository on a Windows drive
	/// (`/mnt/<drive>/…`).
	WslReadingWindows,
	/// Running on Windows while opening a repository inside a WSL distro
	/// (`\\wsl$\…` or `\\wsl.localhost\…`).
	WindowsReadingWsl,
}

/// Returns whether the current process is running inside Windows Subsystem for
/// Linux (checks `WSL_DISTRO_NAME` and `WSL_INTEROP`).
#[must_use]
pub fn is_wsl_env() -> bool {
	std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some()
}

/// Checks whether `path` crosses the WSL ↔ Windows filesystem boundary.
///
/// - When `is_wsl` is `true`, paths under `/mnt/<single-ascii-letter>/…` (or
///   exact `/mnt/<letter>`) traverse the 9P `DrvFs` bridge to Windows.
/// - On any host, UNC paths starting with `\\wsl$\`, `\\wsl.localhost\`,
///   `//wsl$/`, or `//wsl.localhost/` traverse the Windows → WSL P9 bridge.
#[must_use]
pub fn wsl_cross_fs_warning(path: &Path, is_wsl: bool) -> Option<CrossFsWarning> {
	let raw = path.to_string_lossy();
	let lower = raw.to_ascii_lowercase();
	if lower.starts_with(r"\\wsl$\")
		|| lower.starts_with(r"\\wsl.localhost\")
		|| lower.starts_with("//wsl$/")
		|| lower.starts_with("//wsl.localhost/")
	{
		return Some(CrossFsWarning {
			direction: CrossFsDirection::WindowsReadingWsl,
			detail:    tr!("diagnostics.wsl-from-windows").into_owned(),
		});
	}
	if is_wsl && is_wsl_windows_mount(&lower) {
		return Some(CrossFsWarning {
			direction: CrossFsDirection::WslReadingWindows,
			detail:    tr!("diagnostics.windows-from-wsl").into_owned(),
		});
	}
	None
}

/// Whether a lowercased path string points into a WSL Windows drive mount
/// (`/mnt/c`, `/mnt/c/…`).
fn is_wsl_windows_mount(lower: &str) -> bool {
	let Some(rest) = lower.strip_prefix("/mnt/") else {
		return false;
	};
	let mut bytes = rest.bytes();
	let Some(drive) = bytes.next() else {
		return false;
	};
	if !drive.is_ascii_alphabetic() {
		return false;
	}
	matches!(bytes.next(), None | Some(b'/'))
}

/// A hint about an SSH remote or clone URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshUrlHint {
	/// The parsed SSH host (or host alias from `~/.ssh/config`).
	pub host:    String,
	/// The parsed SSH user, if specified in the URL.
	pub user:    Option<String>,
	/// Actionable hint text for the Remote / Clone dialog.
	pub message: String,
}

/// Known hosted Git forges that require the `git` SSH user.
const GIT_USER_FORGES: &[&str] = &["github.com", "gitlab.com", "bitbucket.org", "codeberg.org"];

/// Inspects `url` and returns an SSH host/user hint when relevant:
///
/// - `ssh://host/path` without an explicit user warns that SSH defaults to the
///   local OS username (suggesting `ssh://git@host/…` for known forges).
/// - `user@github.com:…` (or other known forge) with a user other than `git`
///   warns that the forge expects `git@<host>`.
/// - Custom host aliases (`git@github-work:owner/repo.git` or non-FQDN hosts
///   without a dot) show a reminder that the alias resolves via
///   `~/.ssh/config`.
#[must_use]
pub fn ssh_url_hint(url: &str) -> Option<SshUrlHint> {
	let trimmed = url.trim();
	if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
		return None;
	}
	// Ignore other protocols and plain local paths.
	if (trimmed.contains("://") && !trimmed.starts_with("ssh://"))
		|| trimmed.starts_with('/')
		|| trimmed.starts_with("./")
		|| trimmed.starts_with("../")
		|| trimmed.starts_with("~/")
	{
		return None;
	}

	let (user, host) = if let Some(rest) = trimmed.strip_prefix("ssh://") {
		let authority = rest.split('/').next()?;
		let (user, host_port) = match authority.split_once('@') {
			Some((u, hp)) if !u.is_empty() => (Some(u), hp),
			Some((_, hp)) => (None, hp),
			None => (None, authority),
		};
		let host = strip_port(host_port);
		(user, host)
	} else if let Some((left, path)) = trimmed.split_once(':') {
		if left.contains('/') || path.is_empty() || left.len() == 1 {
			return None;
		}
		match left.split_once('@') {
			Some((u, h)) if !u.is_empty() && !h.is_empty() => (Some(u), h),
			Some((_, h)) if !h.is_empty() => (None, h),
			_ => return None,
		}
	} else {
		return None;
	};

	if host.is_empty() {
		return None;
	}
	let host_lower = host.to_ascii_lowercase();
	let is_known_forge = GIT_USER_FORGES.iter().any(|&f| host_lower == f);

	match (user, is_known_forge) {
		(None, true) => Some(SshUrlHint {
			host:    host.to_owned(),
			user:    None,
			message: tr!("diagnostics.ssh-forge-missing-user", host = host),
		}),
		(None, false) => Some(SshUrlHint {
			host:    host.to_owned(),
			user:    None,
			message: tr!("diagnostics.ssh-missing-user", host = host),
		}),
		(Some(u), true) if u != "git" => Some(SshUrlHint {
			host:    host.to_owned(),
			user:    Some(u.to_owned()),
			message: tr!("diagnostics.ssh-forge-wrong-user", user = u, host = host),
		}),
		(Some(u), false) if !host.contains('.') => Some(SshUrlHint {
			host:    host.to_owned(),
			user:    Some(u.to_owned()),
			message: tr!("diagnostics.ssh-config-alias", host = host),
		}),
		_ => None,
	}
}

/// Strips `:port` from an authority host string (preserving bracketed IPv6).
fn strip_port(host_port: &str) -> &str {
	if let Some(rest) = host_port.strip_prefix('[') {
		rest.split(']').next().unwrap_or(host_port)
	} else {
		host_port.split(':').next().unwrap_or(host_port)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn detects_wsl_windows_mounts_only_when_in_wsl() {
		let p = Path::new("/mnt/c/Users/dev/repo");
		assert_eq!(wsl_cross_fs_warning(p, false), None);
		let warn = wsl_cross_fs_warning(p, true).expect("warns in WSL");
		assert_eq!(warn.direction, CrossFsDirection::WslReadingWindows);

		assert!(wsl_cross_fs_warning(Path::new("/mnt/D/work"), true).is_some());
		assert!(wsl_cross_fs_warning(Path::new("/mnt/c"), true).is_some());
		assert_eq!(wsl_cross_fs_warning(Path::new("/mnt/wslg/repo"), true), None);
		assert_eq!(wsl_cross_fs_warning(Path::new("/home/dev/repo"), true), None);
	}

	#[test]
	fn detects_windows_unc_wsl_paths() {
		let w1 = wsl_cross_fs_warning(Path::new(r"\\wsl$\Ubuntu\home\dev\repo"), false)
			.expect("warns on \\\\wsl$");
		assert_eq!(w1.direction, CrossFsDirection::WindowsReadingWsl);
		let w2 = wsl_cross_fs_warning(Path::new(r"\\wsl.localhost\Debian\src"), false)
			.expect("warns on \\\\wsl.localhost");
		assert_eq!(w2.direction, CrossFsDirection::WindowsReadingWsl);
		let w3 = wsl_cross_fs_warning(Path::new("//wsl.localhost/Ubuntu/repo"), false)
			.expect("warns on forward-slash UNC");
		assert_eq!(w3.direction, CrossFsDirection::WindowsReadingWsl);
	}

	#[test]
	fn ssh_url_hints_cover_missing_user_wrong_user_and_aliases() {
		assert_eq!(ssh_url_hint("https://github.com/owner/repo.git"), None);
		assert_eq!(ssh_url_hint("git://git.kernel.org/pub/scm/git/git.git"), None);
		assert_eq!(ssh_url_hint("git@github.com:owner/repo.git"), None);
		assert_eq!(ssh_url_hint("ssh://git@github.com/owner/repo.git"), None);
		assert_eq!(ssh_url_hint("/srv/repos/app.git"), None);
		assert_eq!(ssh_url_hint("C:\\repos\\app"), None);

		let missing = ssh_url_hint("ssh://github.com/owner/repo.git").expect("missing user");
		assert_eq!(missing.host, "github.com");
		assert_eq!(missing.user, None);
		assert!(missing.message.contains("git@github.com"));

		let wrong = ssh_url_hint("alice@github.com:owner/repo.git").expect("wrong forge user");
		assert_eq!(wrong.user.as_deref(), Some("alice"));
		assert!(wrong.message.contains("git@github.com"));

		let alias = ssh_url_hint("git@github-work:owner/repo.git").expect("ssh alias");
		assert_eq!(alias.host, "github-work");
		assert!(alias.message.contains("~/.ssh/config"));

		let generic = ssh_url_hint("ssh://git.internal.corp:2222/team/app.git").expect("no user");
		assert_eq!(generic.host, "git.internal.corp");
		assert_eq!(generic.user, None);
	}
}
