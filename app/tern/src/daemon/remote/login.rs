//! Real logins for the system service: the steps between "this client is
//! alice@github" and "its panes run in alice's session daemon, as a
//! login would start them".
//!
//! Per authenticated connection the service (root) starts `tern remote
//! login --user NAME --from ADDR --identity JSON --pam required|optional`,
//! a helper that holds the login open for as long as its standard input
//! does:
//!
//! 1. looks the user up ([`Account`]);
//! 2. opens a PAM session ([`pam`](super::pam): account checks, `pam_limits`,
//!    `pam_systemd`/`pam_launchd`), adopting its environment — or, on a host
//!    without libpam, refuses unless the policy made PAM optional;
//! 3. writes a `utmpx` record ([`utmp`](super::utmp)) so `who` lists it
//!    (logging when it cannot);
//! 4. builds the login environment ([`login_env`]) and from it the socket the
//!    user's daemon uses ([`crate::daemon::socket_path_in`]);
//! 5. connects there if the daemon runs — and has one of an older packaged
//!    build become this one in place, every program running on
//!    ([`upgrade_outdated`]: after `tern remote update` restarted the service,
//!    each user's daemon follows as their first window reconnects) — else,
//!    unless the user stopped their sessions at the machine (the client hears
//!    so: [`session_daemon`]), starts `tern daemon` as the user — new session,
//!    `setlogin` (macOS), the user's groups ([`groups`]), gid, uid, home, the
//!    login environment, no descriptor but its standard three
//!    ([`close_inherited`]) — and waits for it;
//! 6. prints `ready SOCKET` (or `error MESSAGE`) and waits for end of input,
//!    then marks the `utmpx` record dead and closes the PAM session.
//!
//! The daemon outlives the helper, as a `tmux` started over SSH outlives its
//! session: its programs keep running between connections.

use std::{
	ffi::{CStr, CString, OsString},
	io::{self, BufRead as _, Write as _},
	os::unix::{fs::MetadataExt as _, net::UnixStream, process::CommandExt as _},
	path::Path,
	process::{Child, Command, ExitCode, Stdio},
	time::{Duration, Instant},
};

use stencil_login::env::basics;
use stencil_os::user::{Account, Env};

use super::{access::Pam, pam, utmp};
use crate::daemon::{
	client::{Client, Welcome, upgrades_in_place},
	identity::{IDENTITY_ENV, Identity},
	wire::{self, ClientKind, Handover},
};

/// Variables the service's own environment passes on (locale, time zone).
const KEPT: [&str; 3] = ["LANG", "LC_ALL", "TZ"];
/// How long a freshly started daemon gets to answer.
const STARTUP: Duration = Duration::from_secs(5);
/// The window key the helper's own look at a running daemon uses: no
/// window shows it, so the daemon sends it no screens.
const UPGRADE_KEY: &str = "tern-remote-login";

/// The groups `account` belongs to at login (the group database's
/// `getgrouplist`), its primary group first, without duplicates.
///
/// # Errors
/// When the name has a NUL or the list keeps growing.
pub(super) fn groups(account: &Account) -> io::Result<Vec<libc::gid_t>> {
	let name = CString::new(account.name.as_str()).map_err(|_| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_login.nul_user_name",).into_owned())
	})?;
	let mut capacity: libc::c_int = 64;
	loop {
		let mut count = capacity;
		#[cfg(target_os = "macos")]
		let (rc, list) = {
			let mut list: Vec<libc::c_int> = vec![0; usize::try_from(capacity).unwrap_or(0)];
			let base = libc::c_int::try_from(account.gid).map_err(io::Error::other)?;
			// SAFETY: `list` holds `count` entries; getgrouplist writes at
			// most that many and sets `count`.
			let rc =
				unsafe { libc::getgrouplist(name.as_ptr(), base, list.as_mut_ptr(), &raw mut count) };
			(
				rc,
				list
					.into_iter()
					.filter_map(|g| libc::gid_t::try_from(g).ok())
					.collect::<Vec<_>>(),
			)
		};
		#[cfg(not(target_os = "macos"))]
		let (rc, list) = {
			let mut list: Vec<libc::gid_t> = vec![0; usize::try_from(capacity).unwrap_or(0)];
			// SAFETY: as above.
			let rc = unsafe {
				libc::getgrouplist(name.as_ptr(), account.gid, list.as_mut_ptr(), &raw mut count)
			};
			(rc, list)
		};
		if rc < 0 {
			if capacity >= 1 << 16 {
				return Err(io::Error::other(
					stencil_i18n::tr!("daemon.remote_login.too_many_groups",).into_owned(),
				));
			}
			capacity = capacity.saturating_mul(4).max(count);
			continue;
		}
		let mut out = vec![account.gid];
		for gid in list.into_iter().take(usize::try_from(count).unwrap_or(0)) {
			if !out.contains(&gid) {
				out.push(gid);
			}
		}
		return Ok(out);
	}
}

