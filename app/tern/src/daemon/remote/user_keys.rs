//! The keys that log in to a user's own service: those in the user's
//! `authorized_keys`, and those "Connect from mobile" paired ([`pair`]).
//!
//! Paired keys are in [`PAIRED`] in the service's state directory, which
//! sshd does not read, so pairing a phone with Tern does not also give it an
//! SSH login. Terns before that file added them to `~/.ssh/authorized_keys`;
//! those keep working, and `tern remote doctor --host` counts them
//! ([`UserKeys::over_ssh`]). Nothing here rewrites `authorized_keys`.
//!
//! What `authorized_keys` says of a key holds: a key any of its lines lists,
//! even one with options Tern cannot honor, is judged by that file alone.
//!
//! A service given its own file (`--authorized-keys`) reads that file only,
//! and pairing adds to it.
//!
//! [`pair`]: super::pair

use std::{
	collections::HashSet,
	fs::{File, OpenOptions},
	io::{self, Read as _, Write as _},
	path::{Path, PathBuf},
};

use stencil_net::proof;
use stencil_os::fs::{open_no_follow, private_dirs, private_files};
use stencil_sshkey::{self as sshkey, AuthorizedKey, PublicKey};

use super::pair;

/// The paired keys' file in the service's state directory, in the format of
/// `authorized_keys`.
pub(super) const PAIRED: &str = "paired_keys";
/// The largest paired keys file read.
const MAX_PAIRED: u64 = 1 << 20;
/// What a paired key's comment starts with, before the day.
const COMMENT: &str = "tern-paired ";
/// What a new paired keys file starts with.
const HEADER: &str = "# Devices paired by Tern's \"Connect from mobile\". Each key logs in to \
                      this\n# user's Tern service, not to SSH. Delete a line to remove that \
                      device.\n";

/// Where the keys that log in to a user's own service are.
#[derive(Clone, Debug)]
pub(super) struct UserKeys {
	/// The user's `authorized_keys`.
	pub(super) authorized: PathBuf,
	/// The paired keys; `None` when they go in `authorized`.
	paired:                Option<PathBuf>,
}

impl UserKeys {
	/// The keys of the service whose state is in `state`, for the user at
	/// `home`; with `flag` (`--authorized-keys`), those in that file alone.
	pub(super) fn new(flag: Option<&Path>, home: &Path, state: Option<&Path>) -> Self {
		match flag {
			Some(file) => Self { authorized: file.to_owned(), paired: None },
			None => Self {
				authorized: home.join(".ssh").join("authorized_keys"),
				paired:     state.map(|dir| dir.join(PAIRED)),
			},
		}
	}

	/// The entries whose keys may log in. A paired keys file that does not
	/// count ([`read_paired`]) adds none, nor does any when `authorized_keys`
	/// is there but cannot be read: what it says of them is unknown.
	pub(super) fn entries(&self) -> Vec<AuthorizedKey> {
		let mut paired = match self.paired() {
			Ok(paired) => paired,
			Err(error) => {
				tracing::warn!(error = %error, "the paired keys do not count");
				Vec::new()
			},
		};
		if paired.is_empty() {
			return proof::ssh::authorized_keys(&self.authorized);
		}
		let text = match read(&self.authorized) {
			Ok(text) => text,
			Err(error) => {
				tracing::warn!(error = %error, "cannot read authorized_keys; no key counts");
				return Vec::new();
			},
		};
		let mut entries: Vec<_> = sshkey::authorized_keys(&text).collect();
		let listed: HashSet<_> = entries.iter().map(|entry| entry.key.blob()).collect();
		paired.retain(|entry| !listed.contains(entry.key.blob()));
		entries.retain(proof::ssh::honorable);
		entries.append(&mut paired);
		entries
	}

	/// The paired keys that count; none when there is no such file.
	///
	/// # Errors
	/// Which file does not count, and why.
	pub(super) fn paired(&self) -> io::Result<Vec<AuthorizedKey>> {
		let Some(path) = &self.paired else {
			return Ok(Vec::new());
		};
		match open_paired(path, OpenOptions::new().read(true)).and_then(|file| read_paired(&file)) {
			Ok(text) => Ok(proof::ssh::parse_authorized_keys(&text)),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
			Err(error) => Err(io::Error::new(error.kind(), format!("{}: {error}", path.display()))),
		}
	}

