//! `tern remote serve`: the network service (see the [module docs](super)
//! for the design and threat model).
//!
//! One endpoint on UDP [`DEFAULT_PORT`] takes connections: directly, and,
//! unless `--relay none`, through the relay its link (with the host key as
//! its identity, [`stencil_net::relay`]) reaches for clients no direct way
//! reaches. To find its outside address it asks public STUN servers and
//! the router (NAT-PMP, PCP, UPnP) unless `--no-stun` and `--no-portmap`
//! say not to. Every connection takes one pipeline: rate limit →
//! QUIC/TLS handshake → authentication on the control stream
//! ([`authenticate`](auth::authenticate))
//! → the user's session daemon ([`attach`]: in system mode through a real
//! login) → [`proxy`] until either side leaves. Everything before
//! authentication succeeds — handshake, control stream, authentication,
//! the denial — runs under one absolute deadline
//! ([`GateOpts::pre_auth`]), at the service's [`Gate`].
//!
//! On `SIGTERM` or `SIGINT` (on Windows, which has neither: asked through
//! its control pipe, `\\.\pipe\tern-<user>-remote`, or by Ctrl+C,
//! Ctrl+Break, its console closing or the machine shutting down) the
//! service closes every connection saying `restarting` and gives the
//! closes a moment to go out ([`Gate::stop`]), so clients reconnect at once
//! instead of waiting out their idle timeout.
//!
//! A Windows host has no system service (logins, PAM, utmpx): it serves
//! the user who runs it, `--user` or not.

#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::{
	fmt, io,
	net::SocketAddr,
	path::{Path, PathBuf},
	process::ExitCode,
	sync::Arc,
	time::Duration,
};

use rustls::pki_types::{CertificateDer, pem::PemObject as _};
use stencil_net::{
	NodeKey,
	direct::Candidates,
	gate::{self, Gate, GateOpts, PeerAddr},
	infra::Infra,
	policy::{Origin, Policy},
	punch::{self, PunchConfig},
	relay::{self, RelayError, RelayIdentity, RelayLink, RelayTarget, Relaying},
	tls,
};
#[cfg(unix)]
use stencil_net::{policy, proof};
use stencil_os::user::Account;
#[cfg(unix)]
use stencil_sshkey::PublicKey;
use stencil_trace::{errln, outln};
use tokio::sync::Semaphore;

#[cfg(unix)]
use self::{accounts::Accounts, auth::Checker};
use self::{
	connection::accept_loop,
	update::{Restart, Takes, start_again},
};
#[cfg(windows)]
use super::control;
#[cfg(unix)]
use super::login;
use super::{
	DEFAULT_PORT, HOST_KEYS,
	access::{self, Forward},
	install, profile,
	relay::{default_infra, user_agent},
	service::Service,
	user_keys::UserKeys,
};
use crate::daemon::identity::{self, sanitize};

mod accounts;
mod attach;
mod auth;
mod connection;
mod proxy;
#[cfg(test)]
mod tests;
mod update;

/// Tailscale `whois` lookups in progress at once (each on a blocking
/// thread, for at most
/// [`tailscale::TIMEOUT`](stencil_net::tailscale::TIMEOUT)); beyond them
/// clients fall back to SSH keys.
const MAX_WHOIS: usize = 4;
/// How long the service gives its relay link to come up, at startup and
/// after each loss, before it says why not (startup does not wait for it).
const RELAY_UP: Duration = Duration::from_secs(10);
/// How long a silent connection lives (clients keep alive every second).
const IDLE: Duration = Duration::from_secs(30);

/// Whom the service serves.
enum Mode {
	/// `--user` (on Windows, always): only the invoking user, no login
	/// switching; refused at startup while they turned sharing off
	/// ([`crate::settings::Settings::share_sessions`]).
	User {
		/// The user.
		account: Account,
		/// Who may act as them.
		policy:  Policy,
		/// The keys that log in.
		keys:    UserKeys,
		/// The service's state directory: its "Connect from mobile" offers
		/// ([`pair`](super::pair)).
		state:   PathBuf,
		/// Where it connects for a login (`--access`'s `forward`).
		forward: Forward,
	},
	/// Root: any user the policy (re-read per connection) allows, through a
	/// real login.
	#[cfg(unix)]
	System {
		/// The policy file.
		access: PathBuf,
	},
}

/// The service's state.
struct Server {
	/// Whom it serves.
	mode:        Mode,
	/// This host's name, for identity hops.
	host:        String,
	/// What every connection passes through before it is served.
	connections: Connections,
	/// The updates over the link it takes, and the restart one asks for.
	updates:     Updates,
}

/// What admits the service's connections: the gate every one passes and
/// the bound on the Tailscale lookups their authentication starts.
struct Connections {
	/// The pre-authentication gate: rate limit, handshake slots, the
	/// deadline, and the authenticated connections to close on stopping.
	gate:  Arc<Gate>,
	/// Bounds Tailscale lookups in progress (a permit lives as long as its
	/// blocking worker, even when the handshake gave up on it).
	whois: Arc<Semaphore>,
}

/// How the service takes updates over the link ([`update`]), and the
/// restart an installed one asks for.
struct Updates {
	/// How an update over the link installs over this service's
	/// installation (`None`: it takes none,
	/// [`update::updatable`](super::update::updatable)).
	takes:   Option<Takes>,
	/// An update over the link asking the service to start again.
	restart: Restart,
}

