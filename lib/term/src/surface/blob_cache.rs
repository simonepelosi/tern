//! TSP blobs on disk ([`crate::Config::blob_cache`]): a content-addressed
//! folder of `<sha256 hex>` files holding every blob a screen received.
//!
//! Snapshots carry surface documents but not their blobs, so a restored
//! screen (a window attaching to its daemon, a pane restored after a crash)
//! reads the images its documents name back from here instead of waiting for
//! a program that sent them once and won't again. The bytes are the ones the
//! program transmitted, so this works for programs on other hosts (ssh) too.
//! A `blobs` query looks ids the screen doesn't hold up here as well, so a
//! program on this machine may write a blob as a file (Tern's
//! `TERN_BLOB_DIR`) and ask for it instead of sending it.
//! Files are written off the parsing thread, atomically (temp file, rename),
//! and verified against their name when read; [`prune`] bounds the folder.

use std::{fs, path::Path, sync::Arc, time::SystemTime};

use stencil_image::picture_type;
#[cfg(native)]
use stencil_thread::{Qos, blocking};

use super::{MAX_BLOB, sha256_hex};

/// Whether `id` is a blob id: 64 lowercase hex digits, so it is safe as a
/// file name. Ids read from documents are program-controlled.
pub(crate) fn is_id(id: &str) -> bool {
	id.len() == 64
		&& id
			.bytes()
			.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Keeps blob `id` in `dir` unless it is there already, on a background
/// thread; failures (no space, no folder) only cost the blob's survival.
pub(crate) fn save(dir: &Path, id: &str, bytes: Arc<[u8]>) {
	if !is_id(id) {
		return;
	}
	let path = dir.join(id);
	let dir = dir.to_owned();
	let save = move || {
		if !path.exists()
			&& let Err(e) = write(&dir, &path, &bytes)
		{
			tracing::warn!(path = %path.display(), error = %e, "cannot cache surface blob");
		}
	};
	#[cfg(native)]
	if let Err(error) = blocking::run(Qos::Background, save) {
		tracing::warn!(%error, "cannot queue the surface blob write");
	}
	#[cfg(wasm)]
	save();
}

/// Writes `bytes` to `path` through a temporary file in `dir`, so a reader
/// never sees a partial blob.
fn write(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
	let _span = tracing::debug_span!("blob_save", bytes = bytes.len()).entered();
	fs::create_dir_all(dir)?;
	let tmp = path.with_extension(format!("tmp{}", std::process::id()));
	fs::write(&tmp, bytes)?;
	fs::rename(&tmp, path).inspect_err(|_| {
		let _ = fs::remove_file(&tmp);
	})
}

/// Blob `id` from `dir` with the MIME type its bytes show
/// ([`picture_type`]), when the file is there, at most [`MAX_BLOB`] bytes
/// and still hashes to `id`. Reading marks it used for [`prune`].
pub(crate) fn load(dir: &Path, id: &str) -> Option<(String, Arc<[u8]>)> {
	let _span = tracing::debug_span!("blob_load").entered();
	if !is_id(id) {
		return None;
	}
	let path = dir.join(id);
	let file = fs::File::open(&path)
		.inspect_err(|e| {
			if e.kind() != std::io::ErrorKind::NotFound {
				tracing::warn!(path = %path.display(), error = %e, "cannot open cached surface blob");
			}
		})
		.ok()?;
	let meta = file
		.metadata()
		.inspect_err(|e| {
			tracing::warn!(path = %path.display(), error = %e, "cannot inspect cached surface blob");
		})
		.ok()?;
	if !meta.is_file() || usize::try_from(meta.len()).ok()? > MAX_BLOB {
		return None;
	}
	let bytes = fs::read(&path)
		.inspect_err(|e| {
			tracing::warn!(path = %path.display(), error = %e, "cannot read cached surface blob");
		})
		.ok()?;
	if sha256_hex(&bytes) != id {
		tracing::warn!(path = %path.display(), "cached surface blob checksum mismatch");
		return None;
	}
	if let Err(e) = file.set_modified(SystemTime::now()) {
		tracing::debug!(path = %path.display(), error = %e, "cannot refresh cached surface blob");
	}
	Some((
		picture_type(&bytes)
			.map_or("", stencil_filetype::FileType::mime)
			.to_owned(),
		bytes.into(),
	))
}

/// Deletes the least recently used blobs in `dir` until the rest fit in
/// `max_bytes`.
///
/// Use is the modification time, which [`load`] refreshes; temporary files
/// a crashed writer left go too. Embedders call it now and then, off the UI
/// thread (Tern: when its daemon starts).
///
/// # Errors
/// `dir` can't be listed (a missing folder is not an error).
pub fn prune(dir: &Path, max_bytes: u64) -> std::io::Result<()> {
	let _span = tracing::debug_span!("blob_prune", path = %dir.display(), max_bytes).entered();
	let entries = match fs::read_dir(dir) {
		Ok(entries) => entries,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(error) => return Err(error),
	};
	let mut blobs = Vec::new();
	for entry in entries.flatten() {
		let name = entry.file_name();
		let Some(name) = name.to_str() else { continue };
		let Ok(meta) = entry.metadata() else { continue };
		let used = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
		if !is_id(name) {
			// An hour-old temporary file's writer is gone; a newer one may be
			// mid-write.
			let stale = used.elapsed().is_ok_and(|age| age.as_secs() > 3600);
			if name.contains(".tmp") && stale {
				let _ = fs::remove_file(entry.path());
			}
			continue;
		}
		blobs.push((used, meta.len(), entry.path()));
	}
	let mut total: u64 = blobs.iter().map(|(_, len, _)| len).sum();
	blobs.sort_unstable_by_key(|(used, ..)| *used);
	for (_, len, path) in blobs {
		if total <= max_bytes {
			break;
		}
		if fs::remove_file(&path).is_ok() {
			total -= len;
		}
	}
	Ok(())
}
