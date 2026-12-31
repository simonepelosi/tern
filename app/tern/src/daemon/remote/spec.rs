//! Naming a remote host (`user@host:port`, or `user@<endpoint id>` for a
//! host reached through the relay) and the hosts a user added (`hosts` in
//! Tern's config directory, one per line).
//!
//! An endpoint id is the host key's node id ([`EndpointId`],
//! `stencil_net::NodeId`) in either of its text forms: a hybrid
//! (Ed448 + ML-DSA-44) key's id is 66 hex digits (`01` and the key's
//! SHA-256, what `tern remote serve` prints) or 53 base32 characters; a
//! legacy Ed25519 key's, the key itself, is 64 hex digits or 52 base32
//! characters. Every form parses to the hex one, so one host has one spec.
//! It cannot be a host name: 64 characters are more than a DNS label holds,
//! and a base32 form counts only when it decodes to 32 or 33 bytes.

use std::{
	fmt::{self, Write as _},
	io,
	path::{Path, PathBuf},
	str::FromStr,
};

use stencil_encoding::{base32, hex};

/// The demo computer's host name ([`HostSpec::demo`]). Names under
/// `.invalid` never resolve (RFC 2606), so it can hide no real host.
const DEMO: &str = "demo.tern.invalid";

/// The UDP port `tern remote serve` listens on ("TERN" on a phone keypad).
pub const DEFAULT_PORT: u16 = 8376;

/// A remote host: where to connect and, optionally, which local user there
/// to act as (the server picks the policy's default otherwise).
///
/// # Example
/// ```ignore
/// let spec: HostSpec = "root@server:9000".parse()?;
/// assert_eq!((spec.user.as_deref(), spec.host.as_str(), spec.port), (Some("root"), "server", 9000));
/// assert_eq!("server".parse::<HostSpec>()?.to_string(), "server");
/// assert!("me@016c3f…(66 hex digits)".parse::<HostSpec>()?.endpoint_id().is_some());
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HostSpec {
	/// Host name or address (IPv6 without brackets), or an endpoint id in
	/// hex ([`HostSpec::endpoint_id`]).
	pub host: String,
	/// UDP port ([`DEFAULT_PORT`] and unused for an endpoint id).
	pub port: u16,
	/// The local user to act as there.
	pub user: Option<String>,
}

impl HostSpec {
	/// The demo computer, which runs inside the app
	/// (`crate::daemon::demo`).
	pub fn demo() -> Self {
		Self { host: DEMO.to_owned(), port: DEFAULT_PORT, user: None }
	}

	/// Whether this names the demo computer.
	pub fn is_demo(&self) -> bool {
		self.host == DEMO
	}

	/// `host:port` (`[v6]:port`): what connecting resolves and what
	/// `known_hosts` pins.
	pub fn authority(&self) -> String {
		if self.endpoint_id().is_some() {
			self.host.clone()
		} else if self.host.contains(':') {
			format!("[{}]:{}", self.host, self.port)
		} else {
			format!("{}:{}", self.host, self.port)
		}
	}

	/// The host's endpoint id (its host key's) when it is reached through the
	/// relay rather than by name or address.
	pub fn endpoint_id(&self) -> Option<EndpointId> {
		endpoint_id(&self.host)
	}

	/// This spec moved from endpoint id `old` to `new` (the host's new key
	/// vouched for by its old one), the user kept, when it names `old`.
	#[cfg(native)]
	pub fn rekeyed(&self, old: EndpointId, new: EndpointId) -> Option<Self> {
		(self.endpoint_id() == Some(old)).then(|| Self {
			host: new.to_string(),
			port: DEFAULT_PORT,
			user: self.user.clone(),
		})
	}

	/// What to call the host before it says its own name: the host name,
	/// or an endpoint id's first ten digits ([`EndpointId::short`]).
	pub fn name(&self) -> String {
		match self.endpoint_id() {
			Some(id) => format!("{}…", id.short()),
			None => self.host.clone(),
		}
	}
}

/// A host's endpoint id: the node id of its host key.
#[cfg(native)]
pub use stencil_net::NodeId as EndpointId;

/// A host's endpoint id: the node id of its host key, in either kind
/// (`stencil_net::NodeId`'s, which a browser tab does without: it takes
/// any Ed25519 id as a key, having nothing to check one with).
#[cfg(wasm)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EndpointId {
	/// A legacy host key: its Ed25519 public key.
	Ed25519([u8; 32]),
	/// A hybrid (Ed448 + ML-DSA-44) host key: the SHA-256 of its
	/// `SubjectPublicKeyInfo`.
	Hybrid([u8; 32]),
}

#[cfg(wasm)]
impl EndpointId {
	/// The id's first ten hex digits, after the kind's tag.
	pub fn short(&self) -> String {
		let (Self::Ed25519(bytes) | Self::Hybrid(bytes)) = self;
		hex::encode(&bytes[..5])
	}

	/// Any id: there is nothing to check a key with here.
	const fn is_valid(&self) -> bool {
		true
	}
}