/// The environment of `account`'s login: the basics a login sets
/// ([`basics`]: `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `MAIL`), the
/// locale, time zone and proxy variables ([`PROXY_VARS`]) the service passes
/// on (`kept` reads its environment), then whatever the PAM session set (it
/// wins), then the identity chain.
///
/// [`PROXY_VARS`]: super::install::PROXY_VARS
pub(super) fn login_env(
	account: &Account,
	pam: &[(String, String)],
	identity: &Identity,
	kept: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
	let mut env = basics(account);
	env.extend(
		KEPT
			.iter()
			.chain(&super::install::PROXY_VARS)
			.filter_map(|&k| Some((k.to_owned(), kept(k)?))),
	);
	env.extend(pam.iter().cloned());
	env.push((String::from(IDENTITY_ENV), identity.to_env()));
	// The last setting of a variable wins.
	let mut out: Vec<(String, String)> = Vec::with_capacity(env.len());
	for (key, value) in env.into_iter().rev() {
		if !out.iter().any(|(k, _)| *k == key) {
			out.push((key, value));
		}
	}
	out.reverse();
	out
}

/// Connects to the daemon socket at `socket`, only if it and the process
/// behind it belong to `uid` (root must not be tricked into another user's
/// or an impostor's socket).
///
/// # Errors
/// When nothing listens there, or it belongs to someone else.
pub(super) fn connect_owned(socket: &Path, uid: libc::uid_t) -> io::Result<UnixStream> {
	let owner = std::fs::symlink_metadata(socket)?.uid();
	if owner != uid {
		return Err(io::Error::new(
			io::ErrorKind::PermissionDenied,
			format!("{} belongs to uid {owner}", socket.display()),
		));
	}
	let stream = UnixStream::connect(socket)?;
	let peer = stencil_os::user::peer_uid(&stream)?;
	if peer != uid {
		return Err(io::Error::new(
			io::ErrorKind::PermissionDenied,
			format!("the daemon on {} runs as uid {peer}", socket.display()),
		));
	}
	Ok(stream)
}

/// Has the user's running daemon, reached on `daemon`, become this build
/// when it is an [`outdated`] one, every program running on; failures leave
/// it as it is (logged). A helper whose own executable an install already
/// replaced leaves it too: the service that started it is the stale one.
pub(super) fn upgrade_outdated(daemon: UnixStream) {
	let _span = tracing::debug_span!("remote_login_upgrade").entered();
	let Some(commit) = crate::commit() else {
		return;
	};
	let exe = match std::env::current_exe() {
		Ok(exe) if !crate::update::replaced(&exe) => exe,
		_ => return,
	};
	let (client, welcome) = match Client::over(daemon, ClientKind::Window, UPGRADE_KEY) {
		Ok(attached) => attached,
		Err(error) => {
			tracing::warn!(error = %error, "cannot ask the session daemon its build");
			return;
		},
	};
	if outdated(&welcome, commit) {
		match client.upgrade(&exe, Handover::InPlace) {
			Ok(()) => tracing::info!("session daemon upgraded in place"),
			Err(error) => tracing::warn!(error = %error, "session daemon did not upgrade in place"),
		}
	}
	client.detach();
}

