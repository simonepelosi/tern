//! Cloud machine provisioning from the boot protocol.
use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};
use stencil_encoding::hex;

use crate::cloud::environment::Definition;

/// Executes the Unix-only boot runtime.
#[cfg(all(unix, hosts))]
pub(crate) fn main(args: &[String]) -> std::process::ExitCode {
	runtime::main(args)
}

/// Starts project services detached from the boot or apply pane.
pub(crate) fn launch_start(
	dir: &std::path::Path,
	script: &str,
	env: &BTreeMap<String, String>,
	log: &std::path::Path,
) -> std::io::Result<()> {
	launch_start_with(dir, script, env, log, |command| {
		let mut child = command.spawn()?;
		stencil_thread::Builder::new("tern-remote-boot-reap", stencil_thread::Qos::Background)
			.spawn(move || {
				let _ = child.wait();
			})?;
		Ok(())
	})
}

/// Shared command construction; tests inject a spawner without starting
/// services.
pub(crate) fn launch_start_with(
	dir: &std::path::Path,
	script: &str,
	env: &BTreeMap<String, String>,
	log: &std::path::Path,
	spawn: impl FnOnce(&mut std::process::Command) -> std::io::Result<()>,
) -> std::io::Result<()> {
	use std::{
		fs,
		process::{Command, Stdio},
	};
	if script.trim().is_empty() {
		return Ok(());
	}
	if let Some(parent) = log.parent() {
		fs::create_dir_all(parent)?;
	}
	let output = fs::OpenOptions::new().create(true).append(true).open(log)?;
	let mut command = Command::new("bash");
	command
		.args(["-lc", script])
		.current_dir(dir)
		.envs(env)
		.stdin(Stdio::null())
		.stdout(output.try_clone()?)
		.stderr(output);
	#[cfg(unix)]
	stencil_os::process::in_new_session(&mut command);
	spawn(&mut command)
}

/// A 32-byte boot nonce, represented as lowercase hexadecimal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seed(
	/// Boot nonce bytes.
	pub [u8; 32],
);
impl Serialize for Seed {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(&hex::encode(&self.0))
	}
}
impl<'de> Deserialize<'de> for Seed {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let text = String::deserialize(deserializer)?;
		if text.len() != 64
			|| !text
				.bytes()
				.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
		{
			return Err(serde::de::Error::custom(
				"bad seed: expected 64 lowercase hexadecimal characters",
			));
		}
		let mut bytes = [0; 32];
		for (slot, pair) in bytes.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
			let digit = |b: u8| if b <= b'9' { b - b'0' } else { b - b'a' + 10 };
			*slot = digit(pair[0]) * 16 + digit(pair[1]);
		}
		Ok(Self(bytes))
	}
}
/// Target-specific Tern distributions.
pub type Builds = BTreeMap<String, Build>;
/// A checksummed Tern distribution.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Build {
	/// Distribution URL.
	pub url:    String,
	/// SHA-256 hexadecimal checksum.
	pub sha256: String,
}
/// Cloud boot request.
#[derive(Debug, Serialize, Deserialize)]
pub struct Boot {
	/// Independent boot nonce.
	pub seed:   Seed,
	/// Available binary distributions.
	pub builds: Builds,
	/// Provisioning operation.
	pub mode:   Mode,
}
/// Cloud machine operation.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
	/// Authorize the laptop and run the user service.
	Send {
		/// Laptop SSH public key line.
		authorized_key: String,
		/// Sandbox-scoped lease credentials.
		keepalive:      Option<Keepalive>,
	},
	/// Prepare an environment image.
	Build(BuildJob),
}
/// Sandbox-scoped lease credentials.
#[derive(Debug, Serialize, Deserialize)]
pub struct Keepalive {
	/// E2B control API base URL.
	pub api:     String,
	/// Sandbox identifier.
	pub sandbox: String,
	/// Sandbox access token.
	pub token:   String,
}
/// Environment build request.
#[derive(Debug, Serialize, Deserialize)]
pub struct BuildJob {
	/// Git bundle source.
	pub source:     Source,
	/// Canonical project key.
	pub project:    String,
	/// Environment revision.
	pub version:    u64,
	/// Upstream remote URL.
	pub remote:     String,
	/// Branch to check out.
	pub branch:     String,
	/// Environment commands and metadata.
	pub definition: Definition,
	/// Setup deadline in seconds.
	pub timeout_s:  u32,
}
/// Checksummed git bundle location.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
	/// A bundle already uploaded to the machine.
	File {
		/// Absolute bundle path.
		path:   PathBuf,
		/// SHA-256 checksum.
		sha256: String,
	},
	/// A bundle to download.
	Url {
		/// Bundle URL.
		url:    String,
		/// SHA-256 checksum.
		sha256: String,
	},
}
#[cfg(all(unix, hosts))]
mod runtime {
	use std::{
		fs,
		io::{self, Read, Write},
		os::unix::{
			fs::{OpenOptionsExt, PermissionsExt},
			process::CommandExt,
		},
		path::{Path, PathBuf},
		process::{Command, ExitCode, Stdio},
		time::{Duration, Instant},
	};

