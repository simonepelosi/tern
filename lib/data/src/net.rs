//! Fetching documents (schemas, catalogs, registry answers) through an
//! on-disk cache, on the caller's thread: callers run it off the UI thread.
//!
//! Only desktop builds reach the network; elsewhere every URL answers
//! [`NetError::Offline`] unless a cached copy exists.

use std::{
	fs, io,
	path::{Path, PathBuf},
	time::Duration,
};

/// Why a document could not be fetched.
#[derive(Debug, thiserror::Error)]
pub enum NetError {
	/// The network may not be used (or is not reachable on this target) and
	/// no copy is cached.
	#[error("offline")]
	Offline,
	/// The server answered with this status.
	#[error("HTTP {0}")]
	Status(u16),
	/// The connection failed.
	#[error("{0}")]
	Transport(String),
	/// Reading a file or the cache failed.
	#[error(transparent)]
	Io(#[from] std::io::Error),
}

/// What [`get`] may do.
#[derive(Clone, Copy, Debug)]
pub struct Fetch<'a> {
	/// The cache folder (created on first need).
	pub cache:   &'a Path,
	/// A cached copy younger than this answers without the network.
	pub max_age: Duration,
	/// The network may be used; offline, any cached copy answers.
	pub online:  bool,
}

/// The most a download may weigh.
#[cfg(desktop)]
const MAX_BODY: u64 = 32 << 20;
/// How long a download may take.
#[cfg(desktop)]
const TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(desktop)]
const USER_AGENT: &str = concat!("Tern/", env!("CARGO_PKG_VERSION"));

/// The bytes at `url`: an `http(s)` URL through the cache, a `file://` URL
/// or a plain path read from disk.
///
/// # Errors
///
/// [`NetError`] when neither the cache, the disk nor the network has it.
pub fn get(url: &str, fetch: Fetch<'_>) -> Result<Vec<u8>, NetError> {
	if !(url.starts_with("http://") || url.starts_with("https://")) {
		return read_local(url);
	}
	let cached = cache_path(fetch.cache, url);
	#[cfg(desktop)]
	if fetch.online {
		if is_fresh(&cached, fetch.max_age) {
			match fs::read(&cached) {
				Ok(bytes) => return Ok(bytes),
				Err(error) => tracing::debug!(url, %error, "cached copy unreadable"),
			}
		}
		return match download(url) {
			Ok(bytes) => {
				if let Err(error) = store(&cached, &bytes) {
					tracing::warn!(url, %error, "could not cache a download");
				}
				Ok(bytes)
			},
			// A stale copy beats none.
			Err(error) => fs::read(&cached).map_err(|_| error),
		};
	}
	match fs::read(&cached) {
		Ok(bytes) => Ok(bytes),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Err(NetError::Offline),
		Err(error) => Err(error.into()),
	}
}

/// Where the cache keeps `url`: a file named by its stable hash.
fn cache_path(cache: &Path, url: &str) -> PathBuf {
	cache.join(format!("{:016x}", stencil_hash::stable_hash(url.as_bytes())))
}

/// A `file://` URL or a plain path, from disk.
fn read_local(url: &str) -> Result<Vec<u8>, NetError> {
	#[cfg(native)]
	{
		let path = url
			.strip_prefix("file://")
			.map_or_else(|| url.to_owned(), percent_decode);
		// `file:///C:/x` on Windows.
		let path = if cfg!(windows) && path.as_bytes().get(2) == Some(&b':') {
			&path[1..]
		} else {
			path.as_str()
		};
		Ok(fs::read(path)?)
	}
	#[cfg(not(native))]
	{
		let _ = url;
		Err(NetError::Offline)
	}
}

/// `%XX` escapes of a `file://` URL's path decoded.
#[cfg(native)]
fn percent_decode(path: &str) -> String {
	let bytes = path.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'%'
			&& let Some(byte) = path
				.get(i + 1..i + 3)
				.and_then(|h| u8::from_str_radix(h, 16).ok())
		{
			out.push(byte);
			i += 3;
		} else {
			out.push(bytes[i]);
			i += 1;
		}
	}
	String::from_utf8_lossy(&out).into_owned()
}

/// Whether the cached copy at `path` is younger than `max_age`.
#[cfg(desktop)]
fn is_fresh(path: &Path, max_age: Duration) -> bool {
	fs::metadata(path)
		.and_then(|m| m.modified())
		.ok()
		.and_then(|modified| modified.elapsed().ok())
		.is_some_and(|age| age < max_age)
}

