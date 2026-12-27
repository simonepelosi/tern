//! Ghidra 12+ (`PyGhidra`) backend discovery, auto-provisioning, and runtime
//! resolution.
//!
//! Layout and marker files inside `<store_root>/ghidra` stay compatible with
//! `/work/pi` (`~/.omp/agent/ghidra`):
//! - Managed Ghidra: `<store_root>/ghidra/ghidra_12.2_PUBLIC` (marked by
//!   `.omp-ready`)
//! - Managed Temurin JDK 25+: `<store_root>/ghidra/jdk/<release>` (marked by
//!   `.omp-ready`)
//! - Managed `PyGhidra` venv: `<store_root>/ghidra/pyghidra-<ver>` (marked by
//!   `.omp-ready`)

use std::{
	cmp::Ordering,
	env,
	ffi::OsString,
	fmt::Write as _,
	fs::{self, File, OpenOptions},
	io::{self, Read as _, Write as _},
	path::{Path, PathBuf},
	process::Command,
	sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering},
	time::{Duration, Instant},
};

use flate2::read::GzDecoder;
use parking_lot::{Mutex, MutexGuard};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use stencil_hash::HashSet;
use stencil_os::path as os_path;
use tar::Archive as TarArchive;
use tracing::{info, warn};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::{
	error::{DisasmError, Result},
	types::{BackendConfig, BackendId, BackendProbe, ProgressEvent, WorkerRuntime},
};

/// Embedded Python worker script implementing the NDJSON v2 protocol for Ghidra
/// 12+ (`PyGhidra`).
pub const WORKER_SCRIPT: &str = include_str!("../workers/ghidra_worker.py");

/// Pinned Ghidra release whose `PyGhidra` and Java APIs are verified against
/// [`WORKER_SCRIPT`].
const GHIDRA_VERSION: &str = "12.2";
const GHIDRA_TAG: &str = "Ghidra_12.2_build";
const GHIDRA_ASSET: &str = "ghidra_12.2_PUBLIC_20261016.zip";
const GHIDRA_SHA256: &str = "2c2cd776db3c1f6a097ba418922378ac3649cadd5e844a6f5f088ae628a7be67";
const GHIDRA_DIR_NAME: &str = "ghidra_12.2_PUBLIC";
const READY_MARKER: &str = ".omp-ready";
const USER_AGENT: &str = "Tern-Disasm/1.0";

/// Homebrew Ghidra installs. Linuxbrew only on Linux: elsewhere `/home` may
/// be an automounter (macOS autofs), where each failed lookup stalls.
const HOMEBREW_GHIDRA_DIRS: &[&str] = &[
	"/opt/homebrew/opt/ghidra/libexec",
	"/usr/local/opt/ghidra/libexec",
	#[cfg(target_os = "linux")]
	"/home/linuxbrew/.linuxbrew/opt/ghidra/libexec",
];

static INSTALL_LOCK: Mutex<()> = Mutex::new(());
static NATIVES_ATTEMPTED: AtomicBool = AtomicBool::new(false);
static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

/// Whether the current host OS and CPU architecture support Ghidra and Temurin
/// JDK provisioning.
#[must_use]
pub fn host_supported() -> bool {
	matches!(
		(env::consts::OS, env::consts::ARCH),
		("macos" | "linux", "x86_64" | "aarch64") | ("windows", "x86_64")
	)
}

/// Distribution directory name for the current host's Ghidra native
/// executables.
fn ghidra_natives_platform() -> Option<&'static str> {
	match (env::consts::OS, env::consts::ARCH) {
		("macos", "aarch64") => Some("mac_arm_64"),
		("macos", "x86_64") => Some("mac_x86_64"),
		("linux", "aarch64") => Some("linux_arm_64"),
		("linux", "x86_64") => Some("linux_x86_64"),
		("windows", "x86_64") => Some("win_x86_64"),
		_ => None,
	}
}

/// Fast, non-downloading probe for a usable Ghidra 12+ installation with
/// `PyGhidra`.
#[must_use]
pub fn probe(config: &BackendConfig) -> BackendProbe {
	let provisionable = host_supported() && config.auto_provision_ghidra;

	if let Some(configured) = config.ghidra_install_dir.as_deref()
		&& !configured.as_os_str().is_empty()
	{
		let dir = resolve_path(configured);
		return match detect_ghidra_version(&dir) {
			Some(version) => BackendProbe {
				backend: BackendId::Ghidra,
				available: true,
				provisionable,
				install_dir: Some(dir),
				version: Some(version.clone()),
				detail: format!("Configured Ghidra {version}"),
			},
			None => BackendProbe {
				backend: BackendId::Ghidra,
				available: false,
				provisionable,
				install_dir: Some(dir.clone()),
				version: None,
				detail: format!(
					"Configured path {} is not a Ghidra 12+ install with PyGhidra",
					dir.display()
				),
			},
		};
	}

	if let Some(env_dir) = env_path("GHIDRA_INSTALL_DIR") {
		let dir = resolve_path(&env_dir);
		if let Some(version) = detect_ghidra_version(&dir) {
			return BackendProbe {
				backend: BackendId::Ghidra,
				available: true,
				provisionable,
				install_dir: Some(dir),
				version: Some(version.clone()),
				detail: format!("Ghidra {version} from GHIDRA_INSTALL_DIR"),
			};
		}
	}

	for &candidate in HOMEBREW_GHIDRA_DIRS {
		let dir = PathBuf::from(candidate);
		if let Some(version) = detect_ghidra_version(&dir) {
			return BackendProbe {
				backend: BackendId::Ghidra,
				available: true,
				provisionable,
				install_dir: Some(dir),
				version: Some(version.clone()),
				detail: format!("Ghidra {version} (Homebrew)"),
			};
		}
	}

	let managed = ghidra_root(config).join(GHIDRA_DIR_NAME);
	if managed.join(READY_MARKER).is_file()
		&& let Some(version) = detect_ghidra_version(&managed)
	{
		return BackendProbe {
			backend: BackendId::Ghidra,
			available: true,
			provisionable,
			install_dir: Some(managed),
			version: Some(version.clone()),
			detail: format!("Managed Ghidra {version}"),
		};
	}

	let detail = if provisionable {
		format!(
			"Not installed (auto-provisions Ghidra {GHIDRA_VERSION} + Temurin JDK 25 on first use)"
		)
	} else if !host_supported() {
		format!("Host {}/{} is not supported for Ghidra", env::consts::OS, env::consts::ARCH)
	} else {
		String::from("Ghidra 12+ not found (set GHIDRA_INSTALL_DIR or enable auto-provisioning)")
	};

	BackendProbe {
		backend: BackendId::Ghidra,
		available: false,
		provisionable,
		install_dir: None,
		version: None,
		detail,
	}
}

