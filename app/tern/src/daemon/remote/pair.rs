//! "Connect from mobile": one-time pairing offers, and the `tern://pair`
//! link that carries one from a host's window to a phone.
//!
//! The host's window mints an offer ([`mint`]): [`SECRET_LEN`] random
//! bytes, good once and for [`LIFETIME`]. Only their SHA-256 is kept, with
//! the expiry and a short id, in [`OFFERS`] in the remote service's state
//! directory: this user's alone (0600 on Unix; on Windows theirs, under
//! the profile's ACL), rewritten atomically (a private temporary file,
//! then a rename) under a lock beside it, the expired pruned and at most
//! [`MAX_OFFERS`] live. The window shows the secret in a
//! [`Link`] as a QR code; the phone's camera opens it in Tern, which pins
//! the host key the link names (no trust-on-first-use question) for its
//! endpoint id and for the host's address on each private network it is on
//! ([`network_addrs`]), saves the host by its endpoint id and connects with
//! the secret in its hello, by whichever of those ways answers first. The
//! user's own service ([`admit`]) takes the offer off the file — once, and
//! only before it expires — and adds the first offered key, which must be
//! an Ed25519 one, to the service's paired keys ([`UserKeys::pair`]), which
//! an SSH server does not read; the usual challenge follows, so the phone
//! still proves it holds that key, and later connections need no secret.

use std::net::SocketAddr;
#[cfg(desktop)]
use std::{
	fmt::Write as _,
	fs::OpenOptions,
	io::{self, Read as _, Write as _},
	path::{Path, PathBuf},
};

use stencil_encoding::base64::{Engine as _, URL_SAFE_NO_PAD};
use stencil_net::NodeId;
#[cfg(desktop)]
use stencil_net::{Interfaces, Network, NodeKey};
#[cfg(desktop)]
use stencil_sshkey::{self as sshkey, PublicKey};

#[cfg(desktop)]
use super::{HOST_KEYS, user_keys::UserKeys};
use super::{HostSpec, spec};

/// The link's scheme (declared in the app's `Info.plist`s).
pub const SCHEME: &str = "tern";
/// The link format's version (`v=`).
const VERSION: &str = "1";
/// The longest link read: well past any real one (~200 bytes), short
/// enough that a hostile one costs nothing.
const MAX_LINK: usize = 1024;
/// The longest host name or user a link may carry.
const MAX_NAME: usize = 64;
/// The link's fields given once, in [`Link::parse`]'s order.
const FIELDS: [&str; 8] = ["v", "id", "fp", "name", "user", "key", "exp", "addr"];
/// The field each address past the first goes in, once per address: Terns
/// that read only `addr` skip it (a second `addr` would fail their parse).
const ALT: &str = "alt";
/// The most addresses a link may give.
const MAX_ADDRS: usize = 4;
/// A secret's size in bytes.
pub const SECRET_LEN: usize = 32;
/// How long an offer lasts, in seconds.
pub const LIFETIME: i64 = 10 * 60;
/// The offers file in the service's state directory.
pub const OFFERS: &str = "pair_offers";
/// Offers kept live at once: minting another drops the oldest.
#[cfg(desktop)]
const MAX_OFFERS: usize = 4;
/// The largest offers file read.
#[cfg(desktop)]
const MAX_OFFERS_FILE: u64 = 16 << 10;

/// A "Connect from mobile" link.
///
/// The form: `tern://pair?v=1&id=<endpoint id>`
/// `&fp=<SHA256:…>&name=<host>&user=<user>&key=<secret>`
/// `[&exp=<unix seconds>][&addr=<ip:port>[&alt=<ip:port>…]]`
/// (query values form-encoded; the id in base32).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
	/// The host's endpoint id (its host key's).
	pub id:          NodeId,
	/// The host key's `SHA256:` fingerprint (the id's, checked).
	pub fingerprint: String,
	/// What the host calls itself (its saved name on the phone).
	pub name:        String,
	/// The user to act as there.
	pub user:        String,
	/// The one-time secret, base64url without padding.
	pub secret:      String,
	/// When the code stops working (Unix seconds), when the link says; an
	/// unreadable `exp` reads as absent (it only informs the phone).
	pub expires:     Option<i64>,
	/// Where else the host is reached: its address and service port on each
	/// private network it is on, best first (the first in `addr`, the rest
	/// in [`ALT`]).
	pub addrs:       Vec<SocketAddr>,
}