impl Server {
	/// What the service is, as every acceptance says: `forward`, whether it
	/// connects to addresses for this login.
	fn service(&self, forward: bool) -> Service {
		Service {
			version: crate::VERSION.to_owned(),
			commit: crate::commit().unwrap_or_default().to_owned(),
			target: crate::service::target().to_owned(),
			#[cfg(unix)]
			system: matches!(self.mode, Mode::System { .. }),
			#[cfg(windows)]
			system: false,
			updates: matches!(self.updates.takes, Some(Takes::Build(_))),
			fetches: matches!(self.updates.takes, Some(Takes::Newest(_))),
			forward,
		}
	}
}

/// Parsed `tern remote serve` arguments.
struct Args {
	/// `--user` (on Windows, always).
	user:            bool,
	/// `--listen`.
	listen:          Option<SocketAddr>,
	/// `--access`.
	access:          Option<PathBuf>,
	/// `--authorized-keys` (user mode).
	authorized_keys: Option<PathBuf>,
	/// `--state-dir`.
	state_dir:       Option<PathBuf>,
	/// `--relay`, `--relay-ca`: the relay clients with no direct way reach
	/// the service through (none with `--relay none`).
	relay:           Infra,
	/// Whether `--relay` was given.
	named_relay:     bool,
	/// How the service finds addresses to offer: no STUN servers with
	/// `--no-stun`, no router port mapping with `--no-portmap`.
	punch:           PunchConfig,
}

impl Args {
	/// Holds a user's own service to
	/// [`Settings::relay`](crate::settings::Settings::relay) off: no relay, no
	/// STUN server, no router port mapping.
	///
	/// # Errors
	/// What to print: `--relay` named a relay, which the setting refuses, also
	/// when a running service starts again because the setting changed.
	fn keep_off_relay(&mut self) -> Result<(), String> {
		if self.named_relay && self.relay.relay.is_some() {
			return Err(stencil_i18n::tr!("daemon.remote_serve.relay_off").into_owned());
		}
		self.relay = Infra::none();
		self.punch.stun_servers = Some(Vec::new());
		self.punch.portmap = false;
		Ok(())
	}
}

/// The variable naming the service's state directory when `--state-dir`
/// does not.
pub(super) const STATE_DIR_ENV: &str = "TERN_REMOTE_DIR";
/// Set (to anything), the service offers only [`profile::ALPN`], as builds
/// before the bound login did: what tests stand such a host in with.
const CHALLENGE_ONLY_ENV: &str = "TERN_REMOTE_CHALLENGE_ONLY";
/// The system service's state directory by default (Unix: a Windows host
/// has no system service).
pub(super) const SYSTEM_STATE_DIR: &str = "/etc/tern";

/// Where the service keeps its state: the host key (`host_key`,
/// `host_cert.der`) and, in system mode, the policy
/// ([`policy::POLICY_FILE`](stencil_net::policy::POLICY_FILE)). `flag`
/// (`--state-dir`), else
/// `$TERN_REMOTE_DIR`, else [`SYSTEM_STATE_DIR`] for the system service
/// and Tern's config directory for a `user`'s (on Windows every service
/// is a user's); `None` when the user has none.
pub(super) fn state_dir(user: bool, flag: Option<&Path>) -> Option<PathBuf> {
	let system = cfg!(unix) && !user;
	flag
		.map(Path::to_path_buf)
		.or_else(|| {
			std::env::var_os(STATE_DIR_ENV)
				.filter(|v| !v.is_empty())
				.map(PathBuf::from)
		})
		.or_else(|| {
			if system {
				Some(PathBuf::from(SYSTEM_STATE_DIR))
			} else {
				crate::settings::config_dir()
			}
		})
}

/// Resolves `path` (the system service's state directory or policy, which
/// decide who may log in as whom, root included) to the path to use from
/// then on — the same file, by a way without symbolic links — refusing it
/// unless root alone can change what it names. Each step of the way as
/// spelled, and as each symbolic link on it leads, is checked: every
/// symbolic link owned by root, every directory and the file itself owned
/// by root and writable by nobody else (a directory on the way may be
/// world-writable with the sticky bit, as `/tmp` is: then nobody else can
/// replace what root put there). Where `path` does not exist yet, the
/// directory it would be made in must be root's alone, the rest being made
/// by root.
///
/// Using the resolved path afterwards (not `path` again) keeps a check that
/// passed true: nothing on it can be swapped by anyone but root.
///
/// # Errors
/// What is wrong with which directory, link or file, to print.
#[cfg(unix)]
pub(super) fn root_only(path: &Path) -> Result<PathBuf, String> {
	root_owned(
		path,
		"the system service's policy and host key must be changeable by root alone (use a \
		 root-owned directory on persistent storage, such as /etc/tern or /home/.tern-remote, or \
		 serve only yourself with --user)",
	)
}

/// [`root_only`] for the executable `exe` the system service runs as root,
/// and starts as root for every login: `tern remote install` runs the
/// service only from one that passes, and `tern remote doctor` flags a
/// service installed from one that does not, so that nobody but root can
/// swap the program root runs.
///
/// # Errors
/// What is wrong with which directory, link or file, and the fix, to print.
#[cfg(unix)]
pub(super) fn root_only_exe(exe: &Path) -> Result<PathBuf, String> {
	root_owned(
		exe,
		&format!(
			"the system service runs Tern as root for every login, so root alone may be able to \
			 change it (`sudo tern remote install` copies Tern to {} and points the service there; \
			 or serve only yourself with --user)",
			install::SYSTEM_COPY_DIR
		),
	)
}

