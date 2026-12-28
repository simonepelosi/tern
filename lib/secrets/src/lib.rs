//! [`Secrets`]: the app's secure storage (Electron's `safeStorage` plus
//! keychain secrets), the same handle on every driver.
//!
//! [`secrets`] hands out the store of the running driver:
//! - a window: the system's ([`stencil_platform::secrets`], the app id as the
//!   service: the login keychain, Credential Manager, the Secret Service;
//!   unsupported on the web), falling back to one `0600` file per account under
//!   `<state dir>/<app name>/secrets` whenever the system's store fails (no
//!   Secret Service on Linux, a locked keychain the user would not unlock, a
//!   secret too large for Credential Manager), so a secret is never lost to a
//!   missing keyring, and a deletion the failing system missed never brings its
//!   stale copy back once the system answers again; reading a secret the system
//!   holds but keeps locked ([`HostError::Locked`]) fails rather than finding
//!   nothing, while other failures of the system read as nothing (without a
//!   keyring the files hold everything);
//! - a window of a development build the system cannot recognize across
//!   rebuilds (ad-hoc signed or unsigned on macOS, see
//!   [`stencil_platform::secrets::stable_identity`]): the same files under
//!   `<state dir>/<app name>/dev-secrets` only, so rebuilds neither prompt for
//!   keychain access nor lose what earlier builds stored;
//! - a headless session (`shot`, `serve`, tests): a fresh in-memory store per
//!   boot that never touches the system.
//!
//! The app picks the store for its driver with [`boot`] first thing in its
//! own `boot`, and registers the [`Accounts`] extension
//! (`#[app(extensions = [..., stencil_secrets::Accounts])]`), whose
//! `secrets` command word lists the account names (never values) of the
//! latter two (`null` for the system's).
//!
//! Take the handle on the UI thread (in `boot` or a handler) and clone it
//! into workers: a headless session's store belongs to the session's thread,
//! and [`secrets`] called elsewhere gets the process's store (a window's,
//! else an in-memory one).
//!
//! ```ignore
//! pub fn boot(args: &[String], mode: Mode) -> Result<Notes, String> {
//! 	stencil_secrets::boot(mode);
//! 	let secrets = stencil_secrets::secrets();
//! 	…
//! }
//! ```

use std::cell::RefCell;
#[cfg(native)]
use std::{
	collections::BTreeMap,
	fs, io,
	path::Path,
	sync::{
		Arc, LazyLock, Once, OnceLock,
		atomic::{AtomicU64, Ordering},
	},
};

#[cfg(native)]
use parking_lot::Mutex;
#[cfg(native)]
use serde_json::{Value, json};
#[cfg(native)]
use stencil_encoding::hex;
use stencil_platform::HostError;
#[cfg(native)]
use stencil_window::Mode;

mod extension;
mod i18n;

pub use extension::Accounts;

/// Marks what an unprotected store's [`Secrets::encrypt`] produced.
#[cfg(native)]
const MASK_MAGIC: &[u8] = b"stencil-masked:";
/// What an unprotected store's [`Secrets::encrypt`] XORs bytes with (keeps
/// plain text out of snapshots and files; not encryption).
#[cfg(native)]
const MASK: u8 = 0xa5;

/// The process's store once a window chose it ([`use_window_store`]).
#[cfg(native)]
static WINDOW: OnceLock<Secrets> = OnceLock::new();

/// The process's in-memory store, when no window chose one.
#[cfg(native)]
static MEMORY: LazyLock<Secrets> = LazyLock::new(Secrets::memory);

thread_local! {
	/// The store of the headless session running on this thread.
	static SESSION: RefCell<Option<Secrets>> = const { RefCell::new(None) };
}

/// Where a [`Secrets`] keeps secrets.
#[derive(Clone, Debug)]
enum Store {
	/// The system's store, service = the app id.
	Platform,
	/// The system's store, and these files while it fails: a secret in a
	/// file is newer than the system's (a successful system write deletes
	/// the file), so reads try the file first; a deletion the system missed
	/// leaves a marker file that hides the system's stale copy until the
	/// system deletes it too. A secret the system keeps locked is an error,
	/// not missing.
	#[cfg(native)]
	Fallback(Files),
	/// These files alone (development builds).
	#[cfg(native)]
	Files(Files),
	/// Accounts and their secrets in memory (headless sessions; the web has
	/// only the system's).
	#[cfg(native)]
	Memory(Arc<Mutex<BTreeMap<String, Vec<u8>>>>),
}