#[cfg(wasm)]
impl fmt::Display for EndpointId {
	/// 64 hex digits for an Ed25519 id, 66 (`01` first) for a hybrid one.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Ed25519(key) => f.write_str(&hex::encode(key)),
			Self::Hybrid(digest) => write!(f, "{HYBRID_TAG:02x}{}", hex::encode(digest)),
		}
	}
}

/// The tag byte before a hybrid id's digest in its 33-byte forms.
const HYBRID_TAG: u8 = 0x01;

/// The endpoint id `text` names (any form, any case); `None` for text of
/// no id's form (a host name).
pub(super) fn endpoint_id(text: &str) -> Option<EndpointId> {
	parse_id(text)?.ok()
}

/// What `text` is as an endpoint id: `None` when it has no id's form (64
/// or 66 hex digits, 52 or 53 base32 characters), an error when it has
/// one but names no host key (an Ed25519 id that is no curve point, a
/// 33-byte form whose tag is not a hybrid id's).
fn parse_id(text: &str) -> Option<Result<EndpointId, ParseError>> {
	let bytes = text.as_bytes();
	if let Some(key) = hex::decode_array(bytes).or_else(|| base32::decode_array(bytes)) {
		let id = EndpointId::Ed25519(key);
		return Some(if id.is_valid() {
			Ok(id)
		} else {
			Err(ParseError::BadEndpointId)
		});
	}
	let wire: [u8; 33] = hex::decode_array(bytes).or_else(|| base32::decode_array(bytes))?;
	Some(match wire {
		[HYBRID_TAG, digest @ ..] => Ok(EndpointId::Hybrid(digest)),
		_ => Err(ParseError::BadEndpointId),
	})
}

/// Why a host spec does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
	/// No host name.
	NoHost,
	/// `user@` with nothing before the `@`.
	EmptyUser,
	/// The port is not a number from 1 to 65535.
	BadPort(String),
	/// Whitespace or control characters.
	BadChar,
	/// An endpoint id's form that names no host key: 64 hex digits (52
	/// base32 characters) that are no Ed25519 public key, or 66 (53)
	/// whose tag is not a hybrid key's.
	BadEndpointId,
	/// A port after an endpoint id (the relay reaches the host).
	EndpointIdPort,
}

impl fmt::Display for ParseError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::NoHost => f.write_str("no host name"),
			Self::EmptyUser => f.write_str("no user name before @"),
			Self::BadPort(port) => write!(f, "{port:?} is not a port"),
			Self::BadChar => f.write_str("host names have no spaces or control characters"),
			Self::BadEndpointId => f.write_str("not an endpoint id (it names no host key)"),
			Self::EndpointIdPort => f.write_str("an endpoint id takes no port"),
		}
	}
}

impl std::error::Error for ParseError {}

impl FromStr for HostSpec {
	type Err = ParseError;

	/// `[user@]host[:port]`, IPv6 hosts in brackets when a port follows
	/// (`[::1]:9000`); the port defaults to [`DEFAULT_PORT`]. Or
	/// `[user@]<endpoint id>`, without a port.
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		let s = s.trim();
		if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
			return Err(ParseError::BadChar);
		}
		let (user, rest) = match s.rsplit_once('@') {
			Some(("", _)) => return Err(ParseError::EmptyUser),
			Some((user, rest)) => (Some(unescape_user(user)), rest),
			None => (None, s),
		};
		let (id, port) = match rest.rsplit_once(':') {
			Some((id, port)) if !id.contains(':') => (id, Some(port)),
			_ => (rest, None),
		};
		if let Some(parsed) = parse_id(id) {
			let id = parsed?;
			if port.is_some() {
				return Err(ParseError::EndpointIdPort);
			}
			return Ok(Self { host: id.to_string(), port: DEFAULT_PORT, user });
		}
		let port = |p: &str| {
			p.parse::<u16>()
				.ok()
				.filter(|&p| p > 0)
				.ok_or_else(|| ParseError::BadPort(p.to_owned()))
		};
		let (host, port) = if let Some(bracketed) = rest.strip_prefix('[') {
			let (host, after) = bracketed.split_once(']').ok_or(ParseError::NoHost)?;
			match after.strip_prefix(':') {
				Some(p) => (host, port(p)?),
				None if after.is_empty() => (host, DEFAULT_PORT),
				None => return Err(ParseError::BadPort(after.to_owned())),
			}
		} else {
			match rest.rsplit_once(':') {
				// A bare IPv6 address has several colons and no port.
				Some((host, p)) if !host.contains(':') => (host, port(p)?),
				_ => (rest, DEFAULT_PORT),
			}
		};
		if host.is_empty() {
			return Err(ParseError::NoHost);
		}
		Ok(Self { host: host.to_owned(), port, user })
	}
}