/// Why a link is not a pairing link Tern takes.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
	/// Not `tern://pair?…`.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.pairing_link"))]
	NotPair,
	/// Longer than [`MAX_LINK`].
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.link_too_long"))]
	TooLong,
	/// A version this Tern does not know.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.link_newer"))]
	Version,
	/// A field it needs is missing.
	#[error("{}", stencil_i18n::tr!(
		"daemon.remote_pair.link_has_no",
		value_1 = stencil_i18n::Arg::display(&_0),
	))]
	Missing(&'static str),
	/// A field given twice.
	#[error("{}", stencil_i18n::tr!(
		"daemon.remote_pair.link_gives_twice",
		value_1 = stencil_i18n::Arg::display(&_0),
	))]
	Twice(String),
	/// The endpoint id is not one.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.link_s_host_id_valid"))]
	BadId,
	/// The fingerprint is not the endpoint id's.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.link_s_fingerprint_does_match_host"))]
	Fingerprint,
	/// A blank, overlong or unprintable host name.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.link_s_host_name_valid"))]
	BadName,
	/// A user name that is not one.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.link_s_user_valid"))]
	BadUser,
	/// A secret that is not [`SECRET_LEN`] bytes of base64url.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.link_s_code_valid"))]
	BadSecret,
	/// An address that is not `ip:port`, or more than [`MAX_ADDRS`].
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.link_s_address_valid"))]
	BadAddr,
}

/// Whether `url` is meant as a pairing link (whatever is wrong with it):
/// `tern://pair` in any case, with or without a query.
pub fn is_pair_link(url: &str) -> bool {
	let url = url.trim();
	url.get(..SCHEME.len() + 7)
		.is_some_and(|head| head.eq_ignore_ascii_case("tern://pair"))
		&& matches!(url.as_bytes().get(SCHEME.len() + 7), None | Some(b'?' | b'/'))
}

impl Link {
	/// Reads a pairing link.
	///
	/// # Errors
	/// [`LinkError`] for anything but a well-formed `tern://pair` link of
	/// [`VERSION`] (unknown fields are skipped).
	pub fn parse(url: &str) -> Result<Self, LinkError> {
		let url = url.trim();
		if url.len() > MAX_LINK {
			return Err(LinkError::TooLong);
		}
		if !is_pair_link(url) {
			return Err(LinkError::NotPair);
		}
		let parsed = url::Url::parse(url).map_err(|_| LinkError::NotPair)?;
		if !parsed.scheme().eq_ignore_ascii_case(SCHEME)
			|| !parsed
				.host_str()
				.is_some_and(|h| h.eq_ignore_ascii_case("pair"))
		{
			return Err(LinkError::NotPair);
		}
		let mut fields: [Option<String>; 8] = Default::default();
		let mut alts = Vec::new();
		for (key, value) in parsed.query_pairs() {
			if key == ALT {
				alts.push(value.into_owned());
				continue;
			}
			let Some(at) = FIELDS.iter().position(|name| *name == key) else {
				continue;
			};
			if fields[at].is_some() {
				return Err(LinkError::Twice(FIELDS[at].to_owned()));
			}
			fields[at] = Some(value.into_owned());
		}
		let [v, id, fp, name, user, key, exp, addr] = fields;
		if v.ok_or(LinkError::Missing("version"))? != VERSION {
			return Err(LinkError::Version);
		}
		let id = id.ok_or(LinkError::Missing("host id"))?;
		if !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
			return Err(LinkError::BadId);
		}
		let id = id
			.parse::<HostSpec>()
			.ok()
			.and_then(|spec| spec.endpoint_id())
			.ok_or(LinkError::BadId)?;
		let fingerprint = fp.ok_or(LinkError::Missing("fingerprint"))?;
		if fingerprint != id.fingerprint() {
			return Err(LinkError::Fingerprint);
		}
		let name = name.ok_or(LinkError::Missing("host name"))?;
		let name = name.trim();
		if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
			return Err(LinkError::BadName);
		}
		let user = user.ok_or(LinkError::Missing("user"))?;
		// Inner spaces are allowed: Windows account names may have them.
		if user.is_empty()
			|| user.len() > MAX_NAME
			|| user.starts_with('-')
			|| user.trim() != user
			|| user.chars().any(|c| {
				c.is_control() || (c.is_whitespace() && c != ' ') || matches!(c, '@' | ':' | '/')
			}) {
			return Err(LinkError::BadUser);
		}
		let secret = key.ok_or(LinkError::Missing("code"))?;
		if decode_secret(&secret).is_none() {
			return Err(LinkError::BadSecret);
		}
		if usize::from(addr.is_some()) + alts.len() > MAX_ADDRS {
			return Err(LinkError::BadAddr);
		}
		let addrs = addr
			.into_iter()
			.chain(alts)
			.map(|a| a.parse::<SocketAddr>().map_err(|_| LinkError::BadAddr))
			.collect::<Result<_, _>>()?;
		let expires = exp.and_then(|e| e.parse::<i64>().ok());
		Ok(Self { id, fingerprint, name: name.to_owned(), user, secret, expires, addrs })
	}

	/// The link as text (what the QR code encodes).
	pub fn to_url(&self) -> String {
		let mut query = url::form_urlencoded::Serializer::new(String::new());
		query
			.append_pair("v", VERSION)
			.append_pair("id", &self.id.to_base32())
			.append_pair("fp", &self.fingerprint)
			.append_pair("name", &self.name)
			.append_pair("user", &self.user)
			.append_pair("key", &self.secret);
		if let Some(expires) = self.expires {
			query.append_pair("exp", &expires.to_string());
		}
		let mut addrs = self.addrs.iter();
		if let Some(addr) = addrs.next() {
			query.append_pair("addr", &addr.to_string());
		}
		for addr in addrs {
			query.append_pair(ALT, &addr.to_string());
		}
		format!("{SCHEME}://pair?{}", query.finish())
	}

	/// The host as reached by its endpoint id, acting as [`Self::user`].
	pub fn spec(&self) -> HostSpec {
		HostSpec {
			host: self.id.to_string(),
			port: spec::DEFAULT_PORT,
			user: Some(self.user.clone()),
		}
	}

	/// The host as reached at each of [`Self::addrs`], acting as
	/// [`Self::user`].
	pub fn addr_specs(&self) -> impl Iterator<Item = HostSpec> + '_ {
		self.addrs.iter().map(|addr| HostSpec {
			host: addr.ip().to_canonical().to_string(),
			port: addr.port(),
			user: Some(self.user.clone()),
		})
	}
}