/// Resolve (and optionally auto-provision) JDK 25+, Ghidra 12+, and a
/// `PyGhidra` Python venv.
///
/// # Errors
/// Returns [`DisasmError::Unavailable`] if JDK 25+, Ghidra 12+, or a compatible
/// Python 3.10–3.13 / `uv` runtime cannot be located or provisioned, or
/// [`DisasmError::Io`] on filesystem failures.
pub fn resolve_runtime(
	config: &BackendConfig,
	on_progress: &(dyn Fn(ProgressEvent) + Send + Sync),
) -> Result<WorkerRuntime> {
	let java_home = ensure_jdk(config, on_progress)?;
	let (install_dir, version) = ensure_ghidra_install(config, &java_home, on_progress)?;
	let python_path = ensure_pyghidra_venv(config, &install_dir, on_progress)?;

	let project_dir = env::var_os("OMP_GHIDRA_PROJECT_DIR")
		.filter(|v| !v.is_empty())
		.map_or_else(|| store_root(config).join(BackendId::Ghidra.store_dir()), PathBuf::from);

	let env = vec![
		(String::from("PYTHONUNBUFFERED"), String::from("1")),
		(String::from("PYTHONIOENCODING"), String::from("utf-8")),
		(String::from("GHIDRA_INSTALL_DIR"), install_dir.to_string_lossy().into_owned()),
		(String::from("JAVA_HOME"), java_home.to_string_lossy().into_owned()),
		(String::from("JAVA_HOME_OVERRIDE"), java_home.to_string_lossy().into_owned()),
		(String::from("OMP_GHIDRA_PROJECT_DIR"), project_dir.to_string_lossy().into_owned()),
	];

	Ok(WorkerRuntime {
		backend: BackendId::Ghidra,
		version: Some(version),
		install_dir,
		python_path,
		env,
	})
}

// ---------------------------------------------------------------------------
// Path, version, and lock helpers
// ---------------------------------------------------------------------------

fn emit(
	on_progress: &(dyn Fn(ProgressEvent) + Send + Sync),
	phase: impl Into<String>,
	detail: impl Into<String>,
	percent: Option<u8>,
) {
	on_progress(ProgressEvent { phase: phase.into(), detail: detail.into(), percent });
}

fn default_store_root() -> PathBuf {
	if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
		return PathBuf::from(home).join(".omp").join("agent");
	}
	if let Some(profile) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
		return PathBuf::from(profile).join(".omp").join("agent");
	}
	env::temp_dir().join("omp-agent")
}

fn store_root(config: &BackendConfig) -> PathBuf {
	config.store_root.clone().unwrap_or_else(default_store_root)
}

fn ghidra_root(config: &BackendConfig) -> PathBuf {
	store_root(config).join("ghidra")
}

fn env_path(name: &str) -> Option<PathBuf> {
	let val = env::var(name).ok()?;
	let trimmed = val.trim();
	if trimmed.is_empty() {
		None
	} else {
		Some(PathBuf::from(trimmed))
	}
}

fn resolve_path(path: &Path) -> PathBuf {
	if path.is_absolute() {
		path.to_path_buf()
	} else {
		env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
	}
}

fn optional_text(path: &Path) -> Option<String> {
	fs::read_to_string(path).ok()
}

/// Parse `application.version = <ver>` from `Ghidra/application.properties` and
/// require `>= 12`.
fn parse_ghidra_version(properties: &str) -> Option<String> {
	for raw_line in properties.lines() {
		let line = raw_line.trim();
		let Some(rest) = line.strip_prefix("application.version") else {
			continue;
		};
		let rest = rest.trim_start();
		let Some(value) = rest.strip_prefix('=') else {
			continue;
		};
		let version = value.trim();
		let major_str = version
			.split(|c: char| !c.is_ascii_digit())
			.next()
			.unwrap_or("");
		let major: u32 = major_str.parse().ok()?;
		if major >= 12 {
			return Some(version.to_owned());
		}
		return None;
	}
	None
}

/// Whether `dir` is a Ghidra 12+ installation containing `PyGhidra.jar`.
fn detect_ghidra_version(dir: &Path) -> Option<String> {
	let props = optional_text(&dir.join("Ghidra").join("application.properties"))?;
	let version = parse_ghidra_version(&props)?;
	let jar = dir
		.join("Ghidra")
		.join("Features")
		.join("PyGhidra")
		.join("lib")
		.join("PyGhidra.jar");
	jar.is_file().then_some(version)
}