/// Whether a running daemon that said `welcome` is to become this build
/// (`commit`): another packaged build (a development one is someone's
/// choice) that upgrades in place and speaks no newer protocol than this
/// one (which would make it the newer build).
fn outdated(welcome: &Welcome, commit: &str) -> bool {
	welcome
		.build
		.as_deref()
		.is_some_and(|build| build != commit)
		&& upgrades_in_place(welcome.version)
		&& welcome.version <= wire::VERSION
}

/// Starts `tern daemon --remote-login` as `account`: a new session, its
/// login name (macOS), its groups, gid and uid, its home, exactly `env`.
fn start_daemon_as(
	account: &Account,
	groups: Vec<libc::gid_t>,
	env: &[(String, String)],
	socket: &Path,
) -> io::Result<Child> {
	let exe = std::env::current_exe()?;
	let name = CString::new(account.name.as_str()).map_err(|_| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_login.nul_user_name",).into_owned())
	})?;
	let (uid, gid) = (account.uid, account.gid);
	let mut command = Command::new(exe);
	command
		.args(["daemon", "--remote-login", "--socket"])
		.arg(socket)
		.env_clear()
		.envs(env.iter().map(|(k, v)| (k, v)))
		.current_dir(if account.home.is_dir() {
			account.home.as_path()
		} else {
			Path::new("/")
		})
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	// SAFETY: the closure runs in the forked child of this single-threaded
	// helper before exec, and only makes system calls on data prepared
	// before the fork.
	unsafe {
		command.pre_exec(move || {
			stencil_os::process::new_session()?;
			#[cfg(target_os = "macos")]
			if libc::setlogin(name.as_ptr()) != 0 {
				return Err(io::Error::last_os_error());
			}
			set_groups(&name, gid, &groups)?;
			if libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
				return Err(io::Error::last_os_error());
			}
			// Dropping root must be for good.
			if uid != 0 && libc::setuid(0) == 0 {
				return Err(io::Error::other(
					stencil_i18n::tr!("daemon.remote_login.drop_root",).into_owned(),
				));
			}
			// The service's own open-file limit, not the one it raised to.
			stencil_os::open_files::restore()?;
			close_inherited();
			Ok(())
		});
	}
	command
		.spawn()
		.inspect(|child| {
			tracing::debug!(program = "tern", pid = child.id(), "login daemon process spawned");
		})
		.inspect_err(|error| {
			tracing::error!(error = %error, "cannot spawn login daemon process");
		})
}

/// Marks every descriptor above the standard three close-on-exec, so
/// nothing the helper inherited or a PAM module opened (a root-only file,
/// say) reaches the user's programs. Close-on-exec rather than closed: the
/// channel `spawn` reports exec failures on is one of them.
///
/// Runs in the forked child before exec: system calls only.
fn close_inherited() {
	#[cfg(target_os = "linux")]
	{
		/// `CLOSE_RANGE_CLOEXEC`.
		const CLOEXEC: libc::c_uint = 1 << 2;
		/// The first descriptor past the standard three.
		const FIRST: libc::c_uint = 3;
		// SAFETY: close_range with a flag that only sets close-on-exec.
		if unsafe { libc::syscall(libc::SYS_close_range, FIRST, libc::c_uint::MAX, CLOEXEC) } == 0 {
			return;
		}
	}
	// SAFETY: getrlimit fills a plain struct.
	let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
	// SAFETY: as above.
	let max = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0 {
		limit.rlim_cur
	} else {
		1 << 16
	};
	let max = libc::c_int::try_from(max.min(1 << 20)).unwrap_or(1 << 20);
	for fd in 3..max {
		// SAFETY: fcntl on a descriptor number; unused ones fail with EBADF.
		unsafe {
			let flags = libc::fcntl(fd, libc::F_GETFD);
			if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
				libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
			}
		}
	}
}