/// [`root_only`], its refusals ending in `advice`.
#[cfg(unix)]
fn root_owned(path: &Path, advice: &str) -> Result<PathBuf, String> {
	use std::{collections::VecDeque, ffi::OsString, path::Component};
	/// Symbolic links followed at most (Linux's `MAXSYMLINKS`).
	const MAX_LINKS: usize = 40;
	/// Queues `path`'s components (after any root) in front of `todo`.
	fn queue(todo: &mut VecDeque<OsString>, path: &Path) {
		for component in path.components().rev() {
			match component {
				Component::Normal(name) => todo.push_front(name.to_owned()),
				Component::ParentDir => todo.push_front(OsString::from("..")),
				Component::RootDir | Component::Prefix(_) | Component::CurDir => {},
			}
		}
	}
	let refuse =
		|at: &Path, why: &str| format!("{}: {} {why}; {advice}", path.display(), at.display());
	// Why `meta` (of `at`) is not root's alone; `Ok(true)` when it passes
	// only as a sticky directory (fine to pass through, not to make in).
	let check = |at: &Path, meta: &std::fs::Metadata, last: bool| {
		let mode = meta.mode();
		let sticky = meta.is_dir() && mode & 0o1000 != 0 && !last;
		if meta.uid() != 0 {
			Err(refuse(at, &format!("is owned by uid {}", meta.uid())))
		} else if mode & 0o022 == 0 {
			Ok(false)
		} else if sticky {
			Ok(true)
		} else {
			Err(refuse(at, "is writable by group or others"))
		}
	};
	let absolute = if path.is_absolute() {
		path.to_path_buf()
	} else {
		std::env::current_dir()
			.map_err(|e| format!("{}: {e}", path.display()))?
			.join(path)
	};
	let mut real = PathBuf::from("/");
	let root = std::fs::symlink_metadata(&real).map_err(|e| format!("/: {e}"))?;
	if check(&real, &root, false)? {
		return Err(refuse(&real, "is writable by group or others"));
	}
	let mut todo = VecDeque::new();
	queue(&mut todo, &absolute);
	// Per component of `real`, whether it passed only as a sticky
	// directory; whether `real` does not exist (made by root later, as is
	// everything below it).
	let mut lenient: Vec<bool> = Vec::new();
	let mut missing = false;
	let mut links = 0;
	while let Some(name) = todo.pop_front() {
		if name == ".." {
			if missing {
				return Err(stencil_i18n::tr!(
					"daemon.remote_serve.below_which_does_exist",
					path = stencil_i18n::Arg::display(&path.display()),
					real = stencil_i18n::Arg::display(&real.display()),
				));
			}
			// `real` holds no symbolic links: its parent is the one it was
			// reached from (and checked) or `/`.
			real.pop();
			lenient.pop();
			continue;
		}
		let next = real.join(&name);
		if missing {
			real = next;
			continue;
		}
		let meta = match std::fs::symlink_metadata(&next) {
			Ok(meta) => meta,
			Err(error) if error.kind() == io::ErrorKind::NotFound => {
				if lenient.last() == Some(&true) {
					return Err(refuse(&real, "is writable by group or others"));
				}
				missing = true;
				real = next;
				continue;
			},
			Err(error) => return Err(format!("{}: {}: {error}", path.display(), next.display())),
		};
		if meta.file_type().is_symlink() {
			if meta.uid() != 0 {
				return Err(refuse(&next, &format!("is a symbolic link owned by uid {}", meta.uid())));
			}
			links += 1;
			if links > MAX_LINKS {
				return Err(stencil_i18n::tr!(
					"daemon.remote_serve.too_many_levels_symbolic_links",
					path = stencil_i18n::Arg::display(&path.display()),
				));
			}
			let target = std::fs::read_link(&next)
				.map_err(|e| format!("{}: {}: {e}", path.display(), next.display()))?;
			if target.is_absolute() {
				real = PathBuf::from("/");
				lenient.clear();
			}
			queue(&mut todo, &target);
			continue;
		}
		lenient.push(check(&next, &meta, todo.is_empty())?);
		real = next;
	}
	Ok(real)
}

/// Parses the arguments (on Windows `--user` is the only mode, and may be
/// left out).
fn parse(args: &[String]) -> Result<Args, String> {
	let mut out = Args {
		user:            cfg!(windows),
		listen:          None,
		access:          None,
		authorized_keys: None,
		state_dir:       None,
		relay:           default_infra(),
		named_relay:     false,
		punch:           PunchConfig::for_server(),
	};
	let mut ca = None;
	let mut it = args.iter();
	while let Some(arg) = it.next() {
		let mut value = || {
			it.next().ok_or_else(|| {
				stencil_i18n::tr!(
					"daemon.remote_serve.needs_value",
					arg = stencil_i18n::Arg::display(&arg),
				)
			})
		};
		match arg.as_str() {
			"--user" => out.user = true,
			"--listen" => {
				out.listen = Some(value()?.parse().map_err(|e| {
					stencil_i18n::tr!("daemon.remote_serve.listen", e = stencil_i18n::Arg::display(&e),)
				})?);
			},
			"--access" => out.access = Some(PathBuf::from(value()?)),
			"--authorized-keys" => out.authorized_keys = Some(PathBuf::from(value()?)),
			"--state-dir" => out.state_dir = Some(PathBuf::from(value()?)),
			"--relay" => {
				let value = value()?;
				out.named_relay = true;
				out.relay.relay = if value == "none" {
					None
				} else {
					let url = value
						.parse::<url::Url>()
						.map_err(|e| format!("{arg}: {value:?}: {e}"))?;
					Some(RelayTarget::new(url))
				};
			},
			"--relay-ca" => ca = Some(relay_ca(Path::new(value()?))?),
			"--no-stun" => out.punch.stun_servers = Some(Vec::new()),
			"--no-portmap" => out.punch.portmap = false,
			other => {
				return Err(stencil_i18n::tr!(
					"daemon.remote_serve.unknown_argument",
					other = stencil_i18n::Arg::display(&other),
				));
			},
		}
	}
	if let Some(ca) = ca {
		let Some(target) = &mut out.relay.relay else {
			return Err(String::from("--relay-ca is for a relay; --relay none has none"));
		};
		target.ca = Some(ca);
	}
	if out.authorized_keys.is_some() && !out.user {
		return Err(String::from(
			"--authorized-keys is for --user; the system service reads each user's own",
		));
	}
	Ok(out)
}