/// `user` as a spec writes it: `%` and whitespace percent-encoded, so a
/// spec stays one word (Windows account names may have spaces) wherever
/// it is stored or passed.
pub fn escape_user(user: &str) -> std::borrow::Cow<'_, str> {
	if !user.chars().any(|c| c == '%' || c.is_whitespace()) {
		return std::borrow::Cow::Borrowed(user);
	}
	let mut out = String::with_capacity(user.len() + 4);
	for c in user.chars() {
		if c == '%' || c.is_whitespace() {
			let mut buf = [0; 4];
			for b in c.encode_utf8(&mut buf).bytes() {
				let _ = write!(out, "%{b:02X}");
			}
		} else {
			out.push(c);
		}
	}
	std::borrow::Cow::Owned(out)
}

/// The user an [`escape_user`]d spec names; a `%` not followed by two hex
/// digits stays as written.
fn unescape_user(user: &str) -> String {
	if !user.contains('%') {
		return user.to_owned();
	}
	let bytes = user.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		let hex = bytes
			.get(i + 1..i + 3)
			.and_then(|h| std::str::from_utf8(h).ok())
			.and_then(|h| u8::from_str_radix(h, 16).ok());
		match (bytes[i], hex) {
			(b'%', Some(b)) => {
				out.push(b);
				i += 3;
			},
			(b, _) => {
				out.push(b);
				i += 1;
			},
		}
	}
	String::from_utf8(out).unwrap_or_else(|_| user.to_owned())
}

impl fmt::Display for HostSpec {
	/// The shortest form that parses back: `user@host`, the port only when
	/// it is not [`DEFAULT_PORT`].
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		if let Some(user) = &self.user {
			write!(f, "{}@", escape_user(user))?;
		}
		match (self.port == DEFAULT_PORT, self.host.contains(':')) {
			(true, _) => f.write_str(&self.host),
			(false, true) => write!(f, "[{}]:{}", self.host, self.port),
			(false, false) => write!(f, "{}:{}", self.host, self.port),
		}
	}
}

/// The hosts file: `hosts` in Tern's config directory.
fn hosts_path() -> Option<PathBuf> {
	crate::settings::config_dir().map(|dir| dir.join("hosts"))
}

/// A host in the hosts file: its spec and the display name the user gave
/// it, if any (cosmetic: trust, dedup and reconnects go by the spec).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedHost {
	/// Where it is.
	pub spec: HostSpec,
	/// What the user calls it, instead of [`HostSpec::name`].
	pub name: Option<String>,
}

/// The hosts the user added, in order (`#` comments and bad lines skipped).
pub fn hosts() -> Vec<SavedHost> {
	hosts_path().map_or_default(|path| read_hosts(&path))
}

/// The display name the hosts file gives `spec`, if any.
pub fn saved_name(spec: &HostSpec) -> Option<String> {
	hosts()
		.into_iter()
		.find(|h| &h.spec == spec)
		.and_then(|h| h.name)
}

/// Remembers `spec` (once) at the end of the hosts file.
///
/// # Errors
/// When there is no config directory or the file cannot be written.
pub fn add_host(spec: &HostSpec) -> io::Result<()> {
	let path = hosts_path().ok_or_else(|| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_spec.no_config_directory",).into_owned())
	})?;
	let mut hosts = read_hosts(&path);
	if !hosts.iter().any(|h| &h.spec == spec) {
		hosts.push(SavedHost { spec: spec.clone(), name: None });
	}
	write_hosts(&path, &hosts)
}

/// Gives saved host `spec` the display name `name` (`None` or blank: back to
/// [`HostSpec::name`]); a spec not in the hosts file is left unsaved.
///
/// # Errors
/// When there is no config directory or the file cannot be written.
pub fn rename_host(spec: &HostSpec, name: Option<&str>) -> io::Result<()> {
	let path = hosts_path().ok_or_else(|| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_spec.no_config_directory",).into_owned())
	})?;
	let mut hosts = read_hosts(&path);
	let Some(host) = hosts.iter_mut().find(|h| &h.spec == spec) else {
		return Ok(());
	};
	host.name = clean_name(name.unwrap_or_default());
	write_hosts(&path, &hosts)
}

/// Forgets `spec`.
///
/// # Errors
/// When there is no config directory or the file cannot be written.
pub fn remove_host(spec: &HostSpec) -> io::Result<()> {
	remove_replaced(spec, None)
}

/// Remove the old address only if the replacement is in the very list we
/// write back. Setup and the first login can both fail to save it.
pub fn remove_replaced(spec: &HostSpec, successor: Option<&HostSpec>) -> io::Result<()> {
	let path = hosts_path().ok_or_else(|| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_spec.no_config_directory",).into_owned())
	})?;
	if !remove_in(&path, spec, successor)? && successor.is_some() {
		return Ok(());
	}
	forget_picked(spec)
}

/// Forgets `spec`, which must be a saved host (`tern remote forget`).
///
/// # Errors
/// When `spec` is not in the hosts file ([`io::ErrorKind::NotFound`]), there
/// is no config directory or the file cannot be written.
pub fn forget_host(spec: &HostSpec) -> io::Result<()> {
	let path = hosts_path().ok_or_else(|| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_spec.no_config_directory",).into_owned())
	})?;
	forget_in(&path, spec)?;
	forget_picked(spec)
}