/// The bytes of base64url `secret`, when they are a secret's.
fn decode_secret(secret: &str) -> Option<[u8; SECRET_LEN]> {
	let bytes = URL_SAFE_NO_PAD.decode(secret).ok()?;
	bytes.as_array().copied()
}

/// SHA-256 of `bytes`.
#[cfg(desktop)]
fn digest(bytes: &[u8]) -> [u8; 32] {
	use sha2::Digest as _;
	let mut out = [0; 32];
	out.copy_from_slice(&sha2::Sha256::digest(bytes));
	out
}

/// Whether `a` and `b` are equal, in time independent of where they
/// differ.
#[cfg(desktop)]
fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
	a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A live offer as the window holds it: the secret is never written down.
#[cfg(desktop)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
	/// Its short id in the offers file.
	pub id:      String,
	/// The secret, base64url ([`Link::secret`]).
	pub secret:  String,
	/// When it expires (Unix seconds).
	pub expires: i64,
}

/// One line of the offers file: `id sha256-hex expires`.
#[cfg(desktop)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
	/// The offer's id.
	id:      String,
	/// The secret's SHA-256.
	hash:    [u8; 32],
	/// When it expires (Unix seconds).
	expires: i64,
}

/// The offers in `text`; malformed lines are skipped.
#[cfg(desktop)]
fn entries(text: &str) -> Vec<Entry> {
	text
		.lines()
		.filter_map(|line| {
			let mut words = line.split_whitespace();
			let id = words.next()?.to_owned();
			let hash = stencil_encoding::hex::decode_array(words.next()?.as_bytes())?;
			let expires = words.next()?.parse().ok()?;
			Some(Entry { id, hash, expires })
		})
		.collect()
}

/// The offers file in `dir`, as long as it is this user's alone; empty
/// when missing, too big or not to be trusted.
#[cfg(desktop)]
fn read(dir: &Path) -> Vec<Entry> {
	let Ok(file) = stencil_os::fs::open_no_follow(&dir.join(OFFERS), OpenOptions::new().read(true))
	else {
		return Vec::new();
	};
	if !private(&file).unwrap_or(false) {
		tracing::warn!(dir = %dir.display(), "ignoring pairing offers others could read or write");
		return Vec::new();
	}
	let mut text = String::new();
	if file
		.take(MAX_OFFERS_FILE)
		.read_to_string(&mut text)
		.is_err()
	{
		return Vec::new();
	}
	entries(&text)
}

/// Whether the offers `file` is a regular file this user's alone: theirs
/// and closed to group and others (0600).
///
/// # Errors
/// When its metadata cannot be read.
#[cfg(all(unix, hosts))]
fn private(file: &std::fs::File) -> io::Result<bool> {
	use std::os::unix::fs::MetadataExt as _;
	let meta = file.metadata()?;
	Ok(meta.is_file() && meta.uid() == stencil_os::user::uid() && meta.mode() & 0o077 == 0)
}

/// Whether the offers `file` is a regular file this user's alone: theirs
/// (the state directory's inherited ACL keeps others out, as
/// [`stencil_os::fs::private_files`] relies on).
///
/// # Errors
/// When its metadata or owner cannot be read.
#[cfg(windows)]
fn private(file: &std::fs::File) -> io::Result<bool> {
	Ok(file.metadata()?.is_file() && stencil_os::fs::owned_by_me(file)?)
}

/// How long [`lock`] waits for another holder (briefly in tests, which hold
/// a lock on purpose).
#[cfg(desktop)]
const LOCK_WAIT: std::time::Duration = if cfg!(test) {
	std::time::Duration::from_millis(200)
} else {
	std::time::Duration::from_secs(2)
};