	/// How many keys an older Tern's pairing left in `~/.ssh/authorized_keys`,
	/// which an SSH server takes too: the lines with pairing's comment, those
	/// given options since included, as options limit an SSH login and do not
	/// prevent it.
	pub(super) fn over_ssh(&self) -> usize {
		if self.paired.is_none() {
			return 0;
		}
		read(&self.authorized).map_or(0, |text| {
			sshkey::authorized_keys(&text)
				.filter(|entry| entry.key.comment().starts_with(COMMENT))
				.count()
		})
	}

	/// Lets `key` log in from now on, as a line `ssh-ed25519 … tern-paired
	/// <today>`; returns whether it added one. A key the file lists already
	/// is not added again, nor is one `authorized_keys` lists with options:
	/// that line decides. Creates the file (0600 on Unix) and its directory
	/// (0700) when missing. Blocks on another pairing.
	///
	/// # Errors
	/// Not an Ed25519 key ([`io::ErrorKind::InvalidInput`]), a paired keys
	/// file that does not count or has no room, or a file that cannot be read
	/// or written.
	pub(super) fn pair(&self, key: &PublicKey, today: &str) -> io::Result<bool> {
		if !matches!(key.key(), sshkey::Key::Ed25519(_)) {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				format!("{} is not an ssh-ed25519 key", key.algorithm()),
			));
		}
		let text = read(&self.authorized)?;
		// With a file of their own, paired keys yield only to a line with
		// options: one without may go later, to keep the device out of SSH.
		let own = self.paired.is_some();
		let decided = |entry: AuthorizedKey| {
			entry.key.blob() == key.blob() && !(own && entry.options.is_empty())
		};
		if sshkey::authorized_keys(&text).any(decided) {
			return Ok(false);
		}
		let path = self.paired.as_deref().unwrap_or(&self.authorized);
		let dir = path.parent().filter(|d| !d.is_empty());
		if let Some(dir) = dir {
			private_dirs().recursive(true).create(dir)?;
		}
		// Held from reading the paired keys to the end of the append, so that
		// pairings at once neither outgrow the file nor list a key twice.
		let _held = own
			.then(|| pair::lock(dir.unwrap_or_else(|| Path::new(".")), PAIRED))
			.transpose()?;
		let mut options = private_files();
		options.append(true).create(true);
		let (mut file, existing) = if own {
			let file = open_paired(path, options.read(true))?;
			let existing = read_paired(&file)?;
			if sshkey::authorized_keys(&existing).any(|e| e.key.blob() == key.blob()) {
				return Ok(false);
			}
			(file, existing)
		} else {
			(open_no_follow(path, &mut options)?, text)
		};
		let mut line = String::new();
		if existing.is_empty() && own {
			line.push_str(HEADER);
		} else if !existing.is_empty() && !existing.ends_with('\n') {
			line.push('\n');
		}
		let mut entry = key.clone();
		entry.set_comment(format!("{COMMENT}{today}"));
		line.push_str(&entry.to_openssh());
		line.push('\n');
		// Past the limit no key in the file would count.
		if own && (existing.len() + line.len()) as u64 > MAX_PAIRED {
			return Err(io::Error::new(
				io::ErrorKind::FileTooLarge,
				format!("{} is full: delete the lines of devices no longer used", path.display()),
			));
		}
		file.write_all(line.as_bytes())?;
		file.sync_all()?;
		Ok(true)
	}
}

/// The text of the `authorized_keys` at `path`, empty when it is missing.
fn read(path: &Path) -> io::Result<String> {
	match std::fs::read_to_string(path) {
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
		read => read,
	}
}

/// Opens the paired keys file with `options` (to read it, at least) if only
/// this user (or root; on Windows an administrator) could have written it,
/// under this name alone: by another, SSH could be reading it.
///
/// # Errors
/// When it is a symbolic or hard link, no regular file or someone else could
/// have written it, or it cannot be opened.
fn open_paired(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
	let file = open_no_follow(path, options)?;
	let meta = file.metadata()?;
	let refused = |why: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
	if !meta.is_file() {
		return refused(String::from("not a regular file"));
	}
	if stencil_os::fs::links(&file)? > 1 {
		return refused(String::from("it has another hard link"));
	}
	#[cfg(unix)]
	if let Some(why) = stencil_os::strict::foreign_writers(&meta, stencil_os::user::uid()) {
		return refused(why);
	}
	#[cfg(windows)]
	if !stencil_os::fs::written_only_by_me(&file)? {
		return refused(String::from("another user made it or can write it"));
	}
	Ok(file)
}