/// Moves saved host `spec` to place `to` among the saved hosts (0 is first;
/// past the end is last); a spec not in the hosts file is left unsaved.
///
/// # Errors
/// When there is no config directory or the file cannot be written.
pub fn move_host(spec: &HostSpec, to: usize) -> io::Result<()> {
	let path = hosts_path().ok_or_else(|| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_spec.no_config_directory",).into_owned())
	})?;
	move_in(&path, spec, to)
}

/// Takes `spec` out of the hosts file at `path`; whether it was there (the
/// file is left alone when it was not).
fn remove_in(path: &Path, spec: &HostSpec, successor: Option<&HostSpec>) -> io::Result<bool> {
	let mut hosts = read_hosts(path);
	if let Some(new) = successor
		&& !hosts.iter().any(|h| &h.spec == new)
	{
		return Ok(false);
	}
	let saved = hosts.len();
	hosts.retain(|h| &h.spec != spec);
	if hosts.len() == saved {
		return Ok(false);
	}
	write_hosts(path, &hosts)?;
	Ok(true)
}

/// [`forget_host`] on the hosts file at `path`.
fn forget_in(path: &Path, spec: &HostSpec) -> io::Result<()> {
	if remove_in(path, spec, None)? {
		Ok(())
	} else {
		Err(io::Error::new(io::ErrorKind::NotFound, format!("{spec} is not a saved host")))
	}
}

/// [`move_host`] on the hosts file at `path`.
fn move_in(path: &Path, spec: &HostSpec, to: usize) -> io::Result<()> {
	let mut hosts = read_hosts(path);
	let Some(from) = hosts.iter().position(|h| &h.spec == spec) else {
		return Ok(());
	};
	let host = hosts.remove(from);
	hosts.insert(to.min(hosts.len()), host);
	write_hosts(path, &hosts)
}

/// The address of the host whose session the window showed last (a
/// window with no local daemon to remember it), if any.
pub fn last_shown() -> Option<String> {
	let path = last_shown_path()?;
	let text = std::fs::read_to_string(&path)
		.inspect_err(|error| {
			if error.kind() != io::ErrorKind::NotFound {
				tracing::warn!(path = %path.display(), error = %error, "cannot read last host");
			}
		})
		.ok()?;
	let address = text.trim();
	(!address.is_empty()).then(|| address.to_owned())
}

/// Remembers `address` as the host the window shows, for the next launch.
///
/// # Errors
/// When there is no config directory or the file cannot be written.
pub fn set_last_shown(address: &str) -> io::Result<()> {
	let path = last_shown_path().ok_or_else(|| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_spec.no_config_directory",).into_owned())
	})?;
	if let Some(dir) = path.parent() {
		std::fs::create_dir_all(dir)?;
	}
	let tmp = path.with_extension("tmp");
	std::fs::write(&tmp, format!("{address}\n"))?;
	std::fs::rename(&tmp, path)
}

/// `last-host` in Tern's config directory.
fn last_shown_path() -> Option<PathBuf> {
	crate::settings::config_dir().map(|dir| dir.join("last-host"))
}

/// A window of a host a window of this machine shows instead of its own
/// there: on host `spec`, the window of this machine with window key
/// `window` (empty: the first) shows the host's window of key `picked`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PickedWindow {
	/// The host, as the hosts file spells it.
	spec:   String,
	/// This machine's window.
	window: String,
	/// The host's window it shows.
	picked: String,
}

/// The window of host `spec` this machine's window of key `window` shows
/// (the user picked it), if any.
pub fn picked_window(spec: &HostSpec, window: &str) -> Option<String> {
	let path = picked_windows_path()?;
	let spec = spec.to_string();
	read_picked(&path)
		.into_iter()
		.find(|p| p.spec == spec && p.window == window)
		.map(|p| p.picked)
}

/// Remembers that this machine's window of key `window` shows host
/// `spec`'s window of key `picked` (`None`: its own again), for the next
/// launch.
///
/// # Errors
/// When there is no config directory or the file cannot be written.
pub fn set_picked_window(spec: &HostSpec, window: &str, picked: Option<&str>) -> io::Result<()> {
	let path = picked_windows_path().ok_or_else(|| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_spec.no_config_directory",).into_owned())
	})?;
	let spec = spec.to_string();
	let mut all = read_picked(&path);
	let before = all.clone();
	all.retain(|p| !(p.spec == spec && p.window == window));
	if let Some(picked) = picked {
		all.push(PickedWindow { spec, window: window.to_owned(), picked: picked.to_owned() });
	}
	if all == before {
		return Ok(());
	}
	write_picked(&path, &all)
}

/// Forgets every window of host `spec` this machine's windows show (the
/// host was forgotten).
fn forget_picked(spec: &HostSpec) -> io::Result<()> {
	let Some(path) = picked_windows_path() else {
		return Ok(());
	};
	let spec = spec.to_string();
	let mut all = read_picked(&path);
	let count = all.len();
	all.retain(|p| p.spec != spec);
	if all.len() == count {
		return Ok(());
	}
	write_picked(&path, &all)
}