/// Locks the file `name` in `dir` (made if missing) for a change to it,
/// against other threads and processes, until the returned file is dropped.
/// The lock is on a file beside it, so readers never wait.
///
/// # Errors
/// When another holder keeps it for [`LOCK_WAIT`], or it cannot be made.
#[cfg(desktop)]
pub(super) fn lock(dir: &Path, name: &str) -> io::Result<std::fs::File> {
	use stencil_os::fs::{open_no_follow, private_files};
	stencil_os::fs::private_dirs().recursive(true).create(dir)?;
	let path = dir.join(format!(".{name}.lock"));
	let lock = open_no_follow(
		&path,
		private_files()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false),
	)?;
	let deadline = std::time::Instant::now() + LOCK_WAIT;
	loop {
		match lock.try_lock() {
			Ok(()) => return Ok(lock),
			Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
				std::thread::sleep(std::time::Duration::from_millis(20));
			},
			Err(std::fs::TryLockError::WouldBlock) => {
				return Err(io::Error::new(
					io::ErrorKind::WouldBlock,
					format!("Cannot lock {}: another process holds it", path.display()),
				));
			},
			Err(std::fs::TryLockError::Error(error)) => {
				return Err(io::Error::new(
					error.kind(),
					format!("Cannot lock {}: {error}", path.display()),
				));
			},
		}
	}
}

/// Rewrites the offers file in `dir` with what `change` makes of its
/// live offers (expired ones dropped first), holding its lock throughout;
/// returns what `change` returned.
#[cfg(desktop)]
fn rewrite<T>(dir: &Path, now: i64, change: impl FnOnce(&mut Vec<Entry>) -> T) -> io::Result<T> {
	use stencil_os::fs::{open_no_follow, private_files};
	let _held = lock(dir, OFFERS)?;
	let mut live: Vec<Entry> = read(dir).into_iter().filter(|e| e.expires > now).collect();
	let out = change(&mut live);
	let text = live.iter().fold(String::new(), |mut text, e| {
		let _ = writeln!(text, "{} {} {}", e.id, stencil_encoding::hex::encode(&e.hash), e.expires);
		text
	});
	let mut nonce = [0; 8];
	getrandom::fill(&mut nonce).map_err(io::Error::other)?;
	let tmp = dir.join(format!(".{OFFERS}.{:016x}.tmp", u64::from_ne_bytes(nonce)));
	let written = (|| {
		let mut file = open_no_follow(&tmp, private_files().write(true).create_new(true))?;
		file.write_all(text.as_bytes())?;
		file.sync_all()?;
		std::fs::rename(&tmp, dir.join(OFFERS))
	})();
	if written.is_err() {
		let _ = std::fs::remove_file(&tmp);
	}
	written.map(|()| out)
}

/// Mints an offer in `dir` good for [`LIFETIME`] from `now` (Unix
/// seconds): the window's "Connect from mobile" code.
///
/// # Errors
/// When there is no randomness or the file cannot be written.
#[cfg(desktop)]
pub fn mint(dir: &Path, now: i64) -> io::Result<Offer> {
	let mut secret = [0; SECRET_LEN];
	getrandom::fill(&mut secret).map_err(io::Error::other)?;
	let mut tag = [0; 4];
	getrandom::fill(&mut tag).map_err(io::Error::other)?;
	let id = stencil_encoding::hex::encode(&tag);
	let expires = now + LIFETIME;
	let entry = Entry { id: id.clone(), hash: digest(&secret), expires };
	rewrite(dir, now, |live| {
		live.push(entry);
		let over = live.len().saturating_sub(MAX_OFFERS);
		live.drain(..over);
	})?;
	Ok(Offer { id, secret: URL_SAFE_NO_PAD.encode(secret), expires })
}

/// Whether offer `id` in `dir` is still waiting at `now`: neither used
/// nor expired nor revoked (the window's sheet polls it).
#[cfg(desktop)]
pub fn pending(dir: &Path, id: &str, now: i64) -> bool {
	read(dir).iter().any(|e| e.id == id && e.expires > now)
}

/// Withdraws offer `id` from `dir` (a new code replaces it, or the sheet
/// closed).
///
/// # Errors
/// When the file cannot be written.
#[cfg(desktop)]
pub fn revoke(dir: &Path, id: &str, now: i64) -> io::Result<()> {
	rewrite(dir, now, |live| live.retain(|e| e.id != id))
}

/// Takes the live offer whose secret is `secret` (base64url) off the file
/// in `dir`: `true` once for a secret minted there and not yet expired at
/// `now`, `false` ever after. Every live offer is compared, in constant
/// time.
///
/// # Errors
/// When the file cannot be written.
#[cfg(desktop)]
fn consume(dir: &Path, secret: &str, now: i64) -> io::Result<bool> {
	let Some(bytes) = decode_secret(secret) else {
		return Ok(false);
	};
	let hash = digest(&bytes);
	rewrite(dir, now, |live| {
		let mut found = None;
		for (at, entry) in live.iter().enumerate() {
			if same(&entry.hash, &hash) {
				found = Some(at);
			}
		}
		found.map(|at| live.remove(at)).is_some()
	})
}