/// The app's secure storage: secrets per account, and encryption with a key
/// only this user can use.
///
/// Cheap to clone and usable from any thread; every call may block (the
/// system can prompt to unlock the keychain), so call it from a worker in a
/// window.
///
/// [`secrets`] hands out the running driver's store: in a window, the
/// system's (the app id as the service) backed by owner-only files when it
/// fails, or those files alone in a development build the system would
/// re-ask about after every rebuild; in a headless session, a fresh
/// in-memory store per boot that never touches the system. Take it on the
/// UI thread (in `boot` or a handler) and clone it into workers.
#[derive(Clone, Debug)]
pub struct Secrets(Store);

impl Secrets {
	/// A fresh, empty in-memory store.
	#[cfg(native)]
	fn memory() -> Self {
		Self(Store::Memory(Arc::default()))
	}

	/// The system's store for the app id.
	const fn platform() -> Self {
		Self(Store::Platform)
	}

	/// The system service: the app id.
	fn service() -> &'static str {
		&stencil_platform::app_identity().id
	}

	/// The secret stored for `account`, `None` when there is none.
	///
	/// # Errors
	/// [`HostError::Locked`]: the system store holds it but keeps it locked
	/// (the user did not unlock it) and no file holds a newer copy; any
	/// failure of a system store without files to fall back to (a window's
	/// reads other failures as nothing); the platform has none (the web); a
	/// file cannot be read.
	pub fn get(&self, account: &str) -> Result<Option<Vec<u8>>, HostError> {
		match &self.0 {
			Store::Platform => stencil_platform::secrets::get(Self::service(), account),
			#[cfg(native)]
			Store::Fallback(files) => files.get_over(&Platform, account),
			#[cfg(native)]
			Store::Files(files) => files.get(account),
			#[cfg(native)]
			Store::Memory(map) => Ok(map.lock().get(account).cloned()),
		}
	}

	/// Stores `secret` for `account`, replacing any.
	///
	/// # Errors
	/// As [`Secrets::get`], or the secret is too large for the system store
	/// (Windows: 2560 bytes) with no files to fall back to.
	pub fn set(&self, account: &str, secret: &[u8]) -> Result<(), HostError> {
		match &self.0 {
			Store::Platform => stencil_platform::secrets::set(Self::service(), account, secret),
			#[cfg(native)]
			Store::Fallback(files) => files.set_over(&Platform, account, secret),
			#[cfg(native)]
			Store::Files(files) => files.set(account, secret),
			#[cfg(native)]
			Store::Memory(map) => {
				map.lock().insert(account.to_owned(), secret.to_owned());
				Ok(())
			},
		}
	}

	/// Deletes the secret for `account`; whether there was one.
	///
	/// # Errors
	/// As [`Secrets::get`].
	pub fn delete(&self, account: &str) -> Result<bool, HostError> {
		match &self.0 {
			Store::Platform => stencil_platform::secrets::delete(Self::service(), account),
			#[cfg(native)]
			Store::Fallback(files) => files.delete_over(&Platform, account),
			#[cfg(native)]
			Store::Files(files) => files.delete(account),
			#[cfg(native)]
			Store::Memory(map) => Ok(map.lock().remove(account).is_some()),
		}
	}

	/// Encrypts `plain` with the app's per-user key (Electron's
	/// `safeStorage.encryptString`). Development and headless stores, and a
	/// window's while the system's fails, only mask the bytes.
	///
	/// # Errors
	/// As [`Secrets::get`].
	pub fn encrypt(&self, plain: &[u8]) -> Result<Vec<u8>, HostError> {
		match &self.0 {
			Store::Platform => stencil_platform::secrets::encrypt(Self::service(), plain),
			#[cfg(native)]
			Store::Fallback(files) => Ok(files
				.recover(stencil_platform::secrets::encrypt(Self::service(), plain))
				.unwrap_or_else(|| mask(plain))),
			#[cfg(native)]
			_ => Ok(mask(plain)),
		}
	}

	/// Decrypts what [`Secrets::encrypt`] returned.
	///
	/// # Errors
	/// As [`Secrets::get`], or `cipher` did not come from this kind of store
	/// for this user (tampered, another user or machine).
	pub fn decrypt(&self, cipher: &[u8]) -> Result<Vec<u8>, HostError> {
		match &self.0 {
			Store::Platform => stencil_platform::secrets::decrypt(Self::service(), cipher),
			#[cfg(native)]
			Store::Fallback(_) if !cipher.starts_with(MASK_MAGIC) => {
				stencil_platform::secrets::decrypt(Self::service(), cipher)
			},
			#[cfg(native)]
			_ => cipher
				.strip_prefix(MASK_MAGIC)
				.map(|masked| masked.iter().map(|b| b ^ MASK).collect())
				.ok_or_else(|| {
					HostError::Failed(stencil_i18n::tr!("error.unprotected_ciphertext",).into_owned())
				}),
		}
	}

	/// The accounts with a secret, sorted, for a development or in-memory
	/// store; `None` for a window's (the system's are never listed).
	#[cfg_attr(
		wasm,
		expect(clippy::missing_const_for_fn, reason = "the web has only the system store")
	)]
	pub fn accounts(&self) -> Option<Vec<String>> {
		match &self.0 {
			Store::Platform => None,
			#[cfg(native)]
			Store::Fallback(_) => None,
			#[cfg(native)]
			Store::Files(files) => Some(files.accounts()),
			#[cfg(native)]
			Store::Memory(map) => Some(map.lock().keys().cloned().collect()),
		}
	}

	/// The `secrets` command word's answer: the account names of a
	/// development or in-memory store, `null` for a window's.
	#[cfg(native)]
	pub(crate) fn json(&self) -> Value {
		json!(self.accounts())
	}
}

