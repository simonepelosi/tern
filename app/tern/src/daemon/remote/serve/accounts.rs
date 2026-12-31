//! Whose accounts a login may act as and where their keys are: the served
//! user in user mode ([`UserKeys`]); in system mode the password database
//! and each user's own `authorized_keys`, as only they could have written it.

use std::path::PathBuf;
#[cfg(unix)]
use std::{
	ffi::CStr,
	fmt,
	fs::File,
	io::{self, Read as _},
	os::{fd::FromRawFd as _, unix::ffi::OsStrExt as _},
	path::Path,
};

use stencil_net::policy::{self, Policy, Privilege};
#[cfg(unix)]
use stencil_net::proof;
#[cfg(unix)]
use stencil_os::strict;
use stencil_os::user::Account;
use stencil_sshkey::AuthorizedKey;

use super::{Mode, Refusal, Server, connection::Authed};
#[cfg(unix)]
use crate::daemon::remote::access::{self, Pam};
use crate::daemon::remote::{access::Forward, user_keys::UserKeys};

/// The largest `authorized_keys` read (system mode).
#[cfg(unix)]
const MAX_AUTHORIZED_KEYS: u64 = 1 << 20;

impl Server {
	/// The policy in force for this connection.
	#[cfg_attr(
		windows,
		expect(clippy::unnecessary_wraps, reason = "only system mode reads a file, which may fail")
	)]
	pub(super) fn policy(&self) -> Result<Policy, String> {
		match &self.mode {
			Mode::User { policy, .. } => Ok(policy.clone()),
			#[cfg(unix)]
			Mode::System { access, .. } => access::load(access).map(|(policy, _)| policy),
		}
	}

	/// Whether this connection's login needs PAM, as system mode's policy
	/// file says (a user service logs nobody in).
	#[cfg(unix)]
	pub(super) fn pam(&self) -> Result<Pam, String> {
		match &self.mode {
			Mode::User { .. } => Ok(Pam::default()),
			Mode::System { access, .. } => access::load(access).map(|(_, switches)| switches.pam),
		}
	}

	/// Where the service connects for the login `authed`: nowhere when its
	/// key's `authorized_keys` entry forbids it, else as the policy says
	/// (system mode's file read afresh, as for the login; one that cannot be
	/// read forwards nothing).
	#[cfg_attr(
		not(unix),
		expect(clippy::missing_const_for_fn, reason = "only Unix reads the access policy")
	)]
	pub(super) fn forward(&self, authed: &Authed) -> Forward {
		if !authed.port_forwarding {
			return Forward::Off;
		}
		match &self.mode {
			Mode::User { forward, .. } => *forward,
			#[cfg(unix)]
			Mode::System { access, .. } => match access::load(access) {
				Ok((_, switches)) => switches.forward,
				Err(error) => {
					tracing::warn!(error = %error, "cannot read the access policy; forwarding nothing");
					Forward::Off
				},
			},
		}
	}

	/// Where the accounts a login may act as, and their keys, come from.
	pub(super) fn accounts(&self) -> Accounts<'_> {
		match &self.mode {
			Mode::User { account, keys, .. } => Accounts::Served { account, keys },
			#[cfg(unix)]
			Mode::System { .. } => Accounts::System,
		}
	}
}

/// Whose accounts and `authorized_keys` a login is checked against.
#[derive(Clone, Copy)]
pub(super) enum Accounts<'a> {
	/// User mode: only the served account, and the keys of its service.
	Served {
		/// The account.
		account: &'a Account,
		/// The keys.
		keys:    &'a UserKeys,
	},
	/// System mode: the password database, and each user's own
	/// `authorized_keys` (ignored, like sshd's `StrictModes`, when others
	/// could have written it; the very file checked is read).
	#[cfg(unix)]
	System,
}

impl Accounts<'_> {
	/// Who `principal` acts as when it names nobody: the served user in
	/// user mode, else the policy's default.
	#[cfg_attr(
		windows,
		expect(
			unused_variables,
			clippy::unnecessary_wraps,
			reason = "only system mode reads the policy here, and may find nobody"
		)
	)]
	pub(super) fn default_user(
		self,
		policy: &Policy,
		method: policy::Method,
		principal: &str,
	) -> Option<String> {
		match self {
			Self::Served { account, .. } => Some(account.name.clone()),
			#[cfg(unix)]
			Self::System => policy.default_user(method, principal).map(str::to_owned),
		}
	}

	/// The account the name `user` stands for (user mode: only the served
	/// one, by its name as spelled; on Windows, whose logon names are
	/// case-insensitive, in any case).
	pub(super) fn resolve(self, user: &str) -> Result<Account, Refusal> {
		match self {
			Self::Served { account, .. } if names(&account.name, user) => Ok(account.clone()),
			Self::Served { account, .. } => Err(Refusal::NotServed(account.name.clone())),
			#[cfg(unix)]
			Self::System => resolved(user, Account::lookup(user)),
		}
	}

	/// The account `principal`, verified by `method`, may act as if the
	/// policy lets it act as `user`.
	pub(super) fn admit(
		self,
		policy: &Policy,
		method: policy::Method,
		principal: &str,
		user: &str,
	) -> Result<Account, Refusal> {
		let account = self.resolve(user)?;
		admit_resolved(policy, method, principal, &account)?;
		Ok(account)
	}

	/// Where `account`'s `authorized_keys` is.
	#[cfg_attr(windows, expect(unused_variables, reason = "only system mode looks in the home"))]
	pub(super) fn authorized_path(self, account: &Account) -> PathBuf {
		match self {
			Self::Served { keys, .. } => keys.authorized.clone(),
			#[cfg(unix)]
			Self::System => account.home.join(".ssh/authorized_keys"),
		}
	}

	/// The entries whose keys may log in as `account` (`authorized_keys`',
	/// and in user mode the paired ones), or why the file does not count.
	#[cfg_attr(
		windows,
		expect(
			unused_variables,
			clippy::unnecessary_wraps,
			reason = "only system mode looks in the home, and may refuse what it finds"
		)
	)]
	pub(super) fn authorized_keys(self, account: &Account) -> Result<Vec<AuthorizedKey>, String> {
		match self {
			Self::Served { keys, .. } => Ok(keys.entries()),
			#[cfg(unix)]
			Self::System => owned_authorized_keys(&account.home, account.uid)
				.map(|text| proof::ssh::parse_authorized_keys(&text)),
		}
	}
}