/// `host-windows` in Tern's config directory.
fn picked_windows_path() -> Option<PathBuf> {
	crate::settings::config_dir().map(|dir| dir.join("host-windows"))
}

/// The picked windows in the file at `path`: a tab-separated line each of
/// the host, this machine's window key and the host's window key (`#`
/// comments and bad lines skipped).
fn read_picked(path: &Path) -> Vec<PickedWindow> {
	let text = std::fs::read_to_string(path).unwrap_or_else(|error| {
		if error.kind() != io::ErrorKind::NotFound {
			tracing::warn!(path = %path.display(), error = %error, "cannot read host windows");
		}
		String::new()
	});
	text
		.lines()
		.filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
		.filter_map(|line| {
			let mut fields = line.split('\t');
			let (spec, window, picked) = (fields.next()?, fields.next()?, fields.next()?);
			(fields.next().is_none() && !spec.is_empty()).then(|| PickedWindow {
				spec:   spec.to_owned(),
				window: window.to_owned(),
				picked: picked.to_owned(),
			})
		})
		.collect()
}

/// Writes `all` to the file at `path`, atomically.
fn write_picked(path: &Path, all: &[PickedWindow]) -> io::Result<()> {
	if let Some(dir) = path.parent() {
		std::fs::create_dir_all(dir)?;
	}
	let mut text =
		stencil_i18n::tr!("daemon.remote_spec.windows_hosts_s_windows_show_instead",).into_owned();
	for p in all {
		for (field, end) in [(&p.spec, '\t'), (&p.window, '\t'), (&p.picked, '\n')] {
			text.push_str(field);
			text.push(end);
		}
	}
	let tmp = path.with_extension("tmp");
	std::fs::write(&tmp, text)?;
	std::fs::rename(&tmp, path)
}

/// A display name as stored: one line, trimmed, `None` when blank.
fn clean_name(name: &str) -> Option<String> {
	let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
	(!name.is_empty()).then_some(name)
}

/// The hosts in the hosts file at `path`: a spec per line, optionally
/// followed by whitespace and a display name (the rest of the line). A spec
/// listed again is dropped: the first line keeps its place, and takes the
/// later line's name when it has none (the next write stores it so).
fn read_hosts(path: &Path) -> Vec<SavedHost> {
	let _span = tracing::debug_span!("remote_hosts_load", path = %path.display()).entered();
	let text = std::fs::read_to_string(path).unwrap_or_else(|error| {
		if error.kind() != io::ErrorKind::NotFound {
			tracing::warn!(path = %path.display(), error = %error, "cannot read remote hosts");
		}
		String::new()
	});
	let mut hosts: Vec<SavedHost> = Vec::new();
	for line in text
		.lines()
		.map(str::trim)
		.filter(|line| !line.is_empty() && !line.starts_with('#'))
	{
		let (spec, name) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
		let Ok(spec) = spec.parse::<HostSpec>() else {
			continue;
		};
		keep_once(&mut hosts, SavedHost { spec, name: clean_name(name) });
	}
	hosts
}

/// Adds `host` to `hosts` unless its spec is there already: then the first
/// keeps its place, and takes `host`'s name when it has none.
fn keep_once(hosts: &mut Vec<SavedHost>, host: SavedHost) {
	match hosts.iter_mut().find(|h| h.spec == host.spec) {
		Some(first) => first.name = first.name.take().or(host.name),
		None => hosts.push(host),
	}
}

/// Moves the host of endpoint id `old` to `new` (its new key, which the
/// old one vouched for) in the files of Tern's config directory that name
/// it by spec: the hosts file (names kept), the windows picked on it and
/// the host the window showed last. Each file is replaced atomically, and
/// only when it named `old`.
///
/// # Errors
/// The first file that could not be written (the others are still moved).
#[cfg(native)]
pub(super) fn rekey_saved(old: EndpointId, new: EndpointId) -> io::Result<()> {
	let Some(dir) = crate::settings::config_dir() else {
		return Ok(());
	};
	let hosts = rekey_hosts_in(&dir.join("hosts"), old, new);
	let picked = rekey_picked_in(&dir.join("host-windows"), old, new);
	let last = rekey_last_in(&dir.join("last-host"), old, new);
	hosts.and(picked).and(last)
}

/// Spec text `address` moved from endpoint id `old` to `new`, when it
/// names `old`.
#[cfg(native)]
pub(super) fn rekeyed_address(address: &str, old: EndpointId, new: EndpointId) -> Option<String> {
	let spec = address.parse::<HostSpec>().ok()?.rekeyed(old, new)?;
	Some(spec.to_string())
}