/// `plain` as an unprotected store's [`Secrets::encrypt`] keeps it.
#[cfg(native)]
fn mask(plain: &[u8]) -> Vec<u8> {
	let mut cipher = MASK_MAGIC.to_vec();
	cipher.extend(plain.iter().map(|b| b ^ MASK));
	cipher
}

/// The system store a [`Store::Fallback`] backs with files.
#[cfg(native)]
trait System {
	/// The secret stored for `account`, `None` when there is none.
	fn get(&self, account: &str) -> Result<Option<Vec<u8>>, HostError>;
	/// Stores `secret` for `account`, replacing any.
	fn set(&self, account: &str, secret: &[u8]) -> Result<(), HostError>;
	/// Deletes the secret for `account`; whether there was one.
	fn delete(&self, account: &str) -> Result<bool, HostError>;
}

/// The platform's store, service = the app id.
#[cfg(native)]
struct Platform;

#[cfg(native)]
impl System for Platform {
	fn get(&self, account: &str) -> Result<Option<Vec<u8>>, HostError> {
		stencil_platform::secrets::get(Secrets::service(), account)
	}

	fn set(&self, account: &str, secret: &[u8]) -> Result<(), HostError> {
		stencil_platform::secrets::set(Secrets::service(), account, secret)
	}

	fn delete(&self, account: &str) -> Result<bool, HostError> {
		stencil_platform::secrets::delete(Secrets::service(), account)
	}
}

/// A directory with one owner-only file per account, named by the
/// account's bytes in lowercase hex (any account name is one safe path
/// component); as a [`Store::Fallback`]'s, also an empty
/// `<name>.deleted` marker per deletion the system missed.
#[cfg(native)]
#[derive(Clone, Debug)]
struct Files(Arc<Path>);

#[cfg(native)]
impl Files {
	/// `account`'s secret, `None` when it has no file.
	fn get(&self, account: &str) -> Result<Option<Vec<u8>>, HostError> {
		let path = self.0.join(file_name(account));
		match fs::read(&path) {
			Ok(secret) => Ok(Some(secret)),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(e) => Err(file_failure(&path, &e)),
		}
	}

	/// Replaces `account`'s file with `secret`.
	fn set(&self, account: &str, secret: &[u8]) -> Result<(), HostError> {
		self.write(&file_name(account), secret)
	}

	/// Deletes `account`'s file; whether there was one.
	fn delete(&self, account: &str) -> Result<bool, HostError> {
		self.remove(&file_name(account))
	}