/// Whether the host's native Ghidra decompiler executable exists in
/// `install_dir`.
fn has_decompiler_natives(install_dir: &Path) -> bool {
	let Some(platform) = ghidra_natives_platform() else {
		return false;
	};
	let exe = if cfg!(windows) {
		"decompile.exe"
	} else {
		"decompile"
	};
	let module = install_dir
		.join("Ghidra")
		.join("Features")
		.join("Decompiler");
	module.join("os").join(platform).join(exe).is_file()
		|| module
			.join("build")
			.join("os")
			.join(platform)
			.join(exe)
			.is_file()
}

fn jdk_home(dir: &Path) -> PathBuf {
	if cfg!(target_os = "macos") {
		dir.join("Contents").join("Home")
	} else {
		dir.to_path_buf()
	}
}

/// Parse `JAVA_VERSION="<major>..."` from a JDK `release` file.
fn parse_jdk_major(release_text: &str) -> Option<u32> {
	for raw_line in release_text.lines() {
		let line = raw_line.trim();
		let Some(rest) = line.strip_prefix("JAVA_VERSION=\"") else {
			continue;
		};
		let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
		if !digits.is_empty() {
			return digits.parse().ok();
		}
	}
	None
}

fn is_suitable_jdk(home: &Path) -> bool {
	let Some(release) = optional_text(&home.join("release")) else {
		return false;
	};
	let Some(major) = parse_jdk_major(&release) else {
		return false;
	};
	let java = home
		.join("bin")
		.join(if cfg!(windows) { "java.exe" } else { "java" });
	major >= 25 && java.is_file()
}

fn managed_jdk(jdk_root: &Path) -> Option<PathBuf> {
	let entries = fs::read_dir(jdk_root).ok()?;
	let mut dirs: Vec<(String, PathBuf)> = entries
		.filter_map(std::result::Result::ok)
		.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
		.map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
		.collect();
	dirs.sort_by(|a, b| cmp_natural(&b.0, &a.0));
	for (_, dir) in dirs {
		let home = jdk_home(&dir);
		if dir.join(READY_MARKER).is_file() && is_suitable_jdk(&home) {
			return Some(home);
		}
	}
	None
}

/// Simple natural-order comparison so `jdk-25.0.10` sorts above `jdk-25.0.2`.
fn cmp_natural(a: &str, b: &str) -> Ordering {
	let mut ia = a.chars().peekable();
	let mut ib = b.chars().peekable();
	loop {
		match (ia.peek(), ib.peek()) {
			(None, None) => return Ordering::Equal,
			(None, Some(_)) => return Ordering::Less,
			(Some(_), None) => return Ordering::Greater,
			(Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
				let na = take_digits(&mut ia);
				let nb = take_digits(&mut ib);
				let ord = na.cmp(&nb);
				if ord != Ordering::Equal {
					return ord;
				}
			},
			(Some(_), Some(_)) => {
				let ca = ia.next().unwrap_or_default();
				let cb = ib.next().unwrap_or_default();
				let ord = ca.cmp(&cb);
				if ord != Ordering::Equal {
					return ord;
				}
			},
		}
	}
}

fn take_digits(it: &mut std::iter::Peekable<std::str::Chars<'_>>) -> u64 {
	let mut val: u64 = 0;
	while let Some(&c) = it.peek() {
		if !c.is_ascii_digit() {
			break;
		}
		it.next();
		val = val
			.saturating_mul(10)
			.saturating_add(u64::from(c as u8 - b'0'));
	}
	val
}

/// Process-wide and cross-process advisory file lock for managed provisioning.
struct ProvisionLock {
	_mem_guard: MutexGuard<'static, ()>,
	_file:      File,
}

impl ProvisionLock {
	fn acquire(lock_path: &Path) -> Result<Self> {
		if let Some(parent) = lock_path.parent() {
			fs::create_dir_all(parent)?;
		}
		let mem_guard = INSTALL_LOCK.lock();
		// Windows locks need read or write access; an append-only handle
		// fails `LockFileEx` with access denied.
		let file = OpenOptions::new()
			.write(true)
			.create(true)
			.truncate(false)
			.open(lock_path)?;
		file
			.lock()
			.map_err(|e| DisasmError::Unavailable(format!("failed to acquire install lock: {e}")))?;
		Ok(Self { _mem_guard: mem_guard, _file: file })
	}
}

fn make_temp_dir(parent: &Path, prefix: &str) -> Result<PathBuf> {
	fs::create_dir_all(parent)?;
	let pid = std::process::id();
	for _ in 0..32 {
		let nonce = TEMP_NONCE.fetch_add(1, AtomicOrdering::Relaxed);
		let dir = parent.join(format!("{prefix}{pid}-{nonce}"));
		match fs::create_dir(&dir) {
			Ok(()) => return Ok(dir),
			Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {},
			Err(e) => return Err(e.into()),
		}
	}
	Err(DisasmError::Unavailable(String::from("failed to allocate temporary extraction directory")))
}

// ---------------------------------------------------------------------------
// HTTP download, SHA-256 verification, and archive extraction
// ---------------------------------------------------------------------------

fn http_agent(timeout: Duration) -> ureq::Agent {
	let tls = TlsConfig::builder()
		.provider(TlsProvider::Rustls)
		.root_certs(RootCerts::PlatformVerifier)
		.build();
	let config = ureq::Agent::config_builder()
		.tls_config(tls)
		.timeout_global(Some(timeout))
		.timeout_connect(Some(Duration::from_secs(30)))
		.max_redirects(10)
		.user_agent(USER_AGENT)
		.build();
	ureq::Agent::new_with_config(config)
}