/// Writes `bytes` to `path` whole or not at all: a temporary file renamed
/// over it.
#[cfg(desktop)]
fn store(path: &Path, bytes: &[u8]) -> io::Result<()> {
	use std::sync::atomic::{AtomicU64, Ordering};
	static NEXT: AtomicU64 = AtomicU64::new(0);
	if let Some(dir) = path.parent() {
		fs::create_dir_all(dir)?;
	}
	let n = NEXT.fetch_add(1, Ordering::Relaxed);
	let temp = path.with_extension(format!("{}.{n}.tmp", std::process::id()));
	fs::write(&temp, bytes)?;
	fs::rename(&temp, path).inspect_err(|_| {
		let _ = fs::remove_file(&temp);
	})
}

/// `GET url` over the network.
#[cfg(desktop)]
fn download(url: &str) -> Result<Vec<u8>, NetError> {
	let config = stencil_thread::ureq::config()
		.timeout_global(Some(TIMEOUT))
		.http_status_as_error(false)
		.user_agent(USER_AGENT)
		.build();
	let agent = stencil_thread::ureq::agent(config);
	let mut response = agent
		.get(url)
		.call()
		.map_err(|e| NetError::Transport(e.to_string()))?;
	let status = response.status().as_u16();
	if !(200..300).contains(&status) {
		return Err(NetError::Status(status));
	}
	response
		.body_mut()
		.with_config()
		.limit(MAX_BODY)
		.read_to_vec()
		.map_err(|e| NetError::Transport(e.to_string()))
}

#[cfg(all(test, desktop))]
mod tests {
	use super::*;

	/// A fresh folder under the system's temporary one.
	fn scratch(name: &str) -> PathBuf {
		let dir =
			std::env::temp_dir().join(format!("stencil-data-net-{name}-{}", std::process::id()));
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();
		dir
	}

	const fn fetch(cache: &Path, max_age: Duration, online: bool) -> Fetch<'_> {
		Fetch { cache, max_age, online }
	}

	#[test]
	fn net_reads_files_and_paths() {
		let dir = scratch("files");
		let file = dir.join("a b.json");
		fs::write(&file, b"{}").unwrap();
		let cache = dir.join("cache");
		let offline = fetch(&cache, Duration::ZERO, false);
		assert_eq!(get(file.to_str().unwrap(), offline).unwrap(), b"{}");
		let url = format!("file://{}", file.to_str().unwrap().replace(' ', "%20"));
		assert_eq!(get(&url, offline).unwrap(), b"{}");
		assert!(matches!(get(dir.join("none").to_str().unwrap(), offline), Err(NetError::Io(_))));
		assert!(!cache.exists(), "local reads skip the cache");
		fs::remove_dir_all(&dir).unwrap();
	}

	#[test]
	fn net_cache_answers_offline_and_when_fresh() {
		let dir = scratch("cache");
		let cache = dir.join("cache");
		let url = "https://schemas.invalid/a.json";
		assert!(matches!(
			get(url, fetch(&cache, Duration::from_secs(3600), false)),
			Err(NetError::Offline)
		));

		store(&cache_path(&cache, url), b"cached").unwrap();
		assert_eq!(fs::read_dir(&cache).unwrap().count(), 1, "no temporary file left");
		// Offline: any copy, however old.
		assert_eq!(get(url, fetch(&cache, Duration::ZERO, false)).unwrap(), b"cached");
		// Online and fresh: the copy, without the network.
		assert_eq!(get(url, fetch(&cache, Duration::from_secs(3600), true)).unwrap(), b"cached");
		// Another URL has its own file.
		let other = "https://schemas.invalid/b.json";
		assert!(matches!(
			get(other, fetch(&cache, Duration::from_secs(3600), false)),
			Err(NetError::Offline)
		));
		fs::remove_dir_all(&dir).unwrap();
	}

	#[test]
	fn net_stale_copy_answers_when_the_download_fails() {
		let dir = scratch("stale");
		let cache = dir.join("cache");
		// Nothing listens on port 1 here: the connection is refused at once.
		let url = "http://127.0.0.1:1/schema.json";
		assert!(matches!(get(url, fetch(&cache, Duration::ZERO, true)), Err(NetError::Transport(_))));
		store(&cache_path(&cache, url), b"stale").unwrap();
		assert_eq!(get(url, fetch(&cache, Duration::ZERO, true)).unwrap(), b"stale");
		fs::remove_dir_all(&dir).unwrap();
	}
}