	/// Replaces file `name` with `bytes`: written owner-only to a temporary
	/// file of this write's own, then renamed over, so readers never see half
	/// a secret and concurrent writes never share a file.
	fn write(&self, name: &str, bytes: &[u8]) -> Result<(), HostError> {
		static WRITES: AtomicU64 = AtomicU64::new(0);
		let write = WRITES.fetch_add(1, Ordering::Relaxed);
		let dir = &self.0;
		let path = dir.join(name);
		let tmp = dir.join(format!("{}.{write}.tmp", std::process::id()));
		stencil_os::fs::private_dirs()
			.recursive(true)
			.create(dir)
			.map_err(|e| file_failure(dir, &e))?;
		// Not `create_new`: a crashed process with the same id may have left
		// this name behind.
		let mut file = stencil_os::fs::private_files()
			.write(true)
			.create(true)
			.truncate(true)
			.open(&tmp)
			.map_err(|e| file_failure(&tmp, &e))?;
		io::Write::write_all(&mut file, bytes)
			.and_then(|()| fs::rename(&tmp, &path))
			.map_err(|e| {
				let _ = fs::remove_file(&tmp);
				file_failure(&path, &e)
			})
	}

	/// Deletes file `name`; whether there was one.
	fn remove(&self, name: &str) -> Result<bool, HostError> {
		let path = self.0.join(name);
		match fs::remove_file(&path) {
			Ok(()) => Ok(true),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
			Err(e) => Err(file_failure(&path, &e)),
		}
	}

	/// Whether a deletion of `account` the system missed is pending.
	fn is_deleted(&self, account: &str) -> bool {
		self.0.join(deleted_name(account)).exists()
	}

	/// Marks `account` deleted (the system still holds a copy) or clears
	/// the mark.
	fn mark_deleted(&self, account: &str, deleted: bool) -> Result<(), HostError> {
		let name = deleted_name(account);
		if deleted {
			self.write(&name, &[])
		} else {
			self.remove(&name).map(drop)
		}
	}

	/// [`Store::Fallback`]'s read: `account`'s file (newer than the
	/// system's copy), else nothing when a deletion the system missed is
	/// pending (finished now if the system answers), else the system's: a
	/// copy it keeps locked is an error (a caller taking it for missing would
	/// sign out, or replace a key), any other failure reads as nothing.
	fn get_over(&self, system: &impl System, account: &str) -> Result<Option<Vec<u8>>, HostError> {
		if let Some(secret) = self.get(account)? {
			return Ok(Some(secret));
		}
		if self.is_deleted(account) {
			if self.recover(system.delete(account)).is_some() {
				self.mark_deleted(account, false)?;
			}
			return Ok(None);
		}
		match system.get(account) {
			Err(locked @ HostError::Locked(_)) => Err(locked),
			read => Ok(self.recover(read).flatten()),
		}
	}

	/// [`Store::Fallback`]'s write: into the system, dropping the file and
	/// deletion mark that would shadow it, else into the file.
	fn set_over(&self, system: &impl System, account: &str, secret: &[u8]) -> Result<(), HostError> {
		match self.recover(system.set(account, secret)) {
			Some(()) => {
				self.delete(account)?;
			},
			None => self.set(account, secret)?,
		}
		self.mark_deleted(account, false)
	}

	/// [`Store::Fallback`]'s deletion: the file, and the system's copy, or
	/// a mark hiding that copy while the system fails; whether there was a
	/// secret (one the failing system holds is not known).
	fn delete_over(&self, system: &impl System, account: &str) -> Result<bool, HostError> {
		let filed = self.delete(account)?;
		let kept = self.recover(system.delete(account));
		self.mark_deleted(account, kept.is_none())?;
		Ok(filed || kept.unwrap_or(false))
	}

	/// The accounts with a file, sorted.
	fn accounts(&self) -> Vec<String> {
		// Missing directory: nothing stored yet. In-flight temporary files
		// (`<pid>.<write>.tmp`) do not decode.
		let mut accounts: Vec<String> = fs::read_dir(&self.0)
			.into_iter()
			.flatten()
			.filter_map(|entry| account_name(entry.ok()?.file_name().to_str()?))
			.collect();
		accounts.sort();
		accounts
	}