/// The text of the opened paired keys file.
///
/// # Errors
/// When it cannot be read, or is larger than [`MAX_PAIRED`].
fn read_paired(file: &File) -> io::Result<String> {
	let mut text = String::new();
	file.take(MAX_PAIRED + 1).read_to_string(&mut text)?;
	if text.len() as u64 > MAX_PAIRED {
		return Err(io::Error::new(io::ErrorKind::FileTooLarge, "larger than 1 MiB"));
	}
	Ok(text)
}

#[cfg(test)]
mod tests {
	use stencil_sshkey::PrivateKey;

	use super::*;

	/// The day pairings here are on.
	const TODAY: &str = "2026-10-12";

	/// A user's home and service, neither with a key yet.
	struct Home {
		/// Holds both.
		_dir: tempfile::TempDir,
		/// `~/.ssh/authorized_keys`.
		ssh:  PathBuf,
		/// [`PAIRED`].
		tern: PathBuf,
		/// What reads them.
		keys: UserKeys,
	}

	impl Home {
		/// An empty one.
		fn new() -> Self {
			let dir = tempfile::tempdir().expect("tmp");
			let state = dir.path().join("state");
			let keys = UserKeys::new(None, dir.path(), Some(&state));
			let ssh = dir.path().join(".ssh/authorized_keys");
			std::fs::create_dir(dir.path().join(".ssh")).expect("mkdir");
			Self { ssh, tern: state.join(PAIRED), keys, _dir: dir }
		}

		/// Writes `text` as `~/.ssh/authorized_keys`.
		fn ssh_lists(&self, text: &str) {
			std::fs::write(&self.ssh, text).expect("authorized_keys");
		}

		/// The one entry letting `key` in, if any does.
		fn entry(&self, key: &PublicKey) -> Option<AuthorizedKey> {
			let mut found = self.keys.entries();
			found.retain(|entry| entry.key.blob() == key.blob());
			assert!(found.len() < 2, "one file decides: {found:?}");
			found.pop()
		}
	}

	/// A fresh device's public key.
	fn device() -> PublicKey {
		PrivateKey::ed25519("tern@iphone")
			.expect("key")
			.public()
			.clone()
	}

	/// The line an older Tern's pairing put in `authorized_keys`.
	fn old_line(key: &PublicKey) -> String {
		let mut key = key.clone();
		key.set_comment(format!("{COMMENT}2026-09-01"));
		key.to_openssh() + "\n"
	}