/// Why a pairing attempt admitted no key (the service's log; the peer
/// hears the usual denial).
#[cfg(desktop)]
#[derive(Debug, thiserror::Error)]
pub(super) enum PairError {
	/// The hello offered no key.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.no_key_offered"))]
	NoKey,
	/// The first offered key does not parse.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.offered_key_unreadable"))]
	Unreadable,
	/// The first offered key is not an Ed25519 one.
	#[error("{}", stencil_i18n::tr!(
		"daemon.remote_pair.offered_key_ssh_ed25519",
		value_1 = stencil_i18n::Arg::display(&_0),
	))]
	NotEd25519(String),
	/// No live offer has that secret: expired, used, revoked or never made.
	#[error("{}", stencil_i18n::tr!("daemon.remote_pair.no_live_pairing_offer_has_code"))]
	NoOffer,
	/// The offers file or the paired keys could not be written.
	#[error("{0}")]
	Io(#[from] io::Error),
}

/// A pairing hello's secret and keys, at a user's own service whose state
/// is in `dir`: consumes the offer, then authorizes `key` (the first
/// offered, an Ed25519 one) in `keys`, commented with the day `today`.
/// Returns the key and whether it was added (it may have been listed
/// already). Blocks.
///
/// # Errors
/// [`PairError`].
#[cfg(desktop)]
pub(super) fn admit(
	dir: &Path,
	secret: &str,
	key: Option<&str>,
	keys: &UserKeys,
	now: i64,
	today: &str,
) -> Result<(PublicKey, bool), PairError> {
	let key =
		PublicKey::from_openssh(key.ok_or(PairError::NoKey)?).map_err(|_| PairError::Unreadable)?;
	if !matches!(key.key(), sshkey::Key::Ed25519(_)) {
		return Err(PairError::NotEd25519(key.algorithm().to_owned()));
	}
	if !consume(dir, secret, now)? {
		return Err(PairError::NoOffer);
	}
	let added = keys.pair(&key, today)?;
	Ok((key, added))
}

/// The directory this user's own service keeps its state in (the host key,
/// the offers): the installed service's `--state-dir`, else the default.
#[cfg(desktop)]
pub fn service_dir() -> Option<PathBuf> {
	let flag = super::install::installed(true).and_then(|s| s.state_dir);
	super::serve::state_dir(true, flag.as_deref())
}

/// This host as a link names it: the endpoint id and fingerprint of the
/// host key in `dir` (made if there is none, as the service would).
///
/// # Errors
/// When the key cannot be read or made.
#[cfg(desktop)]
pub fn host_key(dir: &Path) -> io::Result<(NodeId, String)> {
	let key = NodeKey::load_or_create(dir, HOST_KEYS)?;
	Ok((key.id(), key.fingerprint().to_owned()))
}

/// The link fields a fixed seed gives: an endpoint id and its
/// fingerprint for screenshots, which must not depend on the machine.
pub fn sample_host() -> (NodeId, String) {
	let id = NodeId::from_seed(&[7; 32]);
	(id, id.fingerprint())
}

/// This host's address on each private network it is on (Tailscale, then
/// Cloudflare Mesh), with the service's port: where a phone on the same
/// network reaches it when the endpoint id does not get through.
#[cfg(desktop)]
pub fn network_addrs() -> Vec<SocketAddr> {
	let interfaces = Interfaces::current();
	Network::ALL
		.into_iter()
		.filter_map(|network| interfaces.addresses(network).next())
		.map(|ip| SocketAddr::new(ip, spec::DEFAULT_PORT))
		.collect()
}

/// Whether this user's own service is installed and running (and sharing
/// sessions is on), so a code can be scanned now. Blocks (asks the
/// service manager).
#[cfg(desktop)]
pub fn remote_access_on() -> bool {
	crate::settings::Settings::load().share_sessions
		&& super::install::installed(true).is_some_and(|s| s.user)
		&& super::install::user_running()
}

/// "Allow connections from your devices": installs this user's own service
/// as `tern remote install --user` does and starts it. Blocks.
///
/// # Errors
/// What went wrong, for people.
#[cfg(desktop)]
pub fn allow_connections() -> Result<(), String> {
	super::install::enable_user()
}

/// Restarts this user's remote service when it runs an outdated build.
///
/// Has this user's own service run the installed build before a code is
/// shown: one still running a build an update replaced (from before
/// Connect from mobile, it ignores the code and refuses the phone) starts
/// again as the new one. A failure is logged; the code shows all the same.
/// Blocks.
#[cfg(desktop)]
pub fn restart_replaced_service() {
	match super::install::restart_replaced_user() {
		Ok(true) => tracing::info!("restarted the remote service as the installed build"),
		Ok(false) => {},
		Err(error) => tracing::warn!(error = %error, "cannot restart the outdated remote service"),
	}
}