/// [`rekey_saved`] on the hosts file at `path`: a host saved under both
/// ids reads once, in the first one's place.
#[cfg(native)]
fn rekey_hosts_in(path: &Path, old: EndpointId, new: EndpointId) -> io::Result<()> {
	let saved = read_hosts(path);
	if !saved.iter().any(|h| h.spec.endpoint_id() == Some(old)) {
		return Ok(());
	}
	let mut hosts = Vec::with_capacity(saved.len());
	for SavedHost { spec, name } in saved {
		let spec = spec.rekeyed(old, new).unwrap_or(spec);
		keep_once(&mut hosts, SavedHost { spec, name });
	}
	write_hosts(path, &hosts)
}

/// [`rekey_saved`] on the picked windows at `path`.
#[cfg(native)]
fn rekey_picked_in(path: &Path, old: EndpointId, new: EndpointId) -> io::Result<()> {
	let mut all = read_picked(path);
	let mut moved = false;
	for picked in &mut all {
		if let Some(spec) = rekeyed_address(&picked.spec, old, new) {
			picked.spec = spec;
			moved = true;
		}
	}
	if !moved {
		return Ok(());
	}
	let mut kept: Vec<PickedWindow> = Vec::with_capacity(all.len());
	for picked in all {
		if !kept
			.iter()
			.any(|k| k.spec == picked.spec && k.window == picked.window)
		{
			kept.push(picked);
		}
	}
	write_picked(path, &kept)
}

/// [`rekey_saved`] on the last shown host at `path`.
#[cfg(native)]
fn rekey_last_in(path: &Path, old: EndpointId, new: EndpointId) -> io::Result<()> {
	let Ok(text) = std::fs::read_to_string(path) else {
		return Ok(());
	};
	let Some(address) = rekeyed_address(text.trim(), old, new) else {
		return Ok(());
	};
	let tmp = path.with_extension("tmp");
	std::fs::write(&tmp, format!("{address}\n"))?;
	std::fs::rename(&tmp, path)
}