	#[test]
	fn pairing_lets_a_key_in_to_tern_and_leaves_ssh_alone() {
		let home = Home::new();
		let (laptop, phone, tablet) = (device(), device(), device());
		// Without a final newline, as an editor may leave it.
		let ssh = laptop.to_openssh();
		home.ssh_lists(&ssh);
		assert!(home.keys.pair(&phone, TODAY).expect("pairs"));
		assert!(!home.keys.pair(&phone, TODAY).expect("again"), "listed once");
		assert!(home.keys.pair(&tablet, TODAY).expect("pairs"));
		assert_eq!(std::fs::read_to_string(&home.ssh).expect("read"), ssh);
		for key in [&laptop, &phone, &tablet] {
			assert!(home.entry(key).is_some());
		}
		assert!(home.entry(&device()).is_none());
		let text = std::fs::read_to_string(&home.tern).expect("read");
		assert!(text.ends_with(" tern-paired 2026-10-12\n"), "{text}");
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt as _;
			let mode = std::fs::metadata(&home.tern)
				.expect("meta")
				.permissions()
				.mode();
			assert_eq!(mode & 0o777, 0o600);
		}
		// Its line gone, the device is.
		let without: String = text
			.split_inclusive('\n')
			.filter(|line| !line.contains(phone.to_openssh().split(' ').nth(1).expect("key")))
			.collect();
		std::fs::write(&home.tern, without).expect("write");
		assert!(home.entry(&phone).is_none());
		assert!(home.entry(&tablet).is_some());
	}

	#[test]
	fn a_device_an_older_tern_paired_stays_and_can_leave_ssh() {
		let home = Home::new();
		let (first, second) = (device(), device());
		home.ssh_lists(&(old_line(&first) + &old_line(&second)));
		assert_eq!(home.keys.over_ssh(), 2);
		assert!(home.entry(&first).is_some() && home.entry(&second).is_some());
		// Removed there, it is out: no copy was kept.
		home.ssh_lists(&old_line(&first));
		assert!(home.entry(&second).is_none());
		assert!(home.keys.pair(&second, TODAY).expect("pairs"));
		assert!(home.entry(&second).is_some());
		// Paired again first, its old line can go.
		assert!(home.keys.pair(&first, TODAY).expect("pairs"));
		assert!(home.entry(&first).is_some());
		home.ssh_lists("");
		assert!(home.entry(&first).is_some());
		assert_eq!(home.keys.over_ssh(), 0);
		// One given options since still logs in to SSH, and leaves it the way
		// doctor says: its line deleted, then paired.
		let third = device();
		home.ssh_lists(&format!("no-port-forwarding {}", old_line(&third)));
		assert_eq!(home.keys.over_ssh(), 1);
		home.ssh_lists("");
		assert!(home.keys.pair(&third, TODAY).expect("pairs"));
		assert!(home.entry(&third).is_some());
		assert_eq!(home.keys.over_ssh(), 0);
	}

	#[test]
	fn options_in_authorized_keys_hold_for_a_paired_key() {
		let home = Home::new();
		let phone = device();
		let line = phone.to_openssh();
		home.ssh_lists(&format!("restrict {line}\n"));
		assert!(!home.keys.pair(&phone, TODAY).expect("pairs"), "that line decides");
		assert!(home.entry(&phone).is_none());
		// Added after pairing, too.
		home.ssh_lists("");
		assert!(home.keys.pair(&phone, TODAY).expect("pairs"));
		assert!(home.entry(&phone).is_some_and(|e| e.port_forwarding()));
		home.ssh_lists(&format!("no-port-forwarding {line}\n"));
		assert!(home.entry(&phone).is_some_and(|e| !e.port_forwarding()));
		home.ssh_lists(&format!("from=\"10.0.0.0/8\" {line}\n"));
		assert!(home.entry(&phone).is_none());
	}

	#[test]
	fn a_service_given_its_own_file_pairs_in_it_and_reads_it_alone() {
		let home = Home::new();
		let state = home.tern.parent().expect("a directory");
		let file = state.join("own/authorized_keys");
		let own = UserKeys::new(Some(&file), Path::new("/nonexistent"), Some(state));
		let (elsewhere, phone) = (device(), device());
		assert!(home.keys.pair(&elsewhere, TODAY).expect("pairs"));
		assert!(own.entries().is_empty());
		assert!(own.pair(&phone, TODAY).expect("pairs"));
		assert!(!own.pair(&phone, TODAY).expect("again"), "listed once");
		assert_eq!(own.entries().len(), 1);
		assert_eq!(own.over_ssh(), 0, "sshd does not read it");
		// A file without a final newline keeps its last line whole.
		std::fs::write(&file, elsewhere.to_openssh()).expect("write");
		assert!(own.pair(&phone, TODAY).expect("pairs"));
		assert_eq!(own.entries().len(), 2);
	}

	#[test]
	fn a_paired_keys_file_too_large_counts_for_nothing_and_takes_no_key() {
		let home = Home::new();
		let (laptop, phone) = (device(), device());
		home.ssh_lists(&laptop.to_openssh());
		assert!(home.keys.pair(&phone, TODAY).expect("pairs"));
		let padding = "#".repeat(usize::try_from(MAX_PAIRED).expect("fits"));
		let text = std::fs::read_to_string(&home.tern).expect("read") + &padding;
		std::fs::write(&home.tern, text).expect("write");
		assert!(home.keys.paired().is_err());
		assert!(home.keys.pair(&device(), TODAY).is_err());
		assert!(home.entry(&phone).is_none());
		assert!(home.entry(&laptop).is_some(), "authorized_keys still counts");
	}

	#[test]
	fn a_key_with_no_room_left_is_refused_and_the_paired_ones_stay() {
		let home = Home::new();
		let (phone, next) = (device(), device());
		assert!(home.keys.pair(&phone, TODAY).expect("pairs"));
		let text = std::fs::read_to_string(&home.tern).expect("read");
		let line = text.lines().last().expect("a line").len() + 1;
		let max = usize::try_from(MAX_PAIRED).expect("fits");
		let fill = |room: usize| {
			let padding = "#".repeat(max - text.len() - room - 1);
			std::fs::write(&home.tern, format!("{text}{padding}\n")).expect("write");
		};
		fill(line - 1);
		let full = home.keys.pair(&next, TODAY).expect_err("a byte short");
		assert_eq!(full.kind(), io::ErrorKind::FileTooLarge);
		assert!(home.entry(&phone).is_some(), "still connects");
		assert!(home.entry(&next).is_none());
		fill(line);
		assert!(home.keys.pair(&next, TODAY).expect("fits exactly"));
		assert!(home.entry(&phone).is_some() && home.entry(&next).is_some());
	}

	#[test]
	fn pairing_waits_for_another_to_finish() {
		let home = Home::new();
		let phone = device();
		let held = pair::lock(home.tern.parent().expect("a directory"), PAIRED).expect("lock");
		let busy = home.keys.pair(&phone, TODAY).expect_err("another is at it");
		assert_eq!(busy.kind(), io::ErrorKind::WouldBlock);
		assert!(!home.tern.exists());
		drop(held);
		assert!(home.keys.pair(&phone, TODAY).expect("pairs"));
	}

	#[test]
	fn a_paired_keys_file_ssh_reads_by_another_name_takes_no_key() {
		let home = Home::new();
		let (laptop, phone) = (device(), device());
		let ssh = laptop.to_openssh() + "\n";
		home.ssh_lists(&ssh);
		std::fs::create_dir(home.tern.parent().expect("a directory")).expect("mkdir");
		std::fs::hard_link(&home.ssh, &home.tern).expect("link");
		assert!(home.keys.pair(&phone, TODAY).is_err());
		assert_eq!(std::fs::read_to_string(&home.ssh).expect("read"), ssh);
		assert!(home.keys.paired().is_err());
		assert!(home.entry(&laptop).is_some(), "authorized_keys still counts");
	}

	#[cfg(windows)]
	#[test]
	fn a_paired_keys_file_others_can_write_counts_for_nothing() {
		let home = Home::new();
		let phone = device();
		assert!(home.keys.pair(&phone, TODAY).expect("pairs"));
		let grant = |rights: &str| {
			let done = std::process::Command::new("icacls")
				.arg(&home.tern)
				.args(["/grant", &format!("*S-1-1-0:({rights})")])
				.output()
				.expect("icacls");
			assert!(done.status.success(), "{done:?}");
		};
		grant("R");
		assert!(home.entry(&phone).is_some(), "public keys are no secret");
		grant("W");
		assert!(home.keys.paired().is_err());
		assert!(home.entry(&phone).is_none());
		assert!(home.keys.pair(&device(), TODAY).is_err());
	}

	#[cfg(unix)]
	#[test]
	fn a_paired_keys_file_others_could_have_written_counts_for_nothing() {
		use std::os::unix::fs::{PermissionsExt as _, symlink};
		let home = Home::new();
		let (laptop, phone) = (device(), device());
		home.ssh_lists(&laptop.to_openssh());
		assert!(home.keys.pair(&phone, TODAY).expect("pairs"));
		let refused = |why: &str| {
			let error = home.keys.paired().expect_err(why).to_string();
			assert!(error.contains(PAIRED), "names the file: {error}");
			assert!(home.keys.pair(&device(), TODAY).is_err(), "{why}: takes no key");
			assert!(home.entry(&phone).is_none(), "{why}");
			assert!(home.entry(&laptop).is_some(), "{why}: authorized_keys still counts");
		};
		let mode = |mode| {
			std::fs::set_permissions(&home.tern, std::fs::Permissions::from_mode(mode))
				.expect("chmod");
		};
		mode(0o602);
		refused("anyone may write it");
		mode(0o644);
		assert!(home.entry(&phone).is_some(), "public keys are no secret");
		let moved = home.tern.with_extension("moved");
		std::fs::rename(&home.tern, &moved).expect("rename");
		symlink(&moved, &home.tern).expect("symlink");
		refused("a link");
		std::fs::remove_file(&home.tern).expect("remove");
		std::fs::create_dir(&home.tern).expect("mkdir");
		refused("a directory");
	}

	#[test]
	fn paired_keys_wait_on_an_authorized_keys_that_cannot_be_read() {
		let home = Home::new();
		let phone = device();
		assert!(home.keys.pair(&phone, TODAY).expect("pairs"));
		std::fs::write(&home.ssh, b"\xff\xfe").expect("not UTF-8");
		assert!(home.entry(&phone).is_none(), "it may restrict the key");
		std::fs::remove_file(&home.ssh).expect("remove");
		assert!(home.entry(&phone).is_some(), "missing, it says nothing");
	}
}