/// A fresh offer in `dir`, minted at `now` (Unix seconds), and the link
/// that carries it: the code "Connect from mobile" and `tern remote pair`
/// show. Blocks.
///
/// # Errors
/// The host key or the offers file cannot be read or written, or this
/// user has no name; for people.
#[cfg(desktop)]
pub fn code(dir: &Path, now: i64) -> Result<(Link, Offer), String> {
	let (id, fingerprint) = host_key(dir).map_err(|e| {
		stencil_i18n::tr!("files_carly.pair_sheet.the_host_key_e", e = stencil_i18n::Arg::display(&e))
	})?;
	let offer = mint(dir, now).map_err(|e| {
		stencil_i18n::tr!(
			"files_carly.pair_sheet.the_pairing_code_e",
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	let unknown = if cfg!(windows) {
		stencil_i18n::tr!("files_carly.pair_sheet.this_user_s_name_is_unknown_username_is_not_set")
	} else {
		stencil_i18n::tr!("files_carly.pair_sheet.this_user_has_no_password_database_entry")
	};
	let user = stencil_os::user::Account::current()
		.map(|a| a.name)
		.ok_or(unknown)?;
	let link = Link {
		id,
		fingerprint,
		name: crate::daemon::identity::hostname(),
		user,
		secret: offer.secret.clone(),
		expires: Some(offer.expires),
		addrs: network_addrs(),
	};
	Ok((link, offer))
}

/// `tern remote pair`: "Connect from mobile" for a computer without a
/// window (a server reached over SSH, a host serving `tern web serve`).
/// Prints a fresh code's link, after its QR code when standard output is a
/// terminal, for the phone's camera or **Scan the code**. This user's own
/// service admits the phone, so it must run and share sessions.
#[cfg(desktop)]
pub(super) fn main(args: &[String]) -> std::process::ExitCode {
	use std::process::ExitCode;

	use stencil_trace::{errln, outln};
	if !args.is_empty() {
		errln!("{}", stencil_i18n::tr!("daemon.remote_pair.usage"));
		return ExitCode::from(2);
	}
	if !crate::settings::Settings::load().share_sessions {
		errln!("{}", stencil_i18n::tr!("daemon.remote_pair.sharing_off"));
		return ExitCode::FAILURE;
	}
	if !super::install::user_running() {
		errln!("{}", stencil_i18n::tr!("daemon.remote_pair.no_service"));
		return ExitCode::FAILURE;
	}
	restart_replaced_service();
	let Some(dir) = service_dir() else {
		errln!(
			"{}",
			stencil_i18n::tr!("files_carly.pair_sheet.there_is_no_config_directory_for_tern_s_state")
		);
		return ExitCode::FAILURE;
	};
	let (link, _) = match code(&dir, jiff::Timestamp::now().as_second()) {
		Ok(code) => code,
		Err(why) => {
			errln!("{why}");
			return ExitCode::FAILURE;
		},
	};
	let url = link.to_url();
	if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
		// The link alone still pairs: opened on the phone, or typed there.
		match qrcodegen::QrCode::encode_text(&url, qrcodegen::QrCodeEcc::Medium) {
			Ok(qr) => outln!("{}", terminal_qr(&qr)),
			Err(error) => tracing::warn!(error = ?error, "the pairing link fits no QR code"),
		}
	}
	outln!("{url}");
	outln!(
		"{}",
		stencil_i18n::tr!(
			"daemon.remote_pair.scan",
			name = stencil_i18n::Arg::display(&link.name),
			minutes = LIFETIME / 60,
		)
	);
	ExitCode::SUCCESS
}

/// QR code `qr` in half blocks (two modules a row of text), dark on light
/// whatever the terminal's colors, inside the quiet zone scanners need.
#[cfg(desktop)]
fn terminal_qr(qr: &qrcodegen::QrCode) -> String {
	/// Light modules around the code.
	const QUIET: i32 = 4;
	let span = -QUIET..qr.size() + QUIET;
	let mut out = String::new();
	// Out of bounds, `get_module` reads light: the quiet zone.
	for y in span.clone().step_by(2) {
		// Black on bright white.
		out.push_str("\x1b[30;107m");
		out.extend(
			span
				.clone()
				.map(|x| match (qr.get_module(x, y), qr.get_module(x, y + 1)) {
					(true, true) => '█',
					(true, false) => '▀',
					(false, true) => '▄',
					(false, false) => ' ',
				}),
		);
		out.push_str("\x1b[0m\n");
	}
	out.pop();
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A link to the sample host.
	fn link() -> Link {
		let (id, fingerprint) = sample_host();
		Link {
			id,
			fingerprint,
			name: String::from("Can's MacBook Pro"),
			user: String::from("can"),
			secret: URL_SAFE_NO_PAD.encode([9; SECRET_LEN]),
			expires: None,
			addrs: vec![
				SocketAddr::from(([100, 64, 1, 2], 8376)),
				SocketAddr::from(([100, 96, 3, 4], 8376)),
			],
		}
	}

	#[test]
	fn links_round_trip_and_name_the_host_by_endpoint_id() {
		let link = link();
		let url = link.to_url();
		assert!(url.starts_with("tern://pair?v=1&id="), "{url}");
		assert!(url.len() < 300, "short enough for a small QR code: {url}");
		assert!(is_pair_link(&url));
		assert_eq!(Link::parse(&url), Ok(link.clone()));
		assert_eq!(link.spec().endpoint_id(), Some(link.id));
		assert_eq!(link.spec().user.as_deref(), Some("can"));
		// A host from before hybrid keys, by its legacy id.
		let legacy = NodeId::legacy_from_seed(&[7; 32]);
		let old = Link { id: legacy, fingerprint: legacy.fingerprint(), ..link.clone() };
		assert_eq!(Link::parse(&old.to_url()), Ok(old));
		let specs: Vec<String> = link.addr_specs().map(|s| s.to_string()).collect();
		assert_eq!(specs, ["can@100.64.1.2", "can@100.96.3.4"]);
		// Terns that read one `addr` (and fail on two) still read the link.
		assert_eq!(url.matches("addr=").count(), 1, "{url}");
		let first = Link { addrs: link.addrs[..1].to_vec(), ..link.clone() };
		assert_eq!(Link::parse(&url.replace("&alt=100.96.3.4%3A8376", "")), Ok(first));
		// No address: none tried.
		let bare = Link { addrs: Vec::new(), ..link };
		assert_eq!(Link::parse(&bare.to_url()), Ok(bare.clone()));
		assert_eq!(bare.addr_specs().next(), None);
		// Unknown fields are skipped; hex ids are read too.
		let hex = bare
			.to_url()
			.replace(&format!("id={}", bare.id.to_base32()), &format!("id={}&later=1", bare.id));
		assert_eq!(Link::parse(&hex), Ok(bare));
	}

	/// A link that says when its code expires keeps it through a round
	/// trip; one without it (an older Tern's) still reads, and an
	/// unreadable expiry reads as none.
	#[test]
	fn a_links_expiry_round_trips_and_is_optional() {
		let timed = Link { expires: Some(1_800_000_600), ..link() };
		let url = timed.to_url();
		assert!(url.contains("&exp=1800000600"), "{url}");
		assert_eq!(Link::parse(&url), Ok(timed.clone()));
		let older = Link::parse(&link().to_url()).expect("a link without exp reads");
		assert_eq!(older.expires, None);
		let garbled = Link::parse(&url.replace("exp=1800000600", "exp=soon"));
		assert_eq!(garbled, Ok(Link { expires: None, ..timed }));
	}

	#[test]
	fn malformed_and_oversized_links_are_refused() {
		let good = link().to_url();
		let swap = |from: &str, to: &str| good.replace(from, to);
		assert_eq!(Link::parse("https://pair?v=1"), Err(LinkError::NotPair));
		assert_eq!(Link::parse("tern://open?v=1"), Err(LinkError::NotPair));
		assert!(!is_pair_link("tern://pairing?v=1"));
		assert_eq!(
			Link::parse(&format!("{good}&x={}", "a".repeat(MAX_LINK))),
			Err(LinkError::TooLong)
		);
		assert_eq!(Link::parse(&swap("v=1", "v=2")), Err(LinkError::Version));
		assert_eq!(Link::parse(&format!("{good}&v=1")), Err(LinkError::Twice(String::from("v"))));
		assert_eq!(Link::parse(&swap("&user=can", "")), Err(LinkError::Missing("user")));
		let id = link().id.to_base32();
		assert_eq!(Link::parse(&swap(&id, &id[..51])), Err(LinkError::BadId));
		assert_eq!(Link::parse(&swap(&id, &format!("me@{id}"))), Err(LinkError::BadId));
		// A fingerprint that is not the id's: someone else's key.
		let fp: String =
			url::form_urlencoded::byte_serialize(link().fingerprint.as_bytes()).collect();
		assert_eq!(Link::parse(&swap(&fp, "SHA256%3Aother")), Err(LinkError::Fingerprint));
		assert_eq!(Link::parse(&swap("name=Can", "name=Ca%07n")), Err(LinkError::BadName));
		let blank = swap("name=Can%27s+MacBook+Pro", "name=+");
		assert_eq!(Link::parse(&blank), Err(LinkError::BadName));
		assert_eq!(Link::parse(&swap("user=can", "user=-oProxy")), Err(LinkError::BadUser));
		assert_eq!(Link::parse(&swap("user=can", "user=a%40b")), Err(LinkError::BadUser));
		assert_eq!(Link::parse(&swap("user=can", "user=+a")), Err(LinkError::BadUser));
		assert_eq!(
			Link::parse(&swap("user=can", "user=Gerrit+Bergsma")).map(|l| l.user),
			Ok("Gerrit Bergsma".to_owned()),
			"a Windows account name may have a space"
		);
		let secret = link().secret;
		assert_eq!(Link::parse(&swap(&secret, &secret[..20])), Err(LinkError::BadSecret));
		assert_eq!(Link::parse(&swap("100.64.1.2%3A8376", "nowhere")), Err(LinkError::BadAddr));
		assert_eq!(Link::parse(&swap("100.96.3.4%3A8376", "nowhere")), Err(LinkError::BadAddr));
		let crowded = format!("{good}{}", "&alt=10.0.0.1%3A8376".repeat(MAX_ADDRS - 1));
		assert_eq!(Link::parse(&crowded), Err(LinkError::BadAddr));
	}

	#[cfg(desktop)]
	#[test]
	fn a_held_offers_lock_fails_within_the_bound() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join(format!(".{OFFERS}.lock"));
		let held = std::fs::File::create(&path).expect("create");
		held.lock().expect("lock");
		let start = std::time::Instant::now();
		let error = mint(dir.path(), 1_800_000_000).expect_err("the lock is held");
		assert!(start.elapsed() < LOCK_WAIT + std::time::Duration::from_secs(1));
		assert!(error.to_string().contains(&path.display().to_string()), "{error}");
		drop(held);
		mint(dir.path(), 1_800_000_000).expect("free again");
	}

	#[cfg(desktop)]
	#[test]
	fn an_offer_is_used_once_before_it_expires() {
		let dir = tempfile::tempdir().expect("tmp");
		let now = 1_800_000_000;
		let offer = mint(dir.path(), now).expect("mint");
		assert_eq!(offer.expires, now + LIFETIME);
		assert!(pending(dir.path(), &offer.id, now));
		// The file holds no secret, and only this user may read it.
		let text = std::fs::read_to_string(dir.path().join(OFFERS)).expect("read");
		assert!(!text.contains(&offer.secret));
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt as _;
			let mode = std::fs::metadata(dir.path().join(OFFERS))
				.expect("meta")
				.permissions()
				.mode();
			assert_eq!(mode & 0o777, 0o600);
		}
		let wrong = URL_SAFE_NO_PAD.encode([1; SECRET_LEN]);
		assert!(!consume(dir.path(), &wrong, now).expect("consume"), "a wrong code");
		assert!(!consume(dir.path(), "not base64!", now).expect("consume"), "junk");
		assert!(consume(dir.path(), &offer.secret, now + 1).expect("consume"));
		assert!(!pending(dir.path(), &offer.id, now + 1), "the sheet sees it used");
		assert!(!consume(dir.path(), &offer.secret, now + 2).expect("consume"), "used once");
		// Expired: refused, and pruned.
		let late = mint(dir.path(), now).expect("mint");
		assert!(!pending(dir.path(), &late.id, now + LIFETIME));
		assert!(!consume(dir.path(), &late.secret, now + LIFETIME).expect("consume"));
		// Revoked: refused.
		let revoked = mint(dir.path(), now).expect("mint");
		revoke(dir.path(), &revoked.id, now).expect("revoke");
		assert!(!consume(dir.path(), &revoked.secret, now).expect("consume"));
		// Only a few live at once: the oldest goes.
		let many: Vec<Offer> = (0..=MAX_OFFERS)
			.map(|_| mint(dir.path(), now).expect("mint"))
			.collect();
		assert!(!pending(dir.path(), &many[0].id, now));
		assert!(many[1..].iter().all(|o| pending(dir.path(), &o.id, now)));
	}

	#[cfg(desktop)]
	#[test]
	fn an_offer_admits_one_ed25519_key_and_no_other_kind_spends_it() {
		let dir = tempfile::tempdir().expect("tmp");
		let offers = dir.path().join("state");
		let keys = UserKeys::new(None, dir.path(), Some(&offers));
		let mut blob = Vec::new();
		stencil_sshkey::put_string(&mut blob, b"ssh-dss");
		stencil_sshkey::put_string(&mut blob, b"not a key Tern takes");
		let dsa = PublicKey::from_blob(&blob).expect("key");
		assert!(keys.pair(&dsa, "2026-10-12").is_err());
		let offer = mint(&offers, 100).expect("mint");
		let refused = admit(&offers, &offer.secret, Some(&dsa.to_openssh()), &keys, 100, "d");
		assert!(matches!(refused, Err(PairError::NotEd25519(_))), "{refused:?}");
		assert!(pending(&offers, &offer.id, 100), "the code is still good");
		let other = stencil_sshkey::PrivateKey::ed25519("").expect("key");
		let line = other.public().to_openssh();
		let (key, added) =
			admit(&offers, &offer.secret, Some(&line), &keys, 101, "2026-10-12").expect("admit");
		assert!(added && key.blob() == other.public().blob());
		assert!(matches!(
			admit(&offers, &offer.secret, Some(&line), &keys, 102, "2026-10-12"),
			Err(PairError::NoOffer)
		));
	}
}