/// Writes `hosts` to the hosts file at `path`, one per line, atomically.
fn write_hosts(path: &Path, hosts: &[SavedHost]) -> io::Result<()> {
	let _span = tracing::debug_span!(
		"remote_hosts_save",
		path = %path.display(),
		count = hosts.len()
	)
	.entered();
	if let Some(dir) = path.parent() {
		std::fs::create_dir_all(dir)?;
	}
	let mut text =
		stencil_i18n::tr!("daemon.remote_spec.hosts_connects_user_host_port_user",).into_owned();
	for host in hosts {
		text.push_str(&host.spec.to_string());
		if let Some(name) = &host.name {
			text.push('\t');
			text.push_str(name);
		}
		text.push('\n');
	}
	let tmp = path.with_extension("tmp");
	std::fs::write(&tmp, text)?;
	std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A spec.
	fn spec(user: Option<&str>, host: &str, port: u16) -> HostSpec {
		HostSpec { host: host.to_owned(), port, user: user.map(str::to_owned) }
	}

	#[test]
	fn specs_parse_users_hosts_ports_and_ipv6() {
		let cases = [
			("server", spec(None, "server", DEFAULT_PORT)),
			("me@server", spec(Some("me"), "server", DEFAULT_PORT)),
			("me@server:9000", spec(Some("me"), "server", 9000)),
			("a@b@server", spec(Some("a@b"), "server", DEFAULT_PORT)),
			("::1", spec(None, "::1", DEFAULT_PORT)),
			("root@[fd7a:115c::1]:7", spec(Some("root"), "fd7a:115c::1", 7)),
			("[::1]", spec(None, "::1", DEFAULT_PORT)),
		];
		for (text, want) in cases {
			let got: HostSpec = text.parse().unwrap_or_else(|e| panic!("{text}: {e}"));
			assert_eq!(got, want, "{text}");
			assert_eq!(
				got.to_string().parse::<HostSpec>().as_ref(),
				Ok(&got),
				"{text} displays as {got}"
			);
		}
		assert_eq!(spec(None, "::1", 9).authority(), "[::1]:9");
		assert_eq!(spec(None, "::1", 9).to_string(), "[::1]:9");
	}

	#[test]
	fn hybrid_endpoint_ids_parse_in_either_form_to_one_spec_without_a_port() {
		let id = EndpointId::from_seed(&[3; 32]);
		let hex = id.to_string();
		let base32 = id.to_base32();
		assert_eq!((hex.len(), base32.len()), (66, 53));
		let want = spec(Some("me"), &hex, DEFAULT_PORT);
		for text in
			[format!("me@{hex}"), format!("me@{}", hex.to_uppercase()), format!("me@{base32}")]
		{
			assert_eq!(text.parse::<HostSpec>(), Ok(want.clone()), "{text}");
		}
		assert_eq!(base32.to_uppercase().parse::<HostSpec>().map(|s| s.host), Ok(hex.clone()));
		assert_eq!(want.to_string(), format!("me@{hex}"), "displays as it parses");
		assert_eq!(want.authority(), hex, "pinned by the id alone");
		assert_eq!(want.name(), format!("{}…", &hex[2..12]), "named by the digest, not the tag");
		assert_eq!(want.endpoint_id(), Some(id));
		assert_eq!(format!("{hex}:9000").parse::<HostSpec>(), Err(ParseError::EndpointIdPort));
		// 33 bytes whose tag is not a hybrid id's, in either form.
		let wrong = [[0x02; 33], [0x00; 33]];
		for bytes in wrong {
			for text in [hex::encode(&bytes), base32::encode(&bytes)] {
				assert_eq!(text.parse::<HostSpec>(), Err(ParseError::BadEndpointId), "{text}");
			}
		}
	}

	#[test]
	fn legacy_endpoint_ids_parse_in_either_form_to_one_spec() {
		// The Ed25519 base point: a valid public key.
		let hex = format!("58{}", "66".repeat(31));
		let base32 = "lbtgmztgmztgmztgmztgmztgmztgmztgmztgmztgmztgmztgmzta";
		let want = spec(Some("me"), &hex, DEFAULT_PORT);
		for text in [format!("me@{hex}"), format!("me@{base32}")] {
			assert_eq!(text.parse::<HostSpec>(), Ok(want.clone()), "{text}");
		}
		assert_eq!(want.name(), "5866666666…");
		assert_eq!(want.endpoint_id().map(|id| id.kind()), Some(stencil_net::NodeIdKind::Ed25519));
		assert_eq!(
			format!("02{}", "00".repeat(31)).parse::<HostSpec>(),
			Err(ParseError::BadEndpointId),
			"no curve point"
		);
		// 52 characters that are no base32 id stay a host name.
		let name = "a".repeat(51) + "b";
		assert_eq!(name.parse::<HostSpec>().map(|s| s.endpoint_id()), Ok(None));
	}

	/// A host moved to its new key goes by the new id in the hosts file
	/// (its name kept, a line it already had merged), the windows picked on
	/// it and the last shown host; other hosts stay.
	#[test]
	fn rekeying_moves_the_host_in_every_saved_file() {
		let dir = tempfile::tempdir().expect("tmp");
		let (old, new) = (EndpointId::legacy_from_seed(&[1; 32]), EndpointId::from_seed(&[1; 32]));
		std::fs::write(
			dir.path().join("hosts"),
			format!("a\nme@{old}\tWork\n{}\nme@{new}\n", old.to_base32()),
		)
		.expect("write");
		std::fs::write(dir.path().join("host-windows"), format!("me@{old}\t\t2\na\t\t3\n"))
			.expect("write");
		std::fs::write(dir.path().join("last-host"), format!("me@{old}\n")).expect("write");
		rekey_hosts_in(&dir.path().join("hosts"), old, new).expect("hosts");
		rekey_picked_in(&dir.path().join("host-windows"), old, new).expect("picked");
		rekey_last_in(&dir.path().join("last-host"), old, new).expect("last");
		let saved = |spec: &str, name: Option<&str>| SavedHost {
			spec: spec.parse().expect("spec"),
			name: name.map(str::to_owned),
		};
		assert_eq!(read_hosts(&dir.path().join("hosts")), vec![
			saved("a", None),
			saved(&format!("me@{new}"), Some("Work")),
			saved(&new.to_string(), None),
		]);
		assert_eq!(read_picked(&dir.path().join("host-windows")), vec![
			PickedWindow {
				spec:   format!("me@{new}"),
				window: String::new(),
				picked: String::from("2"),
			},
			PickedWindow {
				spec:   String::from("a"),
				window: String::new(),
				picked: String::from("3"),
			},
		]);
		assert_eq!(
			std::fs::read_to_string(dir.path().join("last-host")).expect("read"),
			format!("me@{new}\n")
		);
	}

	#[test]
	fn malformed_specs_say_why() {
		assert_eq!("".parse::<HostSpec>(), Err(ParseError::NoHost));
		assert_eq!("@server".parse::<HostSpec>(), Err(ParseError::EmptyUser));
		assert_eq!("me@:22".parse::<HostSpec>(), Err(ParseError::NoHost));
		assert_eq!("server:0".parse::<HostSpec>(), Err(ParseError::BadPort(String::from("0"))));
		assert_eq!("server:ssh".parse::<HostSpec>(), Err(ParseError::BadPort(String::from("ssh"))));
		assert_eq!("[::1]x".parse::<HostSpec>(), Err(ParseError::BadPort(String::from("x"))));
		assert_eq!("my server".parse::<HostSpec>(), Err(ParseError::BadChar));
		// A Windows account name with a space survives as one word.
		let spec = "Gerrit%20Bergsma@host".parse::<HostSpec>().expect("spec");
		assert_eq!(spec.user.as_deref(), Some("Gerrit Bergsma"));
		assert_eq!(spec.to_string(), "Gerrit%20Bergsma@host");
		let odd = HostSpec { host: "h".into(), port: DEFAULT_PORT, user: Some("a%b c".into()) };
		assert_eq!(odd.to_string().parse::<HostSpec>(), Ok(odd));
	}

	#[test]
	fn the_hosts_file_keeps_order_skips_junk_dedups_and_keeps_names() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("hosts");
		std::fs::write(&path, "# mine\nb\n\nserver:ssh Bad port\na@c:9\tWork  box \n")
			.expect("write");
		let saved = |spec, name: Option<&str>| SavedHost { spec, name: name.map(str::to_owned) };
		assert_eq!(read_hosts(&path), vec![
			saved(spec(None, "b", DEFAULT_PORT), None),
			saved(spec(Some("a"), "c", 9), Some("Work box")),
		]);
		let mut hosts = read_hosts(&path);
		hosts.push(saved(spec(None, "d", DEFAULT_PORT), Some("Dee")));
		write_hosts(&path, &hosts).expect("write");
		assert_eq!(read_hosts(&path), hosts);
	}

	/// The saved hosts' names, in the file's order.
	fn order(path: &Path) -> Vec<String> {
		read_hosts(path).into_iter().map(|h| h.spec.host).collect()
	}

	#[test]
	fn a_host_listed_twice_reads_once_and_the_next_write_cleans_the_file() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("hosts");
		std::fs::write(&path, "b\na@c:9\nb\tBee\na@c:9\tWork\nb\n").expect("write");
		let saved = |spec, name: &str| SavedHost { spec, name: Some(name.to_owned()) };
		assert_eq!(read_hosts(&path), vec![
			saved(spec(None, "b", DEFAULT_PORT), "Bee"),
			saved(spec(Some("a"), "c", 9), "Work"),
		]);
		move_in(&path, &spec(None, "b", DEFAULT_PORT), 0).expect("write");
		let text = std::fs::read_to_string(&path).expect("read");
		let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
		assert_eq!(lines, ["b\tBee", "a@c:9\tWork"]);
	}

	#[test]
	fn moving_a_host_reorders_the_file_and_clamps_past_the_end() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("hosts");
		std::fs::write(&path, "a\nb\tBee\nc\n").expect("write");
		let host = |name| spec(None, name, DEFAULT_PORT);
		move_in(&path, &host("c"), 0).expect("move");
		assert_eq!(order(&path), ["c", "a", "b"]);
		move_in(&path, &host("c"), 99).expect("move");
		assert_eq!(order(&path), ["a", "b", "c"]);
		move_in(&path, &host("a"), 1).expect("move");
		assert_eq!(order(&path), ["b", "a", "c"]);
		assert_eq!(read_hosts(&path)[0].name.as_deref(), Some("Bee"), "its name moves with it");
		move_in(&path, &host("z"), 0).expect("not saved");
		assert_eq!(order(&path), ["b", "a", "c"], "a host that is not saved is not added");
	}

	#[test]
	fn forgetting_removes_a_saved_host_and_refuses_one_that_is_not() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("hosts");
		std::fs::write(&path, "a\nb\n").expect("write");
		let host = |name| spec(None, name, DEFAULT_PORT);
		forget_in(&path, &host("a")).expect("forget");
		assert_eq!(order(&path), ["b"]);
		let error = forget_in(&path, &host("a")).expect_err("no longer saved");
		assert_eq!(error.kind(), io::ErrorKind::NotFound);
		assert_eq!(error.to_string(), "a is not a saved host");
		assert_eq!(order(&path), ["b"]);
		let none = dir.path().join("none");
		assert_eq!(forget_in(&none, &host("a")).map_err(|e| e.kind()), Err(io::ErrorKind::NotFound));
		assert!(!none.exists(), "an unknown host writes no file");
	}

	/// Each window of this machine remembers the window of each host it
	/// shows, the first window's empty key included, until it shows its own
	/// again or the host is forgotten.
	#[test]
	fn a_picked_host_window_is_kept_per_window_until_the_host_goes() {
		let dir = tempfile::tempdir().expect("tmp");
		// SAFETY: nextest runs each test in a process of its own; nothing
		// else reads the environment here.
		unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
		let (box_, other) = (spec(Some("me"), "box", DEFAULT_PORT), spec(None, "other", 9));
		assert_eq!(picked_window(&box_, ""), None, "no file yet");
		set_picked_window(&box_, "", Some("2")).expect("save");
		set_picked_window(&box_, "3", Some("")).expect("save");
		set_picked_window(&other, "", Some("4")).expect("save");
		assert_eq!(picked_window(&box_, "").as_deref(), Some("2"));
		assert_eq!(picked_window(&box_, "3").as_deref(), Some(""), "the host's first window");
		assert_eq!(picked_window(&box_, "2"), None, "another window of this machine");
		set_picked_window(&box_, "", Some("5")).expect("save");
		assert_eq!(picked_window(&box_, "").as_deref(), Some("5"), "a new pick replaces it");
		set_picked_window(&box_, "", None).expect("save");
		assert_eq!(picked_window(&box_, ""), None, "back to its own");
		remove_host(&box_).expect("forget");
		assert_eq!(picked_window(&box_, "3"), None, "a forgotten host's picks go");
		assert_eq!(picked_window(&other, "").as_deref(), Some("4"), "another host's stay");
	}
}