/// Whether the name `user` names the account `name`: as spelled on Unix;
/// in any case on Windows, whose logon names are case-insensitive.
pub(super) fn names(name: &str, user: &str) -> bool {
	if cfg!(windows) {
		name
			.chars()
			.flat_map(char::to_lowercase)
			.eq(user.chars().flat_map(char::to_lowercase))
	} else {
		name == user
	}
}

/// The account `user` stands for, given what the password database
/// answered for it: none, or one under another spelling, admits nobody.
#[cfg(unix)]
pub(super) fn resolved(user: &str, account: Option<Account>) -> Result<Account, Refusal> {
	match account {
		None => Err(Refusal::NoAccount),
		Some(account) if account.name != user => Err(Refusal::Alias(account.name)),
		Some(account) => Ok(account),
	}
}

/// Whether the policy lets `principal` act as `account` (the resolved
/// account: its canonical name and uid, so a uid-0 alias is root to `*`).
pub(super) fn admit_resolved(
	policy: &Policy,
	method: policy::Method,
	principal: &str,
	account: &Account,
) -> Result<(), Refusal> {
	#[cfg(unix)]
	let privilege = Privilege::of(account.uid);
	// A Windows service serves its own account, never root.
	#[cfg(windows)]
	let privilege = Privilege::User;
	policy
		.allows(method, principal, &account.name, privilege)
		.ok_or(Refusal::NoRule)
}

/// Opens `name` (relative to `dir` when given) with `flags` and checks the
/// opened file: owned by `uid` or root, writable by nobody else (a group
/// of `uid`'s alone counts as nobody, as for Debian's sshd: see
/// [`stencil_os::strict`]).
#[cfg(unix)]
fn open_owned(
	dir: Option<&File>,
	name: &CStr,
	flags: libc::c_int,
	uid: libc::uid_t,
) -> io::Result<File> {
	use std::os::fd::AsRawFd as _;
	let flags = flags | libc::O_CLOEXEC;
	// SAFETY: a valid C string and, when given, a live directory fd.
	let fd = unsafe {
		match dir {
			Some(dir) => libc::openat(dir.as_raw_fd(), name.as_ptr(), flags),
			None => libc::open(name.as_ptr(), flags),
		}
	};
	if fd < 0 {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: a fresh descriptor this function owns.
	let file = unsafe { File::from_raw_fd(fd) };
	match strict::foreign_writers(&file.metadata()?, uid) {
		Some(why) => Err(io::Error::new(io::ErrorKind::PermissionDenied, why)),
		None => Ok(file),
	}
}

/// The text of `home/.ssh/authorized_keys` if only `uid` (or root) could
/// have written it, `.ssh` or `home`: each is checked as opened, and each
/// next one opened relative to the checked directory (no symlinks below
/// `home`), so nothing can be swapped in between the check and the read.
///
/// # Errors
/// Which of the three is missing or does not count, and why (for the log).
#[cfg(unix)]
pub(super) fn owned_authorized_keys(home: &Path, uid: libc::uid_t) -> Result<String, String> {
	let (ssh_path, file_path) = (home.join(".ssh"), home.join(".ssh/authorized_keys"));
	let at = |path: &Path, error: &dyn fmt::Display| format!("{}: {error}", path.display());
	let name = std::ffi::CString::new(home.as_os_str().as_bytes()).map_err(|e| at(home, &e))?;
	let dir =
		open_owned(None, &name, libc::O_RDONLY | libc::O_DIRECTORY, uid).map_err(|e| at(home, &e))?;
	let ssh =
		open_owned(Some(&dir), c".ssh", libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW, uid)
			.map_err(|e| at(&ssh_path, &e))?;
	let file = open_owned(
		Some(&ssh),
		c"authorized_keys",
		libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
		uid,
	)
	.map_err(|e| at(&file_path, &e))?;
	if !file.metadata().map_err(|e| at(&file_path, &e))?.is_file() {
		return Err(at(&file_path, &"not a regular file"));
	}
	let mut text = String::new();
	file
		.take(MAX_AUTHORIZED_KEYS)
		.read_to_string(&mut text)
		.map_err(|e| at(&file_path, &e))?;
	Ok(text)
}
