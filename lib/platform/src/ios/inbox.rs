//! The inbox of the app's share extension: `Inbox` in the container of the
//! app group the bundle's `Info.plist` names (`StencilAppGroup`), where the
//! extension writes a share under `Inbox/.<id>` and renames it to
//! `Inbox/<id>` once complete, image `n` (in the order the user picked them)
//! at `<id>/<n>/<name>` and the links and text, UTF-8, at `<id>/text`; ids
//! sort by time (Tern's extension:
//! tools/ios/extensions/shared/Inbox.swift). [`drain`] moves the complete
//! shares into the app's temporary storage, `Received/<id>`, for the app to
//! read and leave. A bundle that names no group has no inbox.

use std::{
	ffi::OsString,
	fs,
	io::ErrorKind,
	path::{Path, PathBuf},
	sync::LazyLock,
	time::{Duration, SystemTime},
};

use objc2_foundation::{NSBundle, NSFileManager, NSString, NSTemporaryDirectory};

use crate::ShareData;

/// How old a received share must be before the next share clears it: the
/// app may still be reading (uploading) it until then.
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);
/// How old a share still being written is taken for abandoned (its
/// extension was stopped): no extension writes for that long.
const ABANDONED: Duration = Duration::from_secs(60 * 60);

/// Moves the complete shares out of the inbox, oldest first, and returns
/// them, their files absolute and in the order the user picked them. Clears
/// abandoned shares from the inbox and, when a share arrives, received ones
/// over a day old.
pub(super) fn drain() -> Vec<ShareData> {
	let Some(inbox) = inbox() else {
		return Vec::new();
	};
	// Missing until the extension's first share.
	let Ok(entries) = fs::read_dir(inbox) else {
		return Vec::new();
	};
	let mut ids = Vec::new();
	for entry in entries.flatten() {
		let id = entry.file_name();
		if id.as_encoded_bytes().starts_with(b".") {
			if older(&entry.path(), ABANDONED) {
				tracing::debug!("removing an abandoned share");
				remove(&entry.path());
			}
		} else {
			ids.push(id);
		}
	}
	if ids.is_empty() {
		return Vec::new();
	}
	ids.sort_unstable();
	let received = PathBuf::from(NSTemporaryDirectory().to_string()).join("Received");
	clear(&received);
	if let Err(error) = fs::create_dir_all(&received) {
		tracing::warn!(%error, "cannot make the directory of received shares");
		return Vec::new();
	}
	ids.into_iter()
		.filter_map(|id| take(inbox, &received, id))
		.collect()
}

/// Moves share `id` from `inbox` into `received`, returning what it holds;
/// None when it cannot be moved or holds nothing.
fn take(inbox: &Path, received: &Path, id: OsString) -> Option<ShareData> {
	let dir = received.join(&id);
	if let Err(error) = fs::rename(inbox.join(&id), &dir) {
		tracing::warn!(%error, "cannot move a share out of the inbox");
		return None;
	}
	// Its day in `Received` counts from now, not from when it was shared.
	if let Err(error) = fs::File::open(&dir).and_then(|dir| dir.set_modified(SystemTime::now())) {
		tracing::debug!(%error, "cannot date a received share");
	}
	let share = ShareData { text: text(&dir), files: files(&dir), ..ShareData::default() };
	if share.is_empty() {
		tracing::warn!("an empty share");
		remove(&dir);
		return None;
	}
	tracing::info!(files = share.files.len(), text = share.text.is_some(), "received a share");
	Some(share)
}

/// The links and text of share `dir`, when it has any.
fn text(dir: &Path) -> Option<String> {
	match fs::read_to_string(dir.join("text")) {
		Ok(text) => Some(text).filter(|text| !text.trim().is_empty()),
		Err(error) if error.kind() == ErrorKind::NotFound => None,
		Err(error) => {
			tracing::warn!(%error, "cannot read a share's text");
			None
		},
	}
}

/// The files of share `dir`: those in its directories `0`, `1`, … in that
/// order.
fn files(dir: &Path) -> Vec<PathBuf> {
	let Ok(entries) = fs::read_dir(dir) else {
		return Vec::new();
	};
	let mut slots: Vec<(usize, PathBuf)> = entries
		.flatten()
		.filter_map(|entry| Some((entry.file_name().to_str()?.parse().ok()?, entry.path())))
		.collect();
	slots.sort_unstable();
	slots
		.into_iter()
		.flat_map(|(_, slot)| {
			let mut files: Vec<PathBuf> = fs::read_dir(slot)
				.into_iter()
				.flatten()
				.flatten()
				.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
				.map(|entry| entry.path())
				.collect();
			files.sort_unstable();
			files
		})
		.collect()
}

/// The inbox, when the bundle names an app group the app belongs to.
fn inbox() -> Option<&'static Path> {
	static INBOX: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
		let key = NSString::from_str("StencilAppGroup");
		let group = NSBundle::mainBundle()
			.objectForInfoDictionaryKey(&key)?
			.downcast::<NSString>()
			.ok()?;
		let Some(container) =
			NSFileManager::defaultManager().containerURLForSecurityApplicationGroupIdentifier(&group)
		else {
			tracing::warn!(%group, "the app is not in its app group: shares cannot reach it");
			return None;
		};
		Some(container.to_file_path()?.join("Inbox"))
	});
	INBOX.as_deref()
}

/// Removes the received shares older than [`KEEP`].
fn clear(received: &Path) {
	let Ok(entries) = fs::read_dir(received) else {
		return;
	};
	for entry in entries.flatten() {
		if older(&entry.path(), KEEP) {
			remove(&entry.path());
		}
	}
}

/// Whether `path` was last modified more than `age` ago.
fn older(path: &Path, age: Duration) -> bool {
	fs::symlink_metadata(path)
		.and_then(|metadata| metadata.modified())
		.ok()
		.and_then(|modified| modified.elapsed().ok())
		.is_some_and(|elapsed| elapsed > age)
}

/// Removes the file or directory `path`.
fn remove(path: &Path) {
	let removed = if path.is_dir() {
		fs::remove_dir_all(path)
	} else {
		fs::remove_file(path)
	};
	if let Err(error) = removed {
		tracing::warn!(%error, "cannot remove an old share");
	}
}
