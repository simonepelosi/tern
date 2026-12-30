//! The ACP registry's index, cached under `cache/`: the built-in agents'
//! adapter versions, and the icons of those without one of their own.

use std::{
	fs, io,
	path::{Path, PathBuf},
	sync::atomic::{AtomicU64, Ordering},
	time::{Duration, SystemTime},
};

use serde::Deserialize;

use crate::{Dirs, catalog::BUILTINS};

/// Where the registry's index lives.
pub const REGISTRY_URL: &str =
	"https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

/// How old a cached index may get before it is fetched again.
pub const STALE: Duration = Duration::from_hours(1);

/// The largest icon kept.
const ICON_LIMIT: u64 = 256 * 1024;

/// The largest index read.
const INDEX_LIMIT: u64 = 16 * 1024 * 1024;

/// The registry's index (unknown fields are ignored).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Registry {
	/// The index format's version.
	#[serde(default)]
	pub version: String,
	/// Its agents.
	pub agents:  Vec<Entry>,
}

/// One agent the registry lists.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Entry {
	/// Its id (`claude-acp`).
	pub id:           String,
	/// Its icon's URL.
	#[serde(default)]
	pub icon:         Option<String>,
	/// The ways to get it.
	pub distribution: Distribution,
}

/// The ways to get an agent (the others the registry lists are ignored).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Distribution {
	/// An npm package run with `npx`.
	#[serde(default)]
	pub npx: Option<Package>,
}

/// An npm package `npx` runs.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Package {
	/// The package spec, often with its version (`@scope/name@1.2.3`).
	pub package: String,
}

impl Registry {
	/// The entry with `id`.
	pub fn get(&self, id: &str) -> Option<&Entry> {
		self.agents.iter().find(|entry| entry.id == id)
	}
}

/// Why the registry couldn't be fetched.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
	/// The request failed.
	#[error("{}", stencil_i18n::tr!("error.registry_fetch", error = _0.as_str()))]
	Http(String),
	/// The answer isn't a registry index.
	#[error("{}", stencil_i18n::tr!("error.registry_malformed", error = _0.to_string()))]
	Parse(#[from] serde_json::Error),
	/// The cache couldn't be written.
	#[error("{}", stencil_i18n::tr!("error.registry_cache", error = _0.to_string()))]
	Io(#[from] io::Error),
}

/// The cached index and when it was fetched; `None` when there is none or it
/// can't be read.
pub fn load(dirs: &Dirs) -> Option<(Registry, SystemTime)> {
	let path = index_path(dirs);
	let bytes = match fs::read(&path) {
		Ok(bytes) => bytes,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
		Err(e) => {
			tracing::warn!(path = %path.display(), error = %e, "cannot read the cached ACP registry");
			return None;
		},
	};
	let registry = serde_json::from_slice(&bytes)
		.inspect_err(|e| {
			tracing::warn!(path = %path.display(), error = %e, "cached ACP registry is malformed");
		})
		.ok()?;
	let fetched = fs::metadata(&path)
		.and_then(|meta| meta.modified())
		.unwrap_or(SystemTime::UNIX_EPOCH);
	Some((registry, fetched))
}

/// Fetches the index, caches it, and caches the SVG icons of the built-ins
/// without a named icon, when not cached yet (each ≤ 256 KiB; a failed icon
/// is skipped).
pub fn fetch(dirs: &Dirs, user_agent: &str) -> Result<Registry, RegistryError> {
	let _span = tracing::debug_span!("acp_registry_fetch").entered();
	let agent = http_agent(user_agent);
	let bytes = get(&agent, REGISTRY_URL, INDEX_LIMIT).map_err(RegistryError::Http)?;
	let registry: Registry = serde_json::from_slice(&bytes)?;
	write_atomic(&index_path(dirs), &bytes)?;
	let svg = |url: &&str| {
		Path::new(url)
			.extension()
			.is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
	};
	for id in BUILTINS
		.iter()
		.filter(|b| b.icon.is_none())
		.map(|b| b.registry)
	{
		let Some(url) = registry.get(id).and_then(|e| e.icon.as_deref()).filter(svg) else {
			continue;
		};
		let path = icon_path(dirs, id);
		if path.exists() {
			continue;
		}
		match get(&agent, url, ICON_LIMIT) {
			Ok(svg) => write_atomic(&path, &svg)?,
			Err(error) => tracing::debug!(%id, %error, "skipping ACP registry icon"),
		}
	}
	tracing::info!(agents = registry.agents.len(), "ACP registry fetched");
	Ok(registry)
}

/// Where the registry's icon for `id` is cached.
pub fn icon_path(dirs: &Dirs, id: &str) -> PathBuf {
	dirs.cache.join("icons").join(format!("{id}.svg"))
}

/// The HTTP agent for the registry and release notes: rustls with the
/// platform's trust store, connecting within 10 s, each request done within 30
/// s.
pub(crate) fn http_agent(user_agent: &str) -> ureq::Agent {
	let config = stencil_thread::ureq::config()
		.timeout_global(Some(Duration::from_secs(30)))
		.timeout_connect(Some(Duration::from_secs(10)))
		.user_agent(user_agent)
		.build();
	stencil_thread::ureq::agent(config)
}

/// `url`'s body, at most `limit` bytes.
pub(crate) fn get(agent: &ureq::Agent, url: &str, limit: u64) -> Result<Vec<u8>, String> {
	agent
		.get(url)
		.call()
		.and_then(|mut response| response.body_mut().with_config().limit(limit).read_to_vec())
		.map_err(|e| e.to_string())
}

/// The cached index.
fn index_path(dirs: &Dirs) -> PathBuf {
	dirs.cache.join("registry.json")
}

/// Writes `bytes` to `path` through a temp file of this write's own and a
/// rename, creating its directory.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent)?;
	}
	static WRITES: AtomicU64 = AtomicU64::new(0);
	let write = WRITES.fetch_add(1, Ordering::Relaxed);
	let tmp = path.with_added_extension(format!("{}-{write}.tmp", std::process::id()));
	fs::write(&tmp, bytes)?;
	fs::rename(&tmp, path).inspect_err(|_| {
		let _ = fs::remove_file(&tmp);
	})
}