/// The certificate in `path` (`--relay-ca`), DER or PEM, that the service
/// trusts for its relay in place of the OS trust store (a private or test
/// relay's own).
///
/// # Errors
/// What to print: the file cannot be read, or holds no certificate.
pub(super) fn relay_ca(path: &Path) -> Result<CertificateDer<'static>, String> {
	let why = |error: String| format!("--relay-ca: {}: {error}", path.display());
	let bytes = std::fs::read(path).map_err(|e| why(e.to_string()))?;
	let cert = if bytes.starts_with(b"-----BEGIN") {
		CertificateDer::from_pem_slice(&bytes).map_err(|e| why(e.to_string()))?
	} else {
		CertificateDer::from(bytes)
	};
	// Checked as the relay link will take it, so a bad file fails here.
	rustls::RootCertStore::empty()
		.add(cert.clone())
		.map_err(|e| why(e.to_string()))?;
	Ok(cert)
}

/// `tern remote host-key [--user | --state-dir DIR]`: the service's
/// endpoint id and fingerprint as one JSON line, making the host key first
/// if there is none (what a cloud machine's bootstrap reports back). The
/// service is the one in `DIR`; with `--user` this user's own `tern remote
/// serve --user`, installed or not (root's own, which setup may run
/// detached, among them); else the installed one ([`key_service`]). A
/// Windows host has no system service: there it is this user's own,
/// `--user` or not.
pub(super) fn host_key_main(args: &[String]) -> ExitCode {
	let fail = |message: &str| {
		errln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_serve.host_key",
				message = stencil_i18n::Arg::display(&message),
			)
		);
		ExitCode::FAILURE
	};
	let (user, flag) = match args {
		#[cfg(unix)]
		[] => match key_service(stencil_os::user::is_root(), install::installed) {
			Ok(service) => service,
			Err(why) => return fail(why),
		},
		#[cfg(windows)]
		[] => (true, install::installed(true).and_then(|s| s.state_dir)),
		[flag] if flag == "--user" => (true, install::installed(true).and_then(|s| s.state_dir)),
		[flag, dir] if flag == "--state-dir" => (true, Some(PathBuf::from(dir))),
		_ => {
			errln!("usage: tern remote host-key [--user | --state-dir DIR]");
			return ExitCode::from(2);
		},
	};
	let Some(dir) = state_dir(user, flag.as_deref()) else {
		return fail("no config directory for the host key; pass --state-dir DIR");
	};
	// The system service's directory as the service takes it, or not at all.
	#[cfg(unix)]
	let dir = if user {
		dir
	} else {
		match root_only(&dir) {
			Ok(dir) => dir,
			Err(why) => return fail(&why),
		}
	};
	let key = match NodeKey::load_or_create(&dir, HOST_KEYS) {
		Ok(key) => key,
		Err(error) => {
			return fail(&stencil_i18n::tr!(
				"daemon.remote_serve.host_key_2",
				dir = stencil_i18n::Arg::display(&dir.display()),
				error = stencil_i18n::Arg::display(&error),
			));
		},
	};
	outln!("{}", serde_json::Value::Object(host_key_json(&key)));
	ExitCode::SUCCESS
}

/// Host key `key` as `tern remote host-key` prints it (and a cloud
/// machine's `host-key.json` holds it): its endpoint id and fingerprint,
/// and while the host still has its legacy Ed25519 key (which vouches for
/// the hybrid one to clients that pinned it) that key's as
/// `legacy_endpoint_id` and `legacy_fingerprint`.
pub(super) fn host_key_json(key: &NodeKey) -> serde_json::Map<String, serde_json::Value> {
	let mut json = serde_json::Map::new();
	json.insert(String::from("endpoint_id"), key.id().to_string().into());
	json.insert(String::from("fingerprint"), key.fingerprint().into());
	if let (Some(id), Some(fingerprint)) = (key.legacy_id(), key.legacy_fingerprint()) {
		json.insert(String::from("legacy_endpoint_id"), id.to_string().into());
		json.insert(String::from("legacy_fingerprint"), fingerprint.into());
	}
	json
}