	/// The system store's answer, `None` when it failed and these files
	/// take over (said once per process on stderr).
	fn recover<T>(&self, result: Result<T, HostError>) -> Option<T> {
		static SAID: Once = Once::new();
		result
			.inspect_err(|e| {
				SAID.call_once(|| {
					tracing::warn!(
						error = %e,
						path = %self.0.display(),
						"the system's secret store failed; keeping secrets in owner-only files"
					);
				});
			})
			.ok()
	}
}

/// `account`'s file name in a [`Files`] directory: its bytes in lowercase
/// hex.
#[cfg(native)]
fn file_name(account: &str) -> String {
	hex::encode(account.as_bytes())
}

/// The name of the mark of a deletion of `account` a [`Store::Fallback`]'s
/// system missed.
#[cfg(native)]
fn deleted_name(account: &str) -> String {
	format!("{}.deleted", file_name(account))
}

/// The account a [`Files`] directory's file `name` holds, `None` for other
/// files.
#[cfg(native)]
fn account_name(name: &str) -> Option<String> {
	String::from_utf8(hex::decode(name.as_bytes())?).ok()
}

/// `e` on `path` as a store failure.
#[cfg(native)]
fn file_failure(path: &Path, e: &io::Error) -> HostError {
	HostError::Failed(stencil_i18n::tr!(
		"error.file",
		path = path.to_string_lossy(),
		error = e.to_string(),
	))
}

/// The running driver's secure storage (see [`Secrets`]): the headless
/// session's on its thread, else the process's (a window's, the system's
/// on the web, an in-memory one otherwise).
pub fn secrets() -> Secrets {
	SESSION.with_borrow(Clone::clone).unwrap_or_else(|| {
		#[cfg(wasm)]
		{
			Secrets::platform()
		}
		#[cfg(native)]
		{
			WINDOW.get().unwrap_or(&MEMORY).clone()
		}
	})
}

/// Picks the store [`secrets`] hands out for a boot in `mode`: a window's
/// ([`use_window_store`]), or a fresh in-memory one for the headless
/// session on this thread.
///
/// Call it first thing in the app's `boot`, on the thread that boots (the web
/// has only the system's store).
#[cfg(native)]
pub fn boot(mode: Mode) {
	match mode {
		Mode::Window => use_window_store(),
		Mode::Headless => headless(),
	}
}

/// Switches the process's secret store to window mode.
///
/// The process's store becomes the system's backed by files
/// under the app's state directory, or, when the system would not recognize
/// this build after a rebuild
/// ([`stencil_platform::secrets::stable_identity`]), the development files
/// there alone. Without a home directory: the system's alone, or memory.
/// [`boot`] calls it for a window; a process without one (a daemon) calls it
/// to share the window's store.
#[cfg(native)]
pub fn use_window_store() {
	WINDOW.get_or_init(|| {
		let state =
			stencil_os::user::Env::current().state_dir(&stencil_platform::app_identity().name);
		match (stencil_platform::secrets::stable_identity(), state) {
			(true, Some(dir)) => Secrets(Store::Fallback(Files(dir.join("secrets").into()))),
			(true, None) => Secrets::platform(),
			(false, Some(dir)) => Secrets(Store::Files(Files(dir.join("dev-secrets").into()))),
			(false, None) => MEMORY.clone(),
		}
	});
}

/// A headless boot: a fresh in-memory store for this thread's session.
#[cfg(native)]
fn headless() {
	SESSION.set(Some(Secrets::memory()));
}

#[cfg(all(test, native))]
mod tests {
	use super::*;

	/// A system store whose every call fails while it has a failure.
	#[derive(Default)]
	struct Flaky {
		/// Accounts and their secrets.
		secrets: Mutex<BTreeMap<String, Vec<u8>>>,
		/// What every call fails with.
		failure: Mutex<Option<HostError>>,
	}

	impl Flaky {
		/// Every call fails with `failure` from now on (`None`: they work).
		fn fail(&self, failure: Option<HostError>) {
			*self.failure.lock() = failure;
		}

		/// Fails while it has a failure.
		fn up(&self) -> Result<(), HostError> {
			self.failure.lock().clone().map_or(Ok(()), Err)
		}
	}

	/// No Secret Service at all.
	fn down() -> HostError {
		HostError::Failed("no Secret Service".to_owned())
	}

	/// A keyring that stayed locked over the secret.
	fn locked() -> HostError {
		HostError::Locked("the keyring holding it is locked".to_owned())
	}