/// Sets the supplementary groups of a login: `groups` ([`groups`]).
/// macOS caps `setgroups` at 16 (users are often in more), so there
/// `initgroups` sets them and turns on the kernel's dynamic resolution of
/// the rest.
#[cfg(target_os = "macos")]
fn set_groups(name: &CStr, gid: libc::gid_t, _groups: &[libc::gid_t]) -> io::Result<()> {
	let gid = libc::c_int::try_from(gid).map_err(io::Error::other)?;
	// SAFETY: a valid C string; called in the child before exec.
	if unsafe { libc::initgroups(name.as_ptr(), gid) } != 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

/// Sets the supplementary groups of a login: `groups` ([`groups`]).
#[cfg(not(target_os = "macos"))]
fn set_groups(_name: &CStr, _gid: libc::gid_t, groups: &[libc::gid_t]) -> io::Result<()> {
	// SAFETY: `groups` is valid for its length; called in the child
	// before exec.
	if unsafe { libc::setgroups(groups.len(), groups.as_ptr()) } != 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

/// Parsed `tern remote login` arguments.
#[derive(Debug, PartialEq, Eq)]
struct Args {
	/// `--user`.
	user:     String,
	/// `--from`.
	from:     String,
	/// `--identity` (JSON).
	identity: Identity,
	/// `--pam required|optional` (default required).
	pam:      Pam,
}

/// Parses `--user NAME --from ADDR --identity JSON [--pam
/// required|optional]`.
fn parse(args: &[String]) -> Result<Args, String> {
	let (mut user, mut from, mut identity, mut pam) = (None, None, None, Pam::Required);
	let mut it = args.iter();
	while let Some(arg) = it.next() {
		let value = it.next().ok_or_else(|| {
			stencil_i18n::tr!(
				"daemon.remote_login.needs_value",
				arg = stencil_i18n::Arg::display(&arg),
			)
		})?;
		match arg.as_str() {
			"--user" => user = Some(value.clone()),
			"--from" => from = Some(value.clone()),
			"--identity" => {
				identity = Some(serde_json::from_str::<Identity>(value).map_err(|e| {
					stencil_i18n::tr!("daemon.remote_login.identity", e = stencil_i18n::Arg::display(&e),)
				})?);
			},
			"--pam" => {
				pam = match value.as_str() {
					"required" => Pam::Required,
					"optional" => Pam::Optional,
					other => {
						return Err(stencil_i18n::tr!(
							"daemon.remote_login.pam_neither_required_nor_optional",
							other = stencil_i18n::Arg::display(&other),
						));
					},
				};
			},
			other => {
				return Err(stencil_i18n::tr!(
					"daemon.remote_login.unknown_argument",
					other = stencil_i18n::Arg::display(&other),
				));
			},
		}
	}
	Ok(Args {
		user: user.ok_or("--user is required")?,
		from: from.unwrap_or_default(),
		identity: identity
			.filter(|i| !i.hops.is_empty())
			.ok_or("--identity is required")?,
		pam,
	})
}

/// Attach to a running daemon even during a stop. Otherwise the child
/// checks for stopped sessions after dropping root, before it serves.
///
/// # Errors
/// What the client hears: that its sessions were stopped, or that the
/// daemon did not start.
fn session_daemon(
	account: &Account,
	groups: Vec<libc::gid_t>,
	env: &[(String, String)],
	socket: &Path,
) -> Result<(), String> {
	if let Ok(daemon) = connect_owned(socket, account.uid) {
		upgrade_outdated(daemon);
		return Ok(());
	}
	let mut child = start_daemon_as(account, groups, env, socket).map_err(|error| {
		stencil_i18n::tr!(
			"daemon.remote_login.start_session",
			error = stencil_i18n::Arg::display(&error),
		)
	})?;
	let deadline = Instant::now() + STARTUP;
	while connect_owned(socket, account.uid).is_err() {
		if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
			if status.code() == Some(i32::from(crate::daemon::HELD_EXIT)) {
				return Err(crate::daemon::held_message(&crate::daemon::identity::hostname()));
			}
			if !status.success() {
				return Err(format!("the session daemon did not start: {status}"));
			}
		}
		if Instant::now() >= deadline {
			return Err(String::from("the session daemon did not start"));
		}
		std::thread::sleep(Duration::from_millis(20));
	}
	Ok(())
}

/// `tern remote login …` (run by the system service as root, one per
/// connection; see the [module docs](self)).
pub(super) fn main(args: &[String]) -> ExitCode {
	let _span = tracing::debug_span!("remote_login").entered();
	tracing::info!("remote login started");
	let fail = |message: &str| {
		stencil_trace::outln!("error {}", crate::daemon::identity::sanitize(message));
		tracing::error!("remote login failed");
		ExitCode::FAILURE
	};
	let args = match parse(args) {
		Ok(args) => args,
		Err(error) => return fail(&error),
	};
	if !stencil_os::user::is_root() {
		return fail("tern remote login runs as root (the system service starts it)");
	}
	let Some(account) = Account::lookup(&args.user) else {
		return fail("no such user");
	};
	let groups = match groups(&account) {
		Ok(groups) => groups,
		Err(error) => return fail(&error.to_string()),
	};
	let pid = std::process::id();
	let line = format!("tern/{pid}");
	let session = match pam::Session::open(&account.name, &args.from, &line) {
		Ok(Some(session)) => Some(session),
		Ok(None) if args.pam == Pam::Optional => {
			tracing::warn!("libpam unavailable; continuing without a pam session");
			None
		},
		Ok(None) => return fail("this host has no libpam and the policy requires PAM"),
		Err(error) => return fail(&error),
	};
	let pam_env = session.as_ref().map_or_default(pam::Session::env);
	let record = utmp::Entry::login(&account.name, &line, &args.from, pid);
	if record.is_none() && utmp::SUPPORTED {
		tracing::warn!(pid, "cannot write login record");
	}
	let env = login_env(&account, &pam_env, &args.identity, |k| std::env::var(k).ok());
	let lookup = |key: &str| {
		env.iter()
			.find(|(k, _)| k == key)
			.map(|(_, v)| OsString::from(v))
	};
	let Some(socket) = crate::daemon::socket_path_in(Env::new(&lookup)) else {
		return fail("no directory for the user's daemon socket");
	};
	if let Err(why) = session_daemon(&account, groups, &env, &socket) {
		return fail(&why);
	}
	stencil_trace::outln!("ready {}", socket.display());
	let _ = io::stdout().flush();
	// Hold the login until the service closes our input (the client left).
	let mut sink = String::new();
	while matches!(io::stdin().lock().read_line(&mut sink), Ok(n) if n > 0) {
		sink.clear();
	}
	drop(record);
	drop(session);
	tracing::info!("remote login ended");
	ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::daemon::{
		SOCKET_ENV,
		identity::{Hop, Method},
		state,
		wire::{Reply, Request},
	};

	/// A made-up account.
	fn account() -> Account {
		Account {
			name:  String::from("alice"),
			uid:   501,
			gid:   20,
			home:  PathBuf::from("/Users/alice"),
			shell: Some(PathBuf::from("/bin/zsh")),
		}
	}

	#[test]
	fn the_login_environment_layers_basics_kept_pam_and_identity() {
		let identity = Identity {
			hops: vec![Hop::new("alice@github", Method::Tailscale, "100.64.0.2", "server", "alice")],
		};
		let pam = [
			(String::from("XDG_RUNTIME_DIR"), String::from("/run/user/501")),
			(String::from("PATH"), String::from("/pam/bin")),
			(String::from("LANG"), String::from("de_DE.UTF-8")),
		];
		let kept = |k: &str| match k {
			"LANG" => Some(String::from("en_US.UTF-8")),
			"TZ" => Some(String::from("Europe/Berlin")),
			"HTTPS_PROXY" => Some(String::from("http://proxy:3128")),
			"SSH_AUTH_SOCK" | "HOME" => Some(String::from("leaked")),
			_ => None,
		};
		let env = login_env(&account(), &pam, &identity, kept);
		let get = |k: &str| {
			env.iter()
				.find(|(key, _)| key == k)
				.map(|(_, v)| v.as_str())
		};
		assert_eq!(get("HOME"), Some("/Users/alice"), "the service's own HOME never leaks");
		assert_eq!(
			(get("USER"), get("LOGNAME"), get("SHELL")),
			(Some("alice"), Some("alice"), Some("/bin/zsh"))
		);
		assert_eq!(get("MAIL"), Some("/var/mail/alice"));
		assert_eq!(get("PATH"), Some("/pam/bin"), "PAM overrides the default path");
		assert_eq!(get("LANG"), Some("de_DE.UTF-8"), "PAM overrides the kept locale");
		assert_eq!(get("TZ"), Some("Europe/Berlin"));
		assert_eq!(get("HTTPS_PROXY"), Some("http://proxy:3128"), "the proxy reaches the daemon");
		assert_eq!(get("SSH_AUTH_SOCK"), None, "only the locale, time zone and proxy pass");
		assert_eq!(get("XDG_RUNTIME_DIR"), Some("/run/user/501"));
		assert_eq!(
			get(IDENTITY_ENV).map(|j| serde_json::from_str::<Identity>(j).ok()),
			Some(Some(identity))
		);
		assert_eq!(env.iter().filter(|(k, _)| k == "PATH").count(), 1, "each variable once");
		// The daemon socket follows the login environment.
		let lookup = |key: &str| {
			env.iter()
				.find(|(k, _)| k == key)
				.map(|(_, v)| OsString::from(v))
		};
		assert_eq!(
			crate::daemon::socket_path_in(Env::new(&lookup)),
			Some(PathBuf::from("/run/user/501/tern/daemon.sock"))
		);
	}

	#[test]
	fn the_current_user_resolves_with_their_groups() {
		let me = Account::current().expect("this process has a passwd entry");
		let mine = groups(&me).expect("groups");
		assert_eq!(mine[0], me.gid, "the primary group comes first");
		let mut sorted = mine.clone();
		sorted.sort_unstable();
		sorted.dedup();
		assert_eq!(sorted.len(), mine.len(), "no duplicates");
		// `id -G` asks the same database.
		let out = Command::new("id")
			.arg("-G")
			.arg(&me.name)
			.output()
			.expect("id runs");
		let mut id: Vec<libc::gid_t> = String::from_utf8_lossy(&out.stdout)
			.split_whitespace()
			.filter_map(|g| g.parse().ok())
			.collect();
		id.sort_unstable();
		id.dedup();
		assert_eq!(sorted, id);
	}

	#[test]
	fn helper_arguments_parse_and_require_a_user_and_identity() {
		let identity = Identity::local();
		let args = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		let json = identity.to_env();
		let parsed = parse(&args(&["--user", "me", "--from", "100.64.0.2", "--identity", &json]))
			.expect("parses");
		assert_eq!(parsed, Args {
			user: String::from("me"),
			from: String::from("100.64.0.2"),
			identity,
			pam: Pam::Required
		});
		let optional =
			parse(&args(&["--user", "me", "--identity", &json, "--pam", "optional"])).expect("parses");
		assert_eq!(optional.pam, Pam::Optional);
		assert!(parse(&args(&["--user", "me", "--identity", &json, "--pam", "maybe"])).is_err());
		assert!(parse(&args(&["--from", "x", "--identity", &json])).is_err());
		assert!(parse(&args(&["--user", "me", "--identity", "{\"hops\":[]}"])).is_err());
		assert!(parse(&args(&["--user"])).is_err());
	}

	#[test]
	fn only_older_packaged_daemons_that_hand_over_are_upgraded() {
		let welcome = |build: Option<&str>, version| Welcome {
			ids: 0,
			layout: None,
			identity: Identity { hops: Vec::new() },
			conn: 0,
			build: build.map(str::to_owned),
			version,
			plugins: None,
			window: None,
		};
		assert!(outdated(&welcome(Some("old"), wire::VERSION), "new"));
		assert!(outdated(&welcome(Some("old"), wire::HANDOFF), "new"), "an older protocol");
		assert!(!outdated(&welcome(Some("new"), wire::VERSION), "new"), "this build");
		assert!(!outdated(&welcome(None, wire::VERSION), "new"), "a development build");
		assert!(!outdated(&welcome(Some("old"), wire::HANDOFF - 1), "new"), "cannot hand over");
		assert!(!outdated(&welcome(Some("newer"), wire::VERSION + 1), "new"), "a newer protocol");
	}

	#[test]
	fn owned_sockets_only() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("d.sock");
		let _listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
		let me = stencil_os::user::uid();
		assert!(connect_owned(&path, me).is_ok());
		let other = connect_owned(&path, me + 1).expect_err("someone else's");
		assert_eq!(other.kind(), io::ErrorKind::PermissionDenied);
	}

	#[test]
	fn a_login_cannot_report_a_marker_only_the_helper_can_see() {
		let home = tempfile::tempdir().expect("tmp");
		let config = home.path().join("config");
		std::os::unix::fs::symlink(home.path(), &config).expect("link");
		state::hold(&home.path().join("held")).expect("writes");
		let other =
			Account { uid: stencil_os::user::uid() + 1, home: home.path().into(), ..account() };
		let socket = home.path().join("tern/daemon.sock");
		let env = [
			(String::from("XDG_RUNTIME_DIR"), home.path().display().to_string()),
			(String::from(crate::settings::CONFIG_DIR_ENV), config.display().to_string()),
		];
		let why = session_daemon(&other, Vec::new(), &env, &socket).expect_err("cannot log in");
		assert_ne!(why, crate::daemon::held_message(&crate::daemon::identity::hostname()));
	}

	/// A stop holds once its daemon is gone: until then a login attaches,
	/// and the daemon tells it to quit.
	#[test]
	fn a_daemon_that_still_runs_is_attached_though_its_sessions_are_held() {
		let home = tempfile::tempdir().expect("tmp");
		let socket = home.path().join("d.sock");
		let env = [(String::from(SOCKET_ENV), socket.display().to_string())];
		state::hold(&home.path().join("d.sock.held")).expect("writes");
		let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
		let peer = stencil_thread::Builder::new("test-login", stencil_thread::Qos::User)
			.spawn(move || {
				let (mut stream, _) = listener.accept().expect("attached");
				if crate::commit().is_none() {
					return;
				}
				let hello = wire::read_frame(&mut stream).expect("hello");
				assert!(matches!(
					Request::decode(hello.into()),
					Ok(Request::Hello { kind: ClientKind::Window, window, .. }) if window == UPGRADE_KEY
				));
				let welcome = Reply::Welcome {
					ids:      1 << 20,
					layout:   None,
					panes:    0,
					identity: Identity::local(),
					conn:     1,
					build:    None,
					version:  wire::VERSION,
					plugins:  None,
					window:   Some(UPGRADE_KEY.to_owned()),
					room:     None,
				};
				wire::write_frame(&mut stream, &welcome.frame().expect("encodes")).expect("welcomes");
			})
			.expect("spawn");
		let me = Account { uid: stencil_os::user::uid(), ..account() };
		assert_eq!(session_daemon(&me, Vec::new(), &env, &socket), Ok(()));
		peer.join().expect("accepted");
	}
}