/// Whose host key `tern remote host-key` shows without `--user` or
/// `--state-dir`: whether it is a `--user` service's and the `--state-dir`
/// it was installed with. Everyone, root included, gets their own user
/// service (`installed(true)`, as [`install::installed`]); else the
/// system's file (`installed(false)`): root gets the system service, anyone
/// else theirs when it runs a `--user` service (a cloud machine's); else,
/// nothing installed, root the system service's default and anyone else
/// their own. A host key the caller cannot have is an error saying who can.
///
/// # Errors
/// The system service's key asked for without root, and a `--user` service
/// in the system's file (run as some user) asked for by root.
#[cfg(unix)]
fn key_service(
	root: bool,
	installed: impl Fn(bool) -> Option<install::Installed>,
) -> Result<(bool, Option<PathBuf>), &'static str> {
	if let Some(own) = installed(true).filter(|service| service.user) {
		return Ok((true, own.state_dir));
	}
	match (root, installed(false)) {
		(true, Some(service)) if service.user => Err(
			"the installed service is a --user one: run `tern remote host-key` as the user it runs as",
		),
		(true, Some(service)) => Ok((false, service.state_dir)),
		(false, Some(service)) if service.user => Ok((true, service.state_dir)),
		(false, Some(_)) => Err(
			"the system service's host key is root's: run `sudo tern remote host-key` (or pass \
			 --user for a `tern remote serve --user` of yours)",
		),
		(_, None) => Ok((!root, None)),
	}
}