	impl System for Flaky {
		fn get(&self, account: &str) -> Result<Option<Vec<u8>>, HostError> {
			self.up()?;
			Ok(self.secrets.lock().get(account).cloned())
		}

		fn set(&self, account: &str, secret: &[u8]) -> Result<(), HostError> {
			self.up()?;
			self
				.secrets
				.lock()
				.insert(account.to_owned(), secret.to_owned());
			Ok(())
		}

		fn delete(&self, account: &str) -> Result<bool, HostError> {
			self.up()?;
			Ok(self.secrets.lock().remove(account).is_some())
		}
	}

	/// Fallback files in a fresh directory (kept alive by the guard).
	fn files() -> (tempfile::TempDir, Files) {
		let dir = tempfile::tempdir().expect("temp dir");
		let files = Files(dir.path().join("secrets").into());
		(dir, files)
	}

	#[test]
	fn fallback_secrets_written_while_the_system_fails_win_until_it_takes_them() {
		let (_dir, files) = files();
		let system = Flaky::default();
		files.set_over(&system, "session", b"old").expect("set");
		system.fail(Some(down()));
		files
			.set_over(&system, "session", b"new")
			.expect("set to the file");
		system.fail(None);
		assert_eq!(
			files.get_over(&system, "session"),
			Ok(Some(b"new".to_vec())),
			"the file is newer"
		);

		files.set_over(&system, "session", b"newer").expect("set");
		assert_eq!(files.get("session"), Ok(None), "the system holds it: no file shadows it");
		assert_eq!(files.get_over(&system, "session"), Ok(Some(b"newer".to_vec())));
	}

	#[test]
	fn fallback_secrets_deleted_while_the_system_fails_stay_deleted() {
		let (_dir, files) = files();
		let system = Flaky::default();
		files.set_over(&system, "session", b"old").expect("set");
		system.fail(Some(down()));
		files.delete_over(&system, "session").expect("delete");
		assert_eq!(files.get_over(&system, "session"), Ok(None));

		system.fail(None);
		assert_eq!(files.get_over(&system, "session"), Ok(None), "the stale copy stays hidden");
		assert_eq!(system.secrets.lock().get("session"), None, "and is deleted once it answers");
		assert!(!files.is_deleted("session"));
		assert_eq!(files.accounts(), Vec::<String>::new(), "marks are not accounts");

		system.fail(Some(down()));
		files.delete_over(&system, "session").expect("delete");
		files
			.set_over(&system, "session", b"again")
			.expect("set to the file");
		assert!(!files.is_deleted("session"), "a write clears the mark");
		system.fail(None);
		assert_eq!(files.get_over(&system, "session"), Ok(Some(b"again".to_vec())));
	}

	#[test]
	fn concurrent_writes_of_one_account_all_succeed_and_never_mix() {
		let (_dir, files) = files();
		std::thread::scope(|scope| {
			for writer in 0..8 {
				let files = &files;
				stencil_thread::Builder::new("secrets-writer", stencil_thread::Qos::User)
					.spawn_scoped(scope, move || {
						for _ in 0..100 {
							files.set("session", &[writer; 4096]).expect("set");
							let secret = files.get("session").expect("get").expect("a secret");
							assert_eq!(secret.len(), 4096, "a whole secret");
							assert!(secret.iter().all(|b| *b == secret[0]), "one writer's secret");
						}
					})
					.expect("a writer");
			}
		});
		let left = fs::read_dir(&files.0).expect("the directory").count();
		assert_eq!(left, 1, "no temporary file stays behind");
	}

	#[test]
	fn a_secret_the_system_keeps_locked_is_an_error_not_missing() {
		let (_dir, files) = files();
		let system = Flaky::default();
		files.set_over(&system, "session", b"kept").expect("set");
		system.fail(Some(locked()));
		assert_eq!(files.get_over(&system, "session"), Err(locked()));
		system.fail(Some(down()));
		assert_eq!(files.get_over(&system, "session"), Ok(None), "no keyring holds nothing");

		system.fail(Some(locked()));
		files
			.set_over(&system, "session", b"newer")
			.expect("set to the file");
		assert_eq!(
			files.get_over(&system, "session"),
			Ok(Some(b"newer".to_vec())),
			"a copy the locked keyring would not take reads from the file"
		);
	}
}