fn download_and_verify(
	url: &str,
	dest: &Path,
	expected_sha256: &str,
	timeout: Duration,
	label: &str,
	on_progress: &(dyn Fn(ProgressEvent) + Send + Sync),
) -> Result<()> {
	let phase = format!("Downloading {label}");
	emit(on_progress, &phase, "Connecting…", Some(0));

	let agent = http_agent(timeout);
	let mut response = agent
		.get(url)
		.call()
		.map_err(|e| DisasmError::Unavailable(format!("{label} download failed: {e}")))?;

	let total_bytes = response
		.headers()
		.get("content-length")
		.and_then(|v| v.to_str().ok())
		.and_then(|s| s.parse::<u64>().ok());

	let mut out = File::create(dest)?;
	let mut reader = response.body_mut().as_reader();
	let mut hasher = Sha256::new();
	let mut buf = vec![0_u8; 64 * 1024];
	let mut loaded: u64 = 0;
	let mut last_report = Instant::now();

	loop {
		let n = reader.read(&mut buf).map_err(|e| {
			let _ = fs::remove_file(dest);
			DisasmError::Unavailable(format!("{label} download interrupted: {e}"))
		})?;
		if n == 0 {
			break;
		}
		out.write_all(&buf[..n])?;
		hasher.update(&buf[..n]);
		loaded += n as u64;

		if last_report.elapsed() >= Duration::from_millis(200) {
			last_report = Instant::now();
			let loaded_mb = loaded / 1_000_000;
			let (detail, pct) = match total_bytes {
				Some(total) if total > 0 => {
					let total_mb = total / 1_000_000;
					let pct = ((loaded.saturating_mul(100)) / total).min(100) as u8;
					(format!("{loaded_mb} / {total_mb} MB"), Some(pct))
				},
				_ => (format!("{loaded_mb} MB"), None),
			};
			emit(on_progress, &phase, detail, pct);
		}
	}
	out.flush()?;
	drop(out);

	emit(on_progress, format!("Verifying {label}"), "Checking SHA-256 digest", Some(100));
	let digest = hasher.finalize();
	let mut hex = String::with_capacity(64);
	for b in digest {
		let _ = write!(&mut hex, "{b:02x}");
	}
	if !hex.eq_ignore_ascii_case(expected_sha256) {
		let _ = fs::remove_file(dest);
		return Err(DisasmError::Unavailable(format!(
			"{label} download checksum mismatch (expected {expected_sha256}, got {hex})"
		)));
	}
	Ok(())
}

fn extract_tar_gz(archive_path: &Path, dest: &Path) -> Result<()> {
	let file = File::open(archive_path)?;
	let decoder = GzDecoder::new(file);
	let mut archive = TarArchive::new(decoder);
	archive
		.unpack(dest)
		.map_err(|e| DisasmError::Unavailable(format!("failed to extract tar.gz archive: {e}")))?;
	Ok(())
}

fn extract_zip(archive_path: &Path, dest: &Path) -> Result<()> {
	// Prefer system `unzip` on Unix: streams directly from disk and preserves
	// ZIP Unix modes.
	#[cfg(unix)]
	if let Some(path_env) = env::var_os("PATH")
		&& let Some(unzip) = os_path::which("unzip", &path_env, None)
	{
		let output = Command::new(unzip)
			.arg("-q")
			.arg("-o")
			.arg(archive_path)
			.arg("-d")
			.arg(dest)
			.output();
		if let Ok(out) = output
			&& out.status.success()
		{
			return Ok(());
		}
		tracing::debug!("system unzip unavailable or failed; falling back to bsdtar/python zipfile");
	}

	// `tar -xf` (bsdtar on macOS and Windows 10+) extracts ZIP archives
	// directly.
	if let Ok(out) = Command::new("tar")
		.arg("-xf")
		.arg(archive_path)
		.arg("-C")
		.arg(dest)
		.output()
		&& out.status.success()
	{
		return Ok(());
	}

	// Final fallback: Python stdlib `zipfile` module (available wherever Python
	// runs).
	let py = if cfg!(windows) { "python" } else { "python3" };
	let out = Command::new(py)
		.args(["-m", "zipfile", "-e"])
		.arg(archive_path)
		.arg(dest)
		.output()
		.map_err(|e| DisasmError::Unavailable(format!("failed to extract zip archive: {e}")))?;
	if out.status.success() {
		return Ok(());
	}
	Err(DisasmError::Unavailable(format!(
		"failed to extract zip archive: {}",
		String::from_utf8_lossy(&out.stderr).trim()
	)))
}

// ---------------------------------------------------------------------------
// JDK 25+ resolution and provisioning
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct AdoptiumAsset {
	release_name: String,
	binary:       AdoptiumBinary,
}

#[derive(Debug, Deserialize)]
struct AdoptiumBinary {
	package: AdoptiumPackage,
}

#[derive(Debug, Deserialize)]
struct AdoptiumPackage {
	name:     String,
	link:     String,
	checksum: String,
}

fn is_safe_token(s: &str) -> bool {
	!s.is_empty()
		&& s
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
}