	use serde::Serialize;
	use sha2::{Digest, Sha256};
	use stencil_encoding::hex;
	use stencil_net::NodeKey;

	use super::{super::serve, Boot, BuildJob, Keepalive, Mode, Seed, Source};
	use crate::{
		cloud::environment::{EnvironmentFile, ProjectKey},
		daemon::remote::HOST_KEYS,
	};

	/// Boot failures.
	#[derive(Debug, thiserror::Error)]
	pub enum BootError {
		/// Request cannot be read.
		#[error("{}", stencil_i18n::tr!(
			"daemon.remote_boot.read_boot_file",
			value_1 = stencil_i18n::Arg::display(&_0),
		))]
		Unreadable(io::Error),
		/// Invalid request JSON.
		#[error("{}", stencil_i18n::tr!(
			"daemon.remote_boot.malformed_boot_file",
			value_1 = stencil_i18n::Arg::display(&_0),
		))]
		Malformed(serde_json::Error),
		/// Invalid boot nonce.
		#[error("{}", stencil_i18n::tr!("daemon.remote_boot.bad_boot_seed"))]
		BadSeed,
		/// Source did not match its checksum.
		#[error("{}", stencil_i18n::tr!("daemon.remote_boot.source_sha_256_mismatch"))]
		ShaMismatch,
		/// Download failed.
		#[error("{}", stencil_i18n::tr!(
			"daemon.remote_boot.source_download_failed",
			value_1 = stencil_i18n::Arg::display(&_0),
		))]
		Download(String),
		/// Git failed.
		#[error("{}", stencil_i18n::tr!(
			"daemon.remote_boot.git_failed",
			value_1 = stencil_i18n::Arg::display(&_0),
		))]
		Git(String),
		/// Filesystem or process operation failed.
		#[error("{}", stencil_i18n::tr!(
			"daemon.remote_boot.boot_i_o",
			value_1 = stencil_i18n::Arg::display(&_0),
		))]
		Io(#[from] io::Error),
	}
	#[derive(Serialize)]
	struct Status {
		state:     &'static str,
		exit_code: Option<i32>,
		setup_ms:  u128,
		total_ms:  u128,
		error:     Option<String>,
	}
	fn json_file(path: &Path, value: &impl Serialize, private: bool) -> Result<(), BootError> {
		if let Some(parent) = path.parent() {
			fs::create_dir_all(parent)?;
		}
		let temp = path.with_extension(format!("tmp-{}", std::process::id()));
		let result = (|| {
			let mut file = fs::OpenOptions::new()
				.write(true)
				.create_new(true)
				.mode(if private { 0o600 } else { 0o644 })
				.open(&temp)?;
			serde_json::to_writer(&mut file, value).map_err(io::Error::other)?;
			file.flush()?;
			fs::rename(&temp, path)
		})();
		if result.is_err() {
			let _ = fs::remove_file(&temp);
		}
		result.map_err(BootError::Io)
	}
	fn remove(path: &Path) -> io::Result<()> {
		match fs::remove_file(path) {
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
			result => result,
		}
	}
	fn authorize(home: &Path, key: &str) -> Result<(), BootError> {
		if key.is_empty() || key.contains(['\n', '\r']) {
			return Err(
				io::Error::new(
					io::ErrorKind::InvalidInput,
					stencil_i18n::tr!("daemon.remote_boot.authorized_key_must_one_nonempty_line",)
						.into_owned(),
				)
				.into(),
			);
		}
		let dir = home.join(".ssh");
		fs::create_dir_all(&dir)?;
		fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
		let path = dir.join("authorized_keys");
		let mut file = stencil_os::fs::private_files()
			.read(true)
			.append(true)
			.create(true)
			.open(path)?;
		file.set_permissions(fs::Permissions::from_mode(0o600))?;
		let mut text = String::new();
		file.read_to_string(&mut text)?;
		if !text.lines().any(|line| line == key) {
			if !text.is_empty() && !text.ends_with('\n') {
				file.write_all(b"\n")?;
			}
			writeln!(file, "{key}")?;
		}
		Ok(())
	}
	fn send_files(
		home: &Path,
		seed: &Seed,
		key: &str,
		keepalive: Option<&Keepalive>,
	) -> Result<(), BootError> {
		authorize(home, key)?;
		let dir = home.join(".config/tern");
		fs::create_dir_all(&dir)?;
		let machine = dir.join("machine.json");
		if let Some(keepalive) = keepalive {
			json_file(&machine, keepalive, true)?;
		} else {
			remove(&machine)?;
		}
		let host = NodeKey::load_or_create_seeded(&dir, HOST_KEYS, &seed.0)?;
		json_file(&dir.join("host-key.json"), &serve::host_key_json(&host), false)
	}
	fn expand(home: &Path, dir: &str) -> PathBuf {
		if dir == "~" {
			home.to_path_buf()
		} else if let Some(rest) = dir.strip_prefix("~/") {
			home.join(rest)
		} else {
			PathBuf::from(dir)
		}
	}
	/// Starts an applied environment; unapplied builds are deliberately inert.
	fn start_applied_environment(home: &Path, log: &Path) -> Result<(), BootError> {
		let path = home.join(".config/tern/environment.json");
		let bytes = match fs::read(path) {
			Ok(b) => b,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
			Err(e) => return Err(e.into()),
		};
		let environment: EnvironmentFile =
			serde_json::from_slice(&bytes).map_err(BootError::Malformed)?;
		if !environment.applied {
			return Ok(());
		}
		super::launch_start(
			&expand(home, &environment.dir),
			&environment.start,
			&environment.env,
			log,
		)?;
		Ok(())
	}
	fn git(dir: Option<&Path>, args: &[&std::ffi::OsStr]) -> Result<String, BootError> {
		let mut command = Command::new("git");
		command.args(args).stdin(Stdio::null());
		if let Some(dir) = dir {
			command.current_dir(dir);
		}
		let output = command.output()?;
		if !output.status.success() {
			return Err(BootError::Git(String::from_utf8_lossy(&output.stderr).trim().to_owned()));
		}
		Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
	}
	fn checksum(path: &Path, expected: &str) -> Result<(), BootError> {
		let mut file = fs::File::open(path)?;
		let mut digest = Sha256::new();
		let mut buffer = [0; 16384];
		loop {
			let len = file.read(&mut buffer)?;
			if len == 0 {
				break;
			}
			digest.update(&buffer[..len]);
		}
		if hex::encode(&digest.finalize()) != expected {
			return Err(BootError::ShaMismatch);
		}
		Ok(())
	}
	fn build(home: &Path, boot_path: &Path, job: &BuildJob, output: &Path) -> Result<(), BootError> {
		let started = Instant::now();
		let mut setup_ms = 0;
		let mut exit_code = None;
		fs::create_dir_all(output)?;
		let bundle = match &job.source {
			Source::File { path, .. } => path.clone(),
			Source::Url { .. } => home.join(".cache/tern/build/source.bundle"),
		};
		let result = (|| {
			job.definition
				.validate()
				.map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
			let expected = match &job.source {
				Source::File { sha256, .. } => sha256,
				Source::Url { url, sha256 } => {
					if let Some(parent) = bundle.parent() {
						fs::create_dir_all(parent)?;
					}
					// A fresh machine may have no certificates of its own.
					let config = stencil_thread::ureq::config()
						.tls_config(stencil_thread::ureq::tls(ureq::tls::RootCerts::WebPki))
						.build();
					let mut response = stencil_thread::ureq::agent(config)
						.get(url)
						.call()
						.map_err(|e| BootError::Download(e.to_string()))?;
					let mut file = stencil_os::fs::private_files()
						.write(true)
						.create(true)
						.truncate(true)
						.open(&bundle)?;
					io::copy(&mut response.body_mut().as_reader(), &mut file)
						.map_err(|e| BootError::Download(e.to_string()))?;
					sha256
				},
			};
			checksum(&bundle, expected)?;
			let dir = expand(home, &job.definition.dir);
			if let Some(parent) = dir.parent() {
				fs::create_dir_all(parent)?;
			}
			git(None, &["clone".as_ref(), "--".as_ref(), bundle.as_os_str(), dir.as_os_str()])?;
			git(Some(&dir), &["checkout".as_ref(), job.branch.as_ref()])?;
			git(Some(&dir), &[
				"remote".as_ref(),
				"set-url".as_ref(),
				"origin".as_ref(),
				job.remote.as_ref(),
			])?;
			remove(boot_path)?;
			remove(&bundle)?;
			if !job.definition.notes.is_empty() {
				let notes = home.join(".omp/agent/AGENTS.md");
				fs::create_dir_all(notes.parent().expect("notes parent"))?;
				crate::cloud::apply::merge_notes(
					&notes,
					&ProjectKey(job.project.clone()),
					&job.definition.notes,
				)
				.map_err(|why| BootError::Io(io::Error::other(why)))?;
			}
			let environment = EnvironmentFile {
				project:         ProjectKey(job.project.clone()),
				version:         job.version,
				definition_hash: job.definition.hash(),
				commit:          git(Some(&dir), &["rev-parse".as_ref(), "HEAD".as_ref()])?,
				dir:             dir.to_string_lossy().into_owned(),
				maintenance:     job.definition.maintenance.clone(),
				start:           job.definition.start.clone(),
				env:             job.definition.env.clone(),
				applied:         false,
			};
			json_file(&home.join(".config/tern/environment.json"), &environment, false)?;
			let log = fs::File::create(output.join("log"))?;
			let setup_started = Instant::now();
			let mut child = Command::new("bash")
				.args(["-euo", "pipefail", "-lc", &job.definition.setup])
				.current_dir(&dir)
				.envs(&job.definition.env)
				.stdin(Stdio::null())
				.stdout(log.try_clone()?)
				.stderr(log)
				.process_group(0)
				.spawn()?;
			let status = loop {
				if let Some(status) = child.try_wait()? {
					break status;
				}
				if setup_started.elapsed() >= Duration::from_secs(u64::from(job.timeout_s)) {
					// The child leads its own newly created process group.
					let _ =
						stencil_os::process::signal_group(child.id(), stencil_os::process::Signal::Kill);
					let status = child.wait()?;
					setup_ms = setup_started.elapsed().as_millis();
					exit_code = status.code();
					return Err(
						io::Error::new(
							io::ErrorKind::TimedOut,
							stencil_i18n::tr!("daemon.remote_boot.setup_timed_out",).into_owned(),
						)
						.into(),
					);
				}
				std::thread::sleep(Duration::from_millis(20));
			};
			setup_ms = setup_started.elapsed().as_millis();
			exit_code = status.code();
			if !status.success() {
				return Err(io::Error::other(format!("setup exited with {status}")).into());
			}
			Ok(())
		})();
		// Boot credentials and source bundles must not survive success or
		// failure.
		let cleanup = remove(boot_path).and_then(|()| remove(&bundle));
		let result = result.and_then(|()| cleanup.map_err(BootError::Io));
		json_file(
			&output.join("status.json"),
			&Status {
				state: if result.is_ok() { "ready" } else { "failed" },
				exit_code,
				setup_ms,
				total_ms: started.elapsed().as_millis(),
				error: result.as_ref().err().map(ToString::to_string),
			},
			false,
		)?;
		result
	}
	fn read_boot(path: &Path) -> Result<Boot, BootError> {
		let bytes = fs::read(path).map_err(BootError::Unreadable)?;
		serde_json::from_slice(&bytes).map_err(|error| {
			if error.to_string().contains("bad seed:") {
				BootError::BadSeed
			} else {
				BootError::Malformed(error)
			}
		})
	}
	pub(super) fn main(args: &[String]) -> ExitCode {
		let run = || -> Result<ExitCode, BootError> {
			let [file] = args else {
				return Err(
					io::Error::new(
						io::ErrorKind::InvalidInput,
						stencil_i18n::tr!("daemon.remote_boot.usage_boot_file",).into_owned(),
					)
					.into(),
				);
			};
			let path = Path::new(file);
			let boot = read_boot(path)?;
			let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
				io::Error::new(
					io::ErrorKind::NotFound,
					stencil_i18n::tr!("daemon.remote_boot.home_set",).into_owned(),
				)
			})?;
			match boot.mode {
				Mode::Send { authorized_key, keepalive } => {
					send_files(&home, &boot.seed, &authorized_key, keepalive.as_ref())?;
					remove(path)?;
					start_applied_environment(&home, Path::new("/tmp/tern-boot/start.log"))?;
					Ok(serve::main(&[
						String::from("--user"),
						String::from("--state-dir"),
						home.join(".config/tern").to_string_lossy().into_owned(),
					]))
				},
				Mode::Build(job) => {
					build(&home, path, &job, Path::new("/tmp/tern-build"))?;
					Ok(ExitCode::SUCCESS)
				},
			}
		};
		match run() {
			Ok(code) => code,
			Err(error) => {
				stencil_trace::errln!(
					"{}",
					stencil_i18n::tr!(
						"daemon.remote_boot.boot",
						error = stencil_i18n::Arg::display(&error),
					)
				);
				ExitCode::FAILURE
			},
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		fn fixture(build_mode: bool) -> &'static str {
			if build_mode {
				include_str!("../../../goldens/fixtures/cloud/boot-build.json")
			} else {
				include_str!("../../../goldens/fixtures/cloud/boot-send.json")
			}
		}

		#[test]
		fn send_permissions_identity_and_null_keepalive() {
			let home = tempfile::tempdir().unwrap();
			let Boot { seed, mode: Mode::Send { authorized_key, keepalive }, .. } =
				serde_json::from_str(fixture(false)).unwrap()
			else {
				panic!("send")
			};
			send_files(home.path(), &seed, &authorized_key, keepalive.as_ref()).unwrap();
			send_files(home.path(), &seed, &authorized_key, keepalive.as_ref()).unwrap();
			assert_eq!(
				fs::read_to_string(home.path().join(".ssh/authorized_keys")).unwrap(),
				format!("{authorized_key}\n")
			);
			for (path, mode) in
				[(".ssh", 0o700), (".ssh/authorized_keys", 0o600), (".config/tern/machine.json", 0o600)]
			{
				assert_eq!(
					fs::metadata(home.path().join(path))
						.unwrap()
						.permissions()
						.mode()
						& 0o777,
					mode
				);
			}
			let dir = home.path().join(".config/tern");
			let host = NodeKey::load_or_create(&dir, HOST_KEYS).unwrap();
			let value: serde_json::Value =
				serde_json::from_slice(&fs::read(dir.join("host-key.json")).unwrap()).unwrap();
			assert_eq!(
				value,
				serde_json::json!({"endpoint_id": host.id().to_string(), "fingerprint": host.fingerprint()})
			);
			send_files(home.path(), &seed, &authorized_key, None).unwrap();
			assert!(!dir.join("machine.json").exists());
		}

		fn local_job(home: &Path, setup: &str) -> (BuildJob, PathBuf, String) {
			let repo = home.join("source");
			fs::create_dir(&repo).unwrap();
			git(Some(&repo), &["init".as_ref(), "-b".as_ref(), "main".as_ref()]).unwrap();
			fs::write(repo.join("README"), "source\n").unwrap();
			git(Some(&repo), &["add".as_ref(), ".".as_ref()]).unwrap();
			git(Some(&repo), &[
				"-c".as_ref(),
				"user.name=Test".as_ref(),
				"-c".as_ref(),
				"user.email=test@example.com".as_ref(),
				"-c".as_ref(),
				"commit.gpgsign=false".as_ref(),
				"commit".as_ref(),
				"-m".as_ref(),
				"initial".as_ref(),
			])
			.unwrap();
			let commit = git(Some(&repo), &["rev-parse".as_ref(), "HEAD".as_ref()]).unwrap();
			let bundle = home.join("source.bundle");
			git(Some(&repo), &[
				"bundle".as_ref(),
				"create".as_ref(),
				bundle.as_os_str(),
				"--all".as_ref(),
			])
			.unwrap();
			let sum = hex::encode(&Sha256::digest(fs::read(&bundle).unwrap()));
			let Boot { mode: Mode::Build(mut job), .. } = serde_json::from_str(fixture(true)).unwrap()
			else {
				panic!("build")
			};
			job.source = Source::File { path: bundle, sha256: sum };
			job.definition.setup = setup.to_owned();
			job.timeout_s = 5;
			let boot = home.join("boot.json");
			fs::write(&boot, "secret boot credentials").unwrap();
			(job, boot, commit)
		}

		#[test]
		fn local_build_runs_setup_and_cleans_credentials() {
			let home = tempfile::tempdir().unwrap();
			let (job, boot, commit) =
				local_job(home.path(), "test \"$NODE_ENV\" = development; printf ready > marker");
			let output = home.path().join("status");
			build(home.path(), &boot, &job, &output).unwrap();
			let dir = home.path().join("pi");
			assert_eq!(fs::read_to_string(dir.join("marker")).unwrap(), "ready");
			assert_eq!(
				git(Some(&dir), &["remote".as_ref(), "get-url".as_ref(), "origin".as_ref()]).unwrap(),
				job.remote
			);
			assert!(!boot.exists());
			let Source::File { path, .. } = &job.source else {
				panic!("file")
			};
			assert!(!path.exists());
			let notes = fs::read_to_string(home.path().join(".omp/agent/AGENTS.md")).unwrap();
			let key = hex::encode(job.project.as_bytes());
			assert_eq!(
				notes,
				format!(
					"<!-- tern-environment:{key} -->\n## Cloud environment: {}\n\n{}\n<!-- \
					 /tern-environment:{key} -->\n",
					job.project,
					job.definition.notes.trim_end()
				)
			);
			let environment: EnvironmentFile = serde_json::from_slice(
				&fs::read(home.path().join(".config/tern/environment.json")).unwrap(),
			)
			.unwrap();
			assert!(!environment.applied);
			assert_eq!(environment.commit, commit);
			let status: serde_json::Value =
				serde_json::from_slice(&fs::read(output.join("status.json")).unwrap()).unwrap();
			assert_eq!(status["state"], "ready");
			assert_eq!(status["exit_code"], 0);
			assert!(status["error"].is_null());
		}

		#[test]
		fn setup_failure_and_checksum_failure_write_status() {
			for mismatch in [false, true] {
				let home = tempfile::tempdir().unwrap();
				let (mut job, boot, _) = local_job(home.path(), "exit 7");
				if mismatch {
					let Source::File { sha256, .. } = &mut job.source else {
						panic!("file")
					};
					*sha256 = "0".repeat(64);
				}
				let output = home.path().join("status");
				let error = build(home.path(), &boot, &job, &output).unwrap_err();
				let status: serde_json::Value =
					serde_json::from_slice(&fs::read(output.join("status.json")).unwrap()).unwrap();
				assert_eq!(status["state"], "failed");
				assert!(status["error"].is_string());
				assert!(!boot.exists());
				if mismatch {
					assert!(matches!(error, BootError::ShaMismatch));
					assert!(!home.path().join("pi").exists());
					assert!(status["exit_code"].is_null());
				} else {
					assert_eq!(status["exit_code"], 7);
				}
			}
		}

		#[test]
		fn setup_timeout_kills_its_process_group() {
			let home = tempfile::tempdir().unwrap();
			let (mut job, boot, _) = local_job(home.path(), "sleep 30 & wait");
			job.timeout_s = 0;
			let output = home.path().join("status");
			assert!(build(home.path(), &boot, &job, &output).is_err());
			let status: serde_json::Value =
				serde_json::from_slice(&fs::read(output.join("status.json")).unwrap()).unwrap();
			assert_eq!(status["state"], "failed");
			assert!(status["error"].as_str().unwrap().contains("timed out"));
			assert!(!boot.exists());
		}

		#[test]
		fn environment_start_is_gated_on_application() {
			let home = tempfile::tempdir().unwrap();
			let log = home.path().join("start.log");
			start_applied_environment(home.path(), &log).unwrap();
			assert!(!log.exists());
			let (job, boot, _) = local_job(home.path(), "true");
			build(home.path(), &boot, &job, &home.path().join("status")).unwrap();
			let path = home.path().join(".config/tern/environment.json");
			let mut environment: EnvironmentFile =
				serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
			// The presence of the marker signals completion, not just shell
			// redirection.
			environment.start = "printf started > started.tmp && mv started.tmp started".to_owned();
			json_file(&path, &environment, false).unwrap();
			start_applied_environment(home.path(), &log).unwrap();
			assert!(!log.exists());
			environment.applied = true;
			json_file(&path, &environment, false).unwrap();
			start_applied_environment(home.path(), &log).unwrap();
			let marker = home.path().join("pi/started");
			let deadline = Instant::now() + Duration::from_secs(5);
			while !marker.exists() && Instant::now() < deadline {
				std::thread::sleep(Duration::from_millis(10));
			}
			assert_eq!(fs::read_to_string(marker).unwrap(), "started");
		}

		#[test]
		fn malformed_request_creates_nothing() {
			let home = tempfile::tempdir().unwrap();
			let path = home.path().join("boot.json");
			fs::write(&path, "{bad").unwrap();
			assert!(matches!(read_boot(&path), Err(BootError::Malformed(_))));
			assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1);
			let mut value: serde_json::Value = serde_json::from_str(fixture(false)).unwrap();
			value["seed"] = serde_json::json!("not a seed");
			fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
			assert!(matches!(read_boot(&path), Err(BootError::BadSeed)));
		}
	}
}

#[cfg(test)]
mod protocol_tests {
	use super::*;

	#[test]
	fn fixtures_round_trip_on_every_desktop_target() {
		for text in [
			include_str!("../../../goldens/fixtures/cloud/boot-send.json"),
			include_str!("../../../goldens/fixtures/cloud/boot-build.json"),
		] {
			let boot: Boot = serde_json::from_str(text).unwrap();
			assert_eq!(
				serde_json::to_value(boot).unwrap(),
				serde_json::from_str::<serde_json::Value>(text).unwrap()
			);
		}
	}

	#[test]
	fn seed_rejects_wrong_length_and_non_lowercase_hex() {
		for value in ["", "ff", &"A".repeat(64), &"z".repeat(64)] {
			assert!(serde_json::from_value::<Seed>(serde_json::json!(value)).is_err());
		}
		assert_eq!(
			serde_json::from_value::<Seed>(serde_json::json!("00".repeat(32))).unwrap(),
			Seed([0; 32])
		);
	}
}