/// `tern remote serve [--user] [--listen ADDR:PORT] [--state-dir DIR]
/// [--access FILE] [--authorized-keys FILE] [--relay URL|none] [--relay-ca
/// FILE] [--no-stun] [--no-portmap]`.
pub(super) fn main(args: &[String]) -> ExitCode {
	let fail = |message: &str| {
		tracing::error!(error = message, "remote server startup failed");
		errln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_serve.serve",
				message = stencil_i18n::Arg::display(&message),
			)
		);
		ExitCode::FAILURE
	};
	let mut args = match parse(args) {
		Ok(args) => args,
		Err(error) => {
			tracing::error!(error = %error, "remote server startup failed");
			errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_serve.serve_2",
					error = stencil_i18n::Arg::display(&error),
				)
			);
			return ExitCode::from(2);
		},
	};
	// A user's own service goes by their relay setting; the system service
	// (root) does not read it.
	let allowed = args.user.then(super::relay::allowed);
	if allowed == Some(false)
		&& let Err(error) = args.keep_off_relay()
	{
		errln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_serve.serve_2",
				error = stencil_i18n::Arg::display(&error),
			)
		);
		errln!("{}", stencil_i18n::tr!("daemon.remote_serve.see_help"));
		return ExitCode::from(2);
	}
	#[cfg(unix)]
	let mode = if args.user {
		user_mode(&args)
	} else {
		system_mode(&args)
	};
	#[cfg(windows)]
	let mode = user_mode(&args);
	let (mode, key_dir) = match mode {
		Ok(mode) => mode,
		Err(error) => return fail(&error),
	};
	// One service per user, its control pipe the lock: held for the
	// service's life, given up before it starts again.
	#[cfg(windows)]
	let mut held = match control::claim() {
		Ok(Some(held)) => held,
		Ok(None) => return fail(&running_already(control::find())),
		Err(error) => {
			return fail(&stencil_i18n::tr!(
				"daemon.remote_serve.service_s_control_pipe",
				error = stencil_i18n::Arg::display(&error),
			));
		},
	};
	let host = match NodeKey::load_or_create(&key_dir, HOST_KEYS) {
		Ok(host) => host,
		Err(error) => {
			return fail(&stencil_i18n::tr!(
				"daemon.remote_serve.host_key_3",
				key_dir = stencil_i18n::Arg::display(&key_dir.display()),
				error = stencil_i18n::Arg::display(&error),
			));
		},
	};
	// Found before any install renames this executable aside.
	let exe = std::env::current_exe()
		.and_then(|exe| exe.canonicalize())
		.ok();
	let takes = exe
		.as_deref()
		.and_then(super::update::updatable)
		.map(|install| {
			if args.user {
				Takes::Build(install)
			} else {
				Takes::Newest(install)
			}
		});
	// After an update restarted the service, the user's daemon of the old
	// build becomes this one in place, every program running on, before
	// the windows reconnect (the system service's logins do it per user).
	// A Windows daemon never upgrades in place.
	#[cfg(unix)]
	if let Mode::User { .. } = mode
		&& let Some(socket) = crate::daemon::socket_path()
		&& let Ok(daemon) = std::os::unix::net::UnixStream::connect(&socket)
	{
		login::upgrade_outdated(daemon);
	}
	let runtime = match tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
	{
		Ok(runtime) => runtime,
		Err(error) => return fail(&error.to_string()),
	};
	let server = Arc::new(Server {
		mode,
		host: identity::hostname(),
		connections: Connections {
			gate:  Gate::new(GateOpts::default()),
			whois: Arc::new(Semaphore::new(MAX_WHOIS)),
		},
		updates: Updates { takes, restart: Restart::default() },
	});
	// A policy that admits nobody is the install's default: say so before
	// the first login is refused (warnings reach standard error too).
	if let Ok(policy) = server.policy()
		&& policy.is_empty()
	{
		let fix = match policy.origin() {
			Origin::File(path) | Origin::Missing(path) => {
				format!("add an [[allow]] rule to {}", path.display())
			},
			Origin::OwnKeys | Origin::Inline => String::from("add an [[allow]] rule"),
		};
		tracing::warn!(policy = %policy.describe(), "every login will be refused: {fix}");
	}
	#[cfg(windows)]
	let pipe = &mut held;
	let served = runtime.block_on(async move {
		#[cfg(unix)]
		let asked = asked_to_stop();
		#[cfg(windows)]
		let asked = asked_to_stop(pipe);
		let asked = match asked {
			Ok(asked) => asked,
			Err(error) => {
				return Err(fail(&stencil_i18n::tr!(
					"daemon.remote_serve.signals",
					error = stencil_i18n::Arg::display(&error),
				)));
			},
		};
		let bound = std::env::var_os(CHALLENGE_ONLY_ENV).is_none();
		let config = match tls::server_config(&host, &profile::tls(IDLE, bound)) {
			Ok(config) => config,
			Err(error) => return Err(fail(&error.to_string())),
		};
		let relay_url = args.relay.relay.as_ref().map(|target| target.url.clone());
		let relaying = args.relay.relay.clone().map(|target| Relaying {
			identity: RelayIdentity::of(&host),
			target,
			proxy: args.relay.proxy.clone(),
			user_agent: Some(user_agent()),
		});
		// A user's own service follows their settings; the system's has none.
		let mut finds = args.punch;
		if args.user && finds.stun_servers.is_none() {
			finds.stun_servers = super::relay::stun_servers(&crate::settings::Settings::load());
		}
		// The link lives as long as the endpoint: until the service stops.
		let punch::Bound { endpoint, link, direct, punch } = match gate::bind_dual_stack(
			config,
			args.listen,
			DEFAULT_PORT,
			relaying,
			Candidates::Interfaces,
			finds,
		) {
			Ok(bound) => bound,
			Err(error) => {
				let unusable = error
					.get_ref()
					.and_then(|inner| inner.downcast_ref::<RelayError>());
				return Err(match (unusable, &relay_url) {
					(Some(why), Some(url)) => fail(&stencil_i18n::tr!(
						"daemon.remote_serve.relay",
						url = stencil_i18n::Arg::display(&url),
						why = stencil_i18n::Arg::display(&why),
					)),
					_ => fail(&listen_failure(args.listen, &error)),
				});
			},
		};
		let bound = endpoint.local_addr().ok();
		let local = bound.map_or_default(|a| a.to_string());
		let port = bound.map_or(DEFAULT_PORT, |a| a.port());
		let id = host.id();
		let mut started = host_key_json(&host);
		started.insert(String::from("listening"), local.clone().into());
		started.insert(String::from("relay"), relay_url.as_ref().map(ToString::to_string).into());
		outln!("{}", serde_json::Value::Object(started));
		let via = match &relay_url {
			Some(url) => format!("relay {url}"),
			None => String::from("no relay"),
		};
		errln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_serve.serve_listening_host_key_endpoint_id",
				local = stencil_i18n::Arg::display(&local),
				fingerprint = stencil_i18n::Arg::display(&host.fingerprint()),
				id = stencil_i18n::Arg::display(&id),
				via = stencil_i18n::Arg::display(&via),
			)
		);
		if let Some(url) = &relay_url {
			errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_serve.serve_clients_connect_udp_here_lan",
					port = stencil_i18n::Arg::display(&port),
					id = stencil_i18n::Arg::display(&id),
					url = stencil_i18n::Arg::display(&url),
				)
			);
		} else {
			errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_serve.serve_clients_need_udp_reachable_here",
					port = stencil_i18n::Arg::display(&port),
				)
			);
		}
		tracing::info!(address = %local, "remote server started");
		if let (Some(link), Some(url)) = (&link, relay_url) {
			tokio::spawn(watch_relay(link.clone(), url));
		}
		let accepting = tokio::spawn(tracing::Instrument::instrument(
			accept_loop(Arc::clone(&server), endpoint.clone(), Some(direct)),
			tracing::debug_span!("remote_accept"),
		));
		// A user's own service whose setting changed starts again, to serve as
		// it says now. An update being installed restarts it by itself.
		let turned = async {
			let (Some(was), Some(exe)) = (allowed, exe) else {
				return std::future::pending().await;
			};
			loop {
				super::relay::changed_from(was).await;
				if !server.updates.restart.busy() {
					return exe;
				}
				// The update's own restart picks the setting up; should it
				// fail, look again.
				server.updates.restart.failed.notified().await;
			}
		};
		let turned = tokio::select! {
			() = asked => None,
			() = server.updates.restart.now.notified() => None,
			exe = turned => Some(exe),
			_ = accepting => return Err(ExitCode::FAILURE),
		};
		tracing::info!("remote server stopping");
		errln!("{}", stencil_i18n::tr!("daemon.remote_serve.serve_stopping"));
		tracing::Instrument::instrument(
			server.connections.gate.stop(&endpoint, gate::STOP_GRACE),
			tracing::debug_span!("remote_stop"),
		)
		.await;
		// After the closes, relayed clients' among them, went out.
		punch.stop();
		if let Some(link) = &link {
			link.stop();
		}
		let updated = server.updates.restart.exe.lock().take();
		Ok(updated
			.map(|exe| {
				let why =
					stencil_i18n::tr!("daemon.remote_serve_update.serve_starting_again_updated_build");
				(exe, why)
			})
			.or_else(|| {
				let why = stencil_i18n::tr!("daemon.remote_serve.relay_changed");
				turned.map(|exe| (exe, why))
			}))
	});
	// The endpoint, the connections and every task go with the runtime
	// (and on Windows the control pipe after them): what starts next finds
	// the port, the socket and the pipe free.
	runtime.shutdown_timeout(gate::STOP_GRACE);
	#[cfg(windows)]
	drop(held);
	match served {
		Ok(Some((exe, why))) => start_again(&exe, &why),
		Ok(None) => ExitCode::SUCCESS,
		Err(code) => code,
	}
}