fn is_sha256_hex(s: &str) -> bool {
	s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn fetch_latest_jdk25_release(
	on_progress: &(dyn Fn(ProgressEvent) + Send + Sync),
) -> Result<AdoptiumAsset> {
	let os = match env::consts::OS {
		"macos" => "mac",
		"windows" => "windows",
		_ => "linux",
	};
	let arch = if env::consts::ARCH == "aarch64" {
		"aarch64"
	} else {
		"x64"
	};
	emit(on_progress, "Locating Temurin JDK 25", format!("Querying Adoptium ({os}/{arch})"), None);

	let url = format!(
		"https://api.adoptium.net/v3/assets/latest/25/hotspot?architecture={arch}&image_type=jdk&os={os}&vendor=eclipse"
	);
	let agent = http_agent(Duration::from_secs(30));
	let mut resp = agent.get(&url).call().map_err(|e| {
		DisasmError::Unavailable(format!("JDK download metadata request failed: {e}"))
	})?;
	let body = resp
		.body_mut()
		.with_config()
		.limit(2 * 1024 * 1024)
		.read_to_string()
		.map_err(|e| DisasmError::Unavailable(format!("JDK metadata read failed: {e}")))?;
	let assets: Vec<AdoptiumAsset> = serde_json::from_str(&body)
		.map_err(|e| DisasmError::Unavailable(format!("invalid Adoptium JDK metadata JSON: {e}")))?;
	let asset = assets.into_iter().next().ok_or_else(|| {
		DisasmError::Unavailable(String::from("Adoptium returned no JDK 25 release for this host"))
	})?;

	if !is_safe_token(&asset.release_name)
		|| !is_safe_token(&asset.binary.package.name)
		|| !asset.binary.package.link.starts_with("https://")
		|| !is_sha256_hex(&asset.binary.package.checksum)
	{
		return Err(DisasmError::Unavailable(String::from(
			"JDK download metadata is missing a valid release, package URL, or SHA-256 checksum",
		)));
	}
	Ok(asset)
}

fn ensure_jdk(
	config: &BackendConfig,
	on_progress: &(dyn Fn(ProgressEvent) + Send + Sync),
) -> Result<PathBuf> {
	emit(on_progress, "Locating JDK 25", "Checking JAVA_HOME and managed JDK", None);

	if let Some(env_home) = env_path("JAVA_HOME") {
		let home = resolve_path(&env_home);
		if is_suitable_jdk(&home) {
			return Ok(home);
		}
	}

	let root = ghidra_root(config);
	let jdk_root = root.join("jdk");
	if let Some(existing) = managed_jdk(&jdk_root) {
		return Ok(existing);
	}
	// Also check default ~/.omp/agent/ghidra/jdk if a custom store_root was
	// supplied.
	let default_jdk_root = default_store_root().join("ghidra").join("jdk");
	if default_jdk_root != jdk_root
		&& let Some(existing) = managed_jdk(&default_jdk_root)
	{
		return Ok(existing);
	}

	if !config.auto_provision_ghidra {
		return Err(DisasmError::Unavailable(String::from(
			"JDK 25+ not found in JAVA_HOME or managed store (auto-provisioning disabled)",
		)));
	}
	if !host_supported() {
		return Err(DisasmError::Unavailable(format!(
			"Ghidra does not support {}/{}",
			env::consts::OS,
			env::consts::ARCH
		)));
	}

	fs::create_dir_all(&jdk_root)?;
	emit(on_progress, "Locating JDK 25", "Waiting for installation lock", None);
	let _lock = ProvisionLock::acquire(&root.join("install.lock"))?;

	if let Some(existing) = managed_jdk(&jdk_root) {
		return Ok(existing);
	}

	let release = fetch_latest_jdk25_release(on_progress)?;
	let archive = root.join(format!("{}.part", release.binary.package.name));
	let install_dir = jdk_root.join(&release.release_name);
	let temp_dir = make_temp_dir(&root, ".jdk-extract-")?;

	let outcome = (|| -> Result<PathBuf> {
		download_and_verify(
			&release.binary.package.link,
			&archive,
			&release.binary.package.checksum,
			Duration::from_mins(15),
			"Temurin JDK 25",
			on_progress,
		)?;

		emit(on_progress, "Extracting Temurin JDK 25", "Unpacking archive", None);
		if cfg!(windows) {
			extract_zip(&archive, &temp_dir)?;
		} else {
			extract_tar_gz(&archive, &temp_dir)?;
		}

		let subdirs: Vec<PathBuf> = fs::read_dir(&temp_dir)?
			.filter_map(std::result::Result::ok)
			.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
			.map(|entry| entry.path())
			.collect();
		if subdirs.len() != 1 {
			return Err(DisasmError::Unavailable(String::from(
				"JDK archive does not contain a single installation directory",
			)));
		}
		let extracted = &subdirs[0];
		if !is_suitable_jdk(&jdk_home(extracted)) {
			return Err(DisasmError::Unavailable(String::from(
				"JDK archive does not contain Java 25+ and bin/java",
			)));
		}
		if install_dir.exists() {
			fs::remove_dir_all(&install_dir)?;
		}
		fs::rename(extracted, &install_dir)?;
		fs::write(install_dir.join(READY_MARKER), format!("{}\n", release.release_name))?;
		info!(dir = %install_dir.display(), "provisioned Temurin JDK 25");
		Ok(jdk_home(&install_dir))
	})();

	let _ = fs::remove_file(&archive);
	let _ = fs::remove_dir_all(&temp_dir);
	outcome
}

// ---------------------------------------------------------------------------
// Ghidra 12+ resolution and provisioning
// ---------------------------------------------------------------------------

fn ensure_ghidra_install(
	config: &BackendConfig,
	java_home: &Path,
	on_progress: &(dyn Fn(ProgressEvent) + Send + Sync),
) -> Result<(PathBuf, String)> {
	emit(on_progress, "Locating Ghidra", "Checking configured and system installs", None);

	if let Some(configured) = config.ghidra_install_dir.as_deref()
		&& !configured.as_os_str().is_empty()
	{
		let dir = resolve_path(configured);
		return match detect_ghidra_version(&dir) {
			Some(ver) => Ok((dir, ver)),
			None => Err(DisasmError::Unavailable(format!(
				"ghidra_install_dir {} is not a Ghidra 12+ install with PyGhidra",
				dir.display()
			))),
		};
	}

	if let Some(env_dir) = env_path("GHIDRA_INSTALL_DIR") {
		let dir = resolve_path(&env_dir);
		if let Some(ver) = detect_ghidra_version(&dir) {
			return Ok((dir, ver));
		}
	}

	for &candidate in HOMEBREW_GHIDRA_DIRS {
		let dir = PathBuf::from(candidate);
		if let Some(ver) = detect_ghidra_version(&dir) {
			return Ok((dir, ver));
		}
	}

	let root = ghidra_root(config);
	let install_dir = root.join(GHIDRA_DIR_NAME);
	if install_dir.join(READY_MARKER).is_file()
		&& let Some(ver) = detect_ghidra_version(&install_dir)
	{
		ensure_managed_natives(&install_dir, java_home, &root, on_progress);
		return Ok((install_dir, ver));
	}

	if !config.auto_provision_ghidra {
		return Err(DisasmError::Unavailable(String::from(
			"Ghidra 12+ not found (set GHIDRA_INSTALL_DIR or enable auto-provisioning)",
		)));
	}
	if !host_supported() {
		return Err(DisasmError::Unavailable(format!(
			"Ghidra does not support {}/{}",
			env::consts::OS,
			env::consts::ARCH
		)));
	}

	fs::create_dir_all(&root)?;
	emit(on_progress, "Locating Ghidra", "Waiting for installation lock", None);
	let _lock = ProvisionLock::acquire(&root.join("install.lock"))?;

	if install_dir.join(READY_MARKER).is_file()
		&& let Some(ver) = detect_ghidra_version(&install_dir)
	{
		ensure_managed_natives(&install_dir, java_home, &root, on_progress);
		return Ok((install_dir, ver));
	}

	let archive = root.join(format!("{GHIDRA_ASSET}.part"));
	let temp_dir = make_temp_dir(&root, ".extract-")?;
	let url = format!(
		"https://github.com/NationalSecurityAgency/ghidra/releases/download/{GHIDRA_TAG}/{GHIDRA_ASSET}"
	);

	let outcome = (|| -> Result<String> {
		download_and_verify(
			&url,
			&archive,
			GHIDRA_SHA256,
			Duration::from_mins(30),
			&format!("Ghidra {GHIDRA_VERSION}"),
			on_progress,
		)?;

		emit(on_progress, format!("Extracting Ghidra {GHIDRA_VERSION}"), "Unpacking archive", None);
		extract_zip(&archive, &temp_dir)?;

		let extracted = temp_dir.join(GHIDRA_DIR_NAME);
		let version = detect_ghidra_version(&extracted).ok_or_else(|| {
			DisasmError::Unavailable(String::from(
				"Ghidra archive does not contain a Ghidra 12+ install with PyGhidra",
			))
		})?;

		if install_dir.exists() {
			fs::remove_dir_all(&install_dir)?;
		}
		fs::rename(&extracted, &install_dir)?;
		fs::write(install_dir.join(READY_MARKER), format!("{GHIDRA_VERSION}\n"))?;
		info!(dir = %install_dir.display(), version = %version, "provisioned Ghidra");
		Ok(version)
	})();

	let _ = fs::remove_file(&archive);
	let _ = fs::remove_dir_all(&temp_dir);

	let version = outcome?;
	ensure_managed_natives(&install_dir, java_home, &root, on_progress);
	Ok((install_dir, version))
}

/// Build missing native decompiler binaries once per process for a managed
/// install.
fn ensure_managed_natives(
	install_dir: &Path,
	java_home: &Path,
	root: &Path,
	on_progress: &(dyn Fn(ProgressEvent) + Send + Sync),
) {
	if has_decompiler_natives(install_dir) || NATIVES_ATTEMPTED.swap(true, AtomicOrdering::AcqRel) {
		return;
	}
	let gradle_dir = install_dir.join("support").join("gradle");
	let gradlew = gradle_dir.join(if cfg!(windows) {
		"gradlew.bat"
	} else {
		"gradlew"
	});
	if !gradlew.is_file() {
		return;
	}
	emit(on_progress, "Building Ghidra natives", "Compiling decompiler executable", None);
	let output = Command::new(&gradlew)
		.arg("--no-daemon")
		.arg("buildNatives")
		.current_dir(&gradle_dir)
		.env("JAVA_HOME", java_home)
		.env("GRADLE_USER_HOME", root.join("gradle"))
		.output();
	match output {
		Ok(out) if out.status.success() && has_decompiler_natives(install_dir) => {
			info!(dir = %install_dir.display(), "built Ghidra native decompiler");
		},
		Ok(out) => {
			let stderr = String::from_utf8_lossy(&out.stderr);
			let tail = native_build_stderr_tail(&stderr);
			warn!(
				exit_code = ?out.status.code(),
				stderr = %tail,
				"Ghidra natives build failed; pseudocode will fall back to disassembly"
			);
		},
		Err(e) => {
			warn!(error = %e, "could not invoke gradlew for Ghidra natives build");
		},
	}
}

fn native_build_stderr_tail(stderr: &str) -> &str {
	let start = stderr.ceil_char_boundary(stderr.len().saturating_sub(1_000));
	&stderr[start..]
}

// ---------------------------------------------------------------------------
// PyGhidra Python venv resolution and provisioning
// ---------------------------------------------------------------------------

fn parse_pyghidra_wheel_version(file_name: &str) -> Option<&str> {
	file_name
		.strip_prefix("pyghidra-")?
		.strip_suffix("-py3-none-any.whl")
}

fn find_bundled_pyghidra_wheel(install_dir: &Path) -> Result<(PathBuf, String)> {
	let dist = install_dir
		.join("Ghidra")
		.join("Features")
		.join("PyGhidra")
		.join("pypkg")
		.join("dist");
	let entries = fs::read_dir(&dist).map_err(|_| {
		DisasmError::Unavailable(format!("PyGhidra bundled wheels are missing: {}", dist.display()))
	})?;
	for entry in entries.filter_map(std::result::Result::ok) {
		let name = entry.file_name();
		let Some(name_str) = name.to_str() else {
			continue;
		};
		if let Some(version) = parse_pyghidra_wheel_version(name_str) {
			return Ok((dist, version.to_owned()));
		}
	}
	Err(DisasmError::Unavailable(format!("PyGhidra bundled wheel is missing: {}", dist.display())))
}

fn venv_python_path(venv_dir: &Path) -> PathBuf {
	if cfg!(windows) {
		venv_dir.join("Scripts").join("python.exe")
	} else {
		venv_dir.join("bin").join("python")
	}
}

fn prefer_windowless_python(python: PathBuf) -> PathBuf {
	if cfg!(windows)
		&& let Some(parent) = python.parent()
	{
		let pythonw = parent.join("pythonw.exe");
		if pythonw.is_file() {
			return pythonw;
		}
	}
	python
}

fn ready_venv_python(venv_dir: &Path, expected_key: &str) -> Option<PathBuf> {
	let marker = optional_text(&venv_dir.join(READY_MARKER))?;
	if marker.trim() != expected_key {
		return None;
	}
	let python = venv_python_path(venv_dir);
	python.is_file().then(|| prefer_windowless_python(python))
}

/// Check any existing `pyghidra-*` venv under `dir` that matches `expected_key`
/// (or version).
fn find_existing_managed_venv(root: &Path, version: &str, expected_key: &str) -> Option<PathBuf> {
	let exact = root.join(format!("pyghidra-{version}"));
	if let Some(py) = ready_venv_python(&exact, expected_key) {
		return Some(py);
	}
	let entries = fs::read_dir(root).ok()?;
	for entry in entries.filter_map(std::result::Result::ok) {
		if !entry.file_type().is_ok_and(|t| t.is_dir()) {
			continue;
		}
		let name = entry.file_name();
		if name.to_str().is_some_and(|s| s.starts_with("pyghidra-"))
			&& let Some(py) = ready_venv_python(&entry.path(), expected_key)
		{
			return Some(py);
		}
	}
	None
}

fn system_python_candidates() -> Vec<PathBuf> {
	let Some(path_env) = env::var_os("PATH") else {
		return Vec::new();
	};
	let names = ["python3", "python3.13", "python3.12", "python3.11", "python3.10", "python"];
	let mut seen = HashSet::default();
	let mut normal = Vec::new();
	let mut aliases = Vec::new();

	for dir in env::split_paths(&path_env) {
		for name in names {
			let candidate = if cfg!(windows) {
				dir.join(format!("{name}.exe"))
			} else {
				dir.join(name)
			};
			if !os_path::executable(&candidate) || !seen.insert(candidate.clone()) {
				continue;
			}
			let is_store_alias = cfg!(windows)
				&& candidate
					.to_string_lossy()
					.to_ascii_lowercase()
					.contains("\\windowsapps\\");
			if is_store_alias {
				aliases.push(candidate);
			} else {
				normal.push(candidate);
			}
		}
	}
	normal.extend(aliases);
	normal
}

fn find_compatible_system_python() -> Result<PathBuf> {
	const PROBE: &str =
		"import sys; sys.exit(0 if (3, 10) <= sys.version_info[:2] < (3, 14) else 1)";
	for python in system_python_candidates() {
		let ok = Command::new(&python)
			.arg("-c")
			.arg(PROBE)
			.output()
			.is_ok_and(|out| out.status.success());
		if ok {
			return Ok(python);
		}
	}
	Err(DisasmError::Unavailable(String::from("PyGhidra requires `uv` or Python 3.10–3.13 on PATH")))
}

fn ensure_pyghidra_venv(
	config: &BackendConfig,
	install_dir: &Path,
	on_progress: &(dyn Fn(ProgressEvent) + Send + Sync),
) -> Result<PathBuf> {
	emit(on_progress, "Locating PyGhidra", "Checking bundled wheels and venv", None);
	let (dist, version) = find_bundled_pyghidra_wheel(install_dir)?;
	let key = format!("{version}\n{}", install_dir.display());
	let root = ghidra_root(config);

	if let Some(py) = find_existing_managed_venv(&root, &version, &key) {
		return Ok(py);
	}
	// Reuse an existing managed PyGhidra venv from `~/.omp/agent/ghidra` if
	// `store_root` differs.
	let default_root = default_store_root().join("ghidra");
	if default_root != root
		&& let Some(py) = find_existing_managed_venv(&default_root, &version, &key)
	{
		return Ok(py);
	}

	if !config.auto_provision_ghidra {
		return Err(DisasmError::Unavailable(String::from(
			"PyGhidra Python venv not installed (enable auto-provisioning to create it)",
		)));
	}

	let venv_dir = root.join(format!("pyghidra-{version}"));
	fs::create_dir_all(&root)?;
	emit(on_progress, "Installing PyGhidra", "Waiting for installation lock", Some(5));
	let lock_path = {
		let mut os: OsString = venv_dir.as_os_str().to_os_string();
		os.push(".install");
		PathBuf::from(os)
	};
	let _lock = ProvisionLock::acquire(&lock_path)?;

	if let Some(py) = ready_venv_python(&venv_dir, &key) {
		return Ok(py);
	}

	let uv = env::var_os("PATH").and_then(|p| os_path::which("uv", &p, None));
	let python_in_venv = venv_python_path(&venv_dir);

	if venv_dir.exists() {
		fs::remove_dir_all(&venv_dir)?;
	}

	emit(
		on_progress,
		"Installing PyGhidra",
		"Creating Python 3.10–3.13 virtual environment",
		Some(20),
	);

	if let Some(uv_bin) = uv {
		let create = Command::new(&uv_bin)
			.args(["venv", "--quiet", "--python", ">=3.10,<3.14"])
			.arg(&venv_dir)
			.output()?;
		if !create.status.success() {
			return Err(DisasmError::Unavailable(format!(
				"PyGhidra uv venv failed: {}",
				String::from_utf8_lossy(&create.stderr).trim()
			)));
		}

		emit(on_progress, "Installing PyGhidra", "Installing bundled PyGhidra wheels", Some(65));
		let install = Command::new(&uv_bin)
			.args(["pip", "install", "--quiet", "--python"])
			.arg(&python_in_venv)
			.args(["--no-index", "--find-links"])
			.arg(&dist)
			.arg(format!("pyghidra=={version}"))
			.output()?;
		if !install.status.success() {
			return Err(DisasmError::Unavailable(format!(
				"PyGhidra uv pip install failed: {}",
				String::from_utf8_lossy(&install.stderr).trim()
			)));
		}
	} else {
		let sys_python = find_compatible_system_python()?;
		let create = Command::new(&sys_python)
			.args(["-m", "venv"])
			.arg(&venv_dir)
			.output()?;
		if !create.status.success() {
			return Err(DisasmError::Unavailable(format!(
				"PyGhidra venv creation failed: {}",
				String::from_utf8_lossy(&create.stderr).trim()
			)));
		}

		emit(on_progress, "Installing PyGhidra", "Installing bundled PyGhidra wheels", Some(65));
		let install = Command::new(&python_in_venv)
			.args([
				"-m",
				"pip",
				"install",
				"--quiet",
				"--disable-pip-version-check",
				"--no-index",
				"--find-links",
			])
			.arg(&dist)
			.arg(format!("pyghidra=={version}"))
			.output()?;
		if !install.status.success() {
			return Err(DisasmError::Unavailable(format!(
				"PyGhidra pip install failed: {}",
				String::from_utf8_lossy(&install.stderr).trim()
			)));
		}
	}

	fs::write(venv_dir.join(READY_MARKER), format!("{key}\n"))?;
	emit(on_progress, "Installing PyGhidra", "PyGhidra environment ready", Some(100));
	info!(dir = %venv_dir.display(), version = %version, "provisioned PyGhidra venv");
	Ok(prefer_windowless_python(python_in_venv))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn native_build_stderr_tail_keeps_whole_characters_within_cap() {
		assert_eq!(native_build_stderr_tail("échec"), "échec");

		let aligned_tail = format!("é{}", "x".repeat(998));
		assert_eq!(native_build_stderr_tail(&format!("prefix{aligned_tail}")), aligned_tail);

		let unaligned_tail = "x".repeat(999);
		assert_eq!(native_build_stderr_tail(&format!("é{unaligned_tail}")), unaligned_tail);
	}

	#[test]
	fn parses_ghidra_12_plus_versions() {
		assert_eq!(parse_ghidra_version("application.version=12.2\n"), Some(String::from("12.2")));
		assert_eq!(
			parse_ghidra_version("# comment\napplication.version = 12.3.1\n"),
			Some(String::from("12.3.1"))
		);
		assert_eq!(parse_ghidra_version("application.version=11.4.2\n"), None);
		assert_eq!(parse_ghidra_version("other.prop=12.2\n"), None);
	}

	#[test]
	fn parses_jdk_major_version() {
		assert_eq!(parse_jdk_major("JAVA_VERSION=\"25.0.1\"\n"), Some(25));
		assert_eq!(parse_jdk_major("IMPLEMENTOR=\"Eclipse\"\nJAVA_VERSION=\"26\"\n"), Some(26));
		assert_eq!(parse_jdk_major("JAVA_VERSION=\"21.0.5\"\n"), Some(21));
		assert_eq!(parse_jdk_major("NO_VERSION_HERE\n"), None);
	}

	#[test]
	fn parses_pyghidra_wheel_name() {
		assert_eq!(parse_pyghidra_wheel_version("pyghidra-3.0.2-py3-none-any.whl"), Some("3.0.2"));
		assert_eq!(parse_pyghidra_wheel_version("jpype1-1.5.2-cp312.whl"), None);
	}

	#[test]
	fn probe_detects_configured_install() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let dir = tmp.path();
		fs::create_dir_all(dir.join("Ghidra/Features/PyGhidra/lib")).expect("dirs");
		fs::write(dir.join("Ghidra/application.properties"), "application.version=12.2\n")
			.expect("props");
		fs::write(dir.join("Ghidra/Features/PyGhidra/lib/PyGhidra.jar"), b"jar").expect("jar");

		let cfg = BackendConfig {
			ghidra_install_dir: Some(dir.to_path_buf()),
			auto_provision_ghidra: true,
			..Default::default()
		};
		let result = probe(&cfg);
		assert!(result.available);
		assert_eq!(result.backend, BackendId::Ghidra);
		assert_eq!(result.version.as_deref(), Some("12.2"));
		assert_eq!(result.provisionable, host_supported());
	}

	#[test]
	fn natural_sort_orders_numeric_versions() {
		assert_eq!(cmp_natural("jdk-25.0.10", "jdk-25.0.2"), Ordering::Greater);
		assert_eq!(cmp_natural("jdk-25.0.2", "jdk-25.0.2"), Ordering::Equal);
	}
}