/// The user service `args` ask for (on Windows the only one): the user's
/// own keys and Tern's config directory, unless the arguments say others.
///
/// # Errors
/// What to print: sharing is off, there is no account, policy or state
/// directory.
fn user_mode(args: &Args) -> Result<(Mode, PathBuf), String> {
	super::ensure_sharing_on()?;
	#[cfg(unix)]
	let no_account = "this user has no password database entry";
	#[cfg(windows)]
	let no_account = "this user has no user name or profile (%USERNAME%, %USERPROFILE%)";
	let account = Account::current().ok_or(no_account)?;
	let (policy, forward) = match &args.access {
		Some(path) => {
			let (policy, switches) = access::load(path)?;
			(policy, switches.forward)
		},
		None => (Policy::own_keys(&account.name), Forward::default()),
	};
	let dir = state_dir(true, args.state_dir.as_deref())
		.ok_or("no config directory for the host key; pass --state-dir DIR")?;
	let keys = UserKeys::new(args.authorized_keys.as_deref(), &account.home, Some(&dir));
	Ok((Mode::User { account, policy, keys, state: dir.clone(), forward }, dir))
}

/// The system service `args` ask for, from its state directory and policy
/// as root alone can change them ([`root_only`]).
///
/// # Errors
/// What to print: not root, or the state directory or policy does not
/// qualify or cannot be read.
#[cfg(unix)]
fn system_mode(args: &Args) -> Result<(Mode, PathBuf), String> {
	if !stencil_os::user::is_root() {
		return Err(String::from(
			"the system service runs as root; pass --user to serve only yourself",
		));
	}
	let dir = state_dir(false, args.state_dir.as_deref())
		.ok_or("no state directory; pass --state-dir DIR")?;
	let access = args
		.access
		.clone()
		.unwrap_or_else(|| dir.join(policy::POLICY_FILE));
	// From here on the resolved paths, which nobody but root can swap.
	let (dir, access) = (root_only(&dir)?, root_only(&access)?);
	access::load(&access)?;
	Ok((Mode::System { access }, dir))
}

/// Why a Windows service cannot start while `found` holds this user's
/// control pipe.
#[cfg(windows)]
fn running_already(found: control::Found) -> String {
	let which = match found {
		control::Found::Serving(pid) => format!(" (pid {pid})"),
		control::Found::Elevated => String::from(" as administrator"),
		control::Found::Nothing => String::new(),
	};
	format!("Tern's remote service runs already{which}: one serves each user")
}

/// Resolves once the service is asked to stop: `SIGTERM` or `SIGINT`.
///
/// # Errors
/// When the signals cannot be watched.
#[cfg(unix)]
fn asked_to_stop() -> io::Result<impl Future<Output = ()>> {
	use tokio::signal::unix::{SignalKind, signal};
	let (mut term, mut int) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
	Ok(async move {
		tokio::select! {
			_ = term.recv() => {},
			_ = int.recv() => {},
		}
	})
}

/// Resolves once the service is asked to stop: through its control pipe
/// (`held`: what `tern remote install` and `tern remote update` do), or by
/// Ctrl+C, Ctrl+Break, its console closing or the machine shutting down.
///
/// # Errors
/// When the console's events cannot be watched.
#[cfg(windows)]
fn asked_to_stop(held: &mut control::Held) -> io::Result<impl Future<Output = ()> + '_> {
	use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};
	let (mut interrupt, mut breaking) = (ctrl_c()?, ctrl_break()?);
	let (mut closing, mut shutting_down) = (ctrl_close()?, ctrl_shutdown()?);
	Ok(async move {
		tokio::select! {
			() = held.stop_asked() => {},
			_ = interrupt.recv() => {},
			_ = breaking.recv() => {},
			_ = closing.recv() => {},
			_ = shutting_down.recv() => {},
		}
	})
}

/// Says each time the service's link to the relay at `url` comes up
/// (`relay link up`), and, when it is not up within [`RELAY_UP`] of the
/// start or of a loss, why not and what to do
/// ([`relay::diag::hint_localized`]). The link keeps redialing either way.
/// Runs until the service stops.
async fn watch_relay(link: RelayLink, url: url::Url) {
	let mut within = RELAY_UP;
	loop {
		let number = match link.wait_welcomed(within).await {
			Ok(number) => number,
			Err(error) => {
				let hint = relay::diag::hint_localized(&error);
				tracing::warn!(relay = %url, error = %error, "relay link not up: {hint}");
				errln!(
					"{}",
					stencil_i18n::tr!(
						"daemon.remote_serve.serve_relay_clients_endpoint_id_reach",
						url = stencil_i18n::Arg::display(&url),
						error = stencil_i18n::Arg::display(&error),
						hint = stencil_i18n::Arg::display(&hint),
					)
				);
				within = Duration::MAX;
				continue;
			},
		};
		tracing::info!(relay = %url, "relay link up");
		errln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_serve.serve_relay_link_up",
				url = stencil_i18n::Arg::display(&url),
			)
		);
		link.wait_down(number).await;
		within = RELAY_UP;
	}
}

/// What [`gate::bind_dual_stack`] failing to bind `listen` (`None`:
/// [`DEFAULT_PORT`] of every address) with `error` says: the UDP port it
/// tried, and for one in use what to do.
fn listen_failure(listen: Option<SocketAddr>, error: &io::Error) -> String {
	let at = listen.map_or_else(|| format!("UDP port {DEFAULT_PORT}"), |addr| format!("UDP {addr}"));
	if error.kind() == io::ErrorKind::AddrInUse {
		format!(
			"listen on {at}: {error}; another program has it (another `tern remote serve`, or the \
			 service `tern remote install` set up): stop it, or listen elsewhere with --listen \
			 ADDR:PORT"
		)
	} else {
		format!("listen on {at}: {error}")
	}
}

/// A log line about `peer`: the operator's on standard error, as the
/// server always printed it, and the same in the log file. Whatever a
/// client supplied is [`sanitize`]d where it goes into `message`; here
/// only control characters are replaced, so a long decision is never cut
/// short.
fn log(peer: &PeerAddr, message: &str) {
	let peer = sanitize(&peer.to_string());
	let message: String = message
		.chars()
		.map(|c| if c.is_control() { '?' } else { c })
		.collect();
	tracing::info!(peer, "{message}");
	errln!(
		"{}",
		stencil_i18n::tr!(
			"daemon.remote_serve.serve_3",
			peer = stencil_i18n::Arg::display(&peer),
			message = stencil_i18n::Arg::display(&message),
		)
	);
}

/// What the service makes of one offered key: whether the user's
/// `authorized_keys` lists it and an `[[allow]]` rule lets it act as them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeyCheck {
	/// Its algorithm (`ssh-ed25519`, …), when known.
	pub algorithm:   Option<String>,
	/// Its `SHA256:` fingerprint (empty when unreadable).
	pub fingerprint: String,
	/// The decision.
	pub verdict:     Verdict,
}

impl KeyCheck {
	/// A key that is not an OpenSSH public key.
	const fn unreadable() -> Self {
		Self { algorithm: None, fingerprint: String::new(), verdict: Verdict::Unreadable }
	}
}

impl fmt::Display for KeyCheck {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		if let Some(algorithm) = &self.algorithm {
			write!(f, "{algorithm} ")?;
		}
		write!(f, "{}: {}", self.fingerprint, self.verdict)
	}
}

/// What became of an offered key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
	/// Not an OpenSSH public key.
	Unreadable,
	/// The client named no user, and no rule names one for this key.
	NoUser,
	/// The user cannot be acted as at all.
	Refused {
		/// The user asked for.
		user:    String,
		/// Why not.
		refusal: Refusal,
	},
	/// One check or both failed.
	Failed {
		/// The user asked for.
		user:       String,
		/// What the user's `authorized_keys` says.
		authorized: Authorized,
		/// Whether an `[[allow]]` rule lets the key act as the user.
		rule:       bool,
	},
	/// Both passed: the key may log in as `user` once it proves itself.
	Passed {
		/// The user.
		user: String,
	},
}

impl fmt::Display for Verdict {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Unreadable => f.write_str("not an OpenSSH public key"),
			Self::NoUser => f.write_str("no user named, and no [[allow]] rule names one for this key"),
			Self::Refused { user, refusal } => {
				write!(f, "cannot act as {}: {refusal}", sanitize(user))
			},
			Self::Failed { user, authorized, rule } => {
				let user = sanitize(user);
				match (authorized, rule) {
					(Authorized::Listed, _) => {
						write!(
							f,
							"listed in authorized_keys, but no [[allow]] rule lets it act as {user}"
						)
					},
					(_, true) => {
						write!(f, "{authorized}, though the policy lets it act as {user}")
					},
					(_, false) => write!(f, "{authorized}, and no [[allow]] rule lets it act as {user}"),
				}
			},
			Self::Passed { user } => write!(f, "may act as {}", sanitize(user)),
		}
	}
}

/// What a user's `authorized_keys` says of a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Authorized {
	/// It lists the key.
	Listed,
	/// The file (this one) does not list it, or only with options Tern
	/// cannot honor.
	Unlisted(PathBuf),
	/// The file does not count: missing, unreadable, or writable by
	/// others (why).
	Unreadable(String),
}

impl fmt::Display for Authorized {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Listed => f.write_str("listed in authorized_keys"),
			Self::Unlisted(path) => write!(
				f,
				"not in {} (lines with options Tern cannot honor, like command= or from=, do not \
				 count)",
				path.display()
			),
			Self::Unreadable(why) => write!(f, "authorized_keys does not count ({why})"),
		}
	}
}

/// Why an identity may not act as a user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
	/// No account has the name (system mode).
	#[cfg(unix)]
	NoAccount,
	/// The name is another spelling of this account's (rules see the
	/// canonical name, so it admits nobody; system mode).
	#[cfg(unix)]
	Alias(String),
	/// User mode serves only this account.
	NotServed(String),
	/// No `[[allow]]` rule lets the identity act as the user.
	NoRule,
}

impl fmt::Display for Refusal {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			#[cfg(unix)]
			Self::NoAccount => f.write_str("no such user"),
			#[cfg(unix)]
			Self::Alias(name) => {
				write!(f, "the name stands for the account {name}; use that spelling")
			},
			Self::NotServed(name) => write!(f, "this service serves only {name}"),
			Self::NoRule => f.write_str("no [[allow]] rule allows it"),
		}
	}
}

/// What system mode makes of each of `keys` (OpenSSH public keys or
/// `SHA256:` fingerprints) wanting to act as `user` (`None`: each key's
/// default) under `policy`: the decision a login would get, without
/// logging in (`tern remote doctor` on the host).
#[cfg(unix)]
pub(super) fn check_keys(policy: &Policy, user: Option<&str>, keys: &[String]) -> Vec<KeyCheck> {
	let mut checker = Checker::new(Accounts::System, policy, user);
	keys
		.iter()
		.map(|text| {
			if text.starts_with("SHA256:") {
				return checker.check(text, None).0;
			}
			match PublicKey::from_openssh(text) {
				Ok(key) => {
					checker
						.check(&proof::ssh::fingerprint(&key), Some(key.algorithm().to_owned()))
						.0
				},
				Err(_) => KeyCheck::unreadable(),
			}
		})
		.collect()
}
