//! Installing the built-in agents' npm adapters under Tern's agents
//! directory.
//!
//! Each adapter gets `agents/<id>/`: its `node_modules`, and `installed.json`
//! recording what is there. npm and bun run in a staging directory of their
//! own beside them, and only a finished install moves into place: npm undoes
//! an interrupted install when it exits, which can be long after the Tern
//! that started it is gone and another has installed the adapter.

use std::{
	collections::VecDeque,
	ffi::OsStr,
	fs::{self, File},
	io,
	path::Path,
	process::{Command, ExitStatus, Stdio},
};

use serde::{Deserialize, Serialize};
use stencil_os::path::which;
use stencil_thread::Qos;
use tokio::io::AsyncRead;

use crate::{
	Dirs,
	catalog::{Agent, Launch},
	registry,
};

/// What `agents/<id>/installed.json` records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
	/// The installed version.
	pub version: String,
	/// What runs an npm adapter: `node` or `bun`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub runner:  Option<String>,
	/// An npm adapter's bin, relative to `agents/<id>`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bin:     Option<String>,
}

/// What an install is doing, for the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
	/// A step started ("Installing @scope/name@1.2.3").
	Step(String),
	/// A line the installer printed.
	Output(String),
}

/// Why an install failed.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
	/// Neither npm (with node) nor bun is on `PATH`.
	#[error("{}", stencil_i18n::tr!("error.runner_needed", package = package.as_str()))]
	NoRunner {
		/// The npm package.
		package: String,
	},
	/// npm or bun failed.
	#[error("{}", stencil_i18n::tr!("error.install_failed", status = status.to_string(), output = output.as_str()))]
	Npm {
		/// How it exited.
		status: ExitStatus,
		/// Its last output lines.
		output: String,
	},
	/// The agent has no adapter for Tern to install.
	#[error("{}", stencil_i18n::tr!("error.no_adapter", name = name.as_str()))]
	Unsupported {
		/// The agent's name.
		name: String,
	},
	/// A file operation failed.
	#[error("{0}")]
	Io(#[from] io::Error),
}

/// How many output lines an error keeps.
const TAIL: usize = 40;

/// npm's launcher (on Windows the `.cmd` shim, not the extensionless shell
/// script beside it).
const NPM: &str = if cfg!(windows) { "npm.cmd" } else { "npm" };

/// What the names of the staging directories in `agents/<id>` start with.
const STAGING: &str = ".staging-";

/// Installs `agent`'s npm adapter at its target version.
///
/// Returns at once when that version is already [`installed`]. `path` is the
/// `PATH` npm and bun are looked up on and run under. Holds
/// `agents/<id>/.lock` for the whole install, so concurrent installs of one
/// agent wait for each other. A failed install leaves the previous one as it
/// was.
///
/// # Errors
///
/// [`InstallError::Unsupported`] for an agent without an adapter; otherwise
/// a missing runner, a failed npm or bun, or a file operation.
pub fn ensure(
	agent: &Agent,
	dirs: &Dirs,
	path: &OsStr,
	progress: &mut dyn FnMut(Progress),
) -> Result<Installed, InstallError> {
	let Launch::Npm { package, version, .. } = &agent.launch else {
		return Err(InstallError::Unsupported { name: agent.name.clone() });
	};
	let _span = tracing::info_span!("acp_install", id = %agent.id, %version).entered();
	let dir = dirs.agents.join(&agent.id);
	fs::create_dir_all(&dir)?;
	let lock = File::options()
		.create(true)
		.truncate(false)
		.write(true)
		.open(dir.join(".lock"))?;
	lock.lock()?;
	if let Some(previous) = installed(&agent.id, dirs)
		&& previous.version == *version
	{
		return Ok(previous);
	}
	sweep(&dir)?;
	let staging = tempfile::Builder::new().prefix(STAGING).tempdir_in(&dir)?;
	let done = npm(package, version, staging.path(), path, progress)?;
	swap_in(staging.path(), &dir)?;
	let json = serde_json::to_vec_pretty(&done).map_err(io::Error::other)?;
	registry::write_atomic(&dir.join("installed.json"), &json)?;
	tracing::info!("agent installed");
	Ok(done)
}

/// Deletes everything Tern installed for `id`.
pub fn remove(id: &str, dirs: &Dirs) -> io::Result<()> {
	match fs::remove_dir_all(dirs.agents.join(id)) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
		_ => Ok(()),
	}
}

/// What `installed.json` records for `id`, when it can be read and the bin it
/// names is there.
pub fn installed(id: &str, dirs: &Dirs) -> Option<Installed> {
	let dir = dirs.agents.join(id);
	let path = dir.join("installed.json");
	let bytes = fs::read(&path).ok()?;
	serde_json::from_slice::<Installed>(&bytes)
		.inspect_err(
			|e| tracing::warn!(path = %path.display(), error = %e, "malformed installed.json"),
		)
		.ok()
		.filter(|installed| {
			installed
				.bin
				.as_ref()
				.is_some_and(|bin| dir.join(bin).is_file())
		})
}

/// Deletes the staging directories interrupted installs left in `dir`, whose
/// lock the caller holds. One an orphaned npm still writes to may stay until
/// the next install.
fn sweep(dir: &Path) -> io::Result<()> {
	for entry in fs::read_dir(dir)? {
		let entry = entry?;
		if entry
			.file_name()
			.as_encoded_bytes()
			.starts_with(STAGING.as_bytes())
			&& let Err(error) = fs::remove_dir_all(entry.path())
		{
			tracing::warn!(path = %entry.path().display(), %error, "leftover staging directory kept");
		}
	}
	Ok(())
}

/// Moves the `node_modules` installed in `staging` into `dir`, and the one it
/// replaces into `staging`, to be deleted with it.
fn swap_in(staging: &Path, dir: &Path) -> io::Result<()> {
	let live = dir.join("node_modules");
	let replaced = staging.join("replaced");
	match fs::rename(&live, &replaced) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
		_ => {},
	}
	fs::rename(staging.join("node_modules"), &live).inspect_err(|_| {
		let _ = fs::rename(&replaced, &live);
	})
}

/// Installs `package@version` into `dir` with npm (when node is there too),
/// else bun.
fn npm(
	package: &str,
	version: &str,
	dir: &Path,
	path: &OsStr,
	progress: &mut dyn FnMut(Progress),
) -> Result<Installed, InstallError> {
	let spec = format!("{package}@{version}");
	let npm = which(NPM, path, None).filter(|_| which("node", path, None).is_some());
	let (mut command, runner) = if let Some(npm) = npm {
		let mut command = Command::new(npm);
		command.args(["install", "--prefix"]).arg(dir).args([
			"--save-exact",
			"--no-audit",
			"--no-fund",
			"--loglevel=error",
			&spec,
		]);
		(command, "node")
	} else if let Some(bun) = which("bun", path, None) {
		let mut command = Command::new(bun);
		command
			.args(["add", "--cwd"])
			.arg(dir)
			.args(["--exact", &spec]);
		(command, "bun")
	} else {
		return Err(InstallError::NoRunner { package: package.to_owned() });
	};
	// Without a package.json here, bun installs into the closest parent
	// directory that has one.
	fs::write(dir.join("package.json"), "{}")?;
	progress(Progress::Step(stencil_i18n::tr!("install.progress", package = spec.as_str())));
	command.env("PATH", path).current_dir(dir);
	let (status, output) = run(command, progress)?;
	if !status.success() {
		return Err(InstallError::Npm { status, output });
	}
	let package_dir = dir.join("node_modules").join(package);
	let bin = bin_of(&package_dir, package)
		.filter(|bin| package_dir.join(bin).is_file())
		.ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::InvalidData,
				stencil_i18n::tr!("error.missing_bin", package = package),
			)
		})?;
	Ok(Installed {
		version: version.to_owned(),
		runner:  Some(runner.to_owned()),
		bin:     Some(format!("node_modules/{package}/{bin}")),
	})
}

/// The bin of the npm package installed at `package_dir`, relative to it:
/// `bin` when it is a string, its only value, else the value under the
/// package's unscoped name.
fn bin_of(package_dir: &Path, package: &str) -> Option<String> {
	let json: serde_json::Value =
		serde_json::from_slice(&fs::read(package_dir.join("package.json")).ok()?).ok()?;
	let bin = match json.get("bin")? {
		serde_json::Value::String(bin) => bin.as_str(),
		serde_json::Value::Object(bins) if bins.len() == 1 => bins.values().next()?.as_str()?,
		serde_json::Value::Object(bins) => bins
			.get(package.rsplit('/').next().unwrap_or(package))?
			.as_str()?,
		_ => return None,
	};
	Some(bin.trim_start_matches("./").to_owned())
}

/// Runs `command`, sending each line of its stdout and stderr to `progress`:
/// its exit status and last [`TAIL`] lines.
fn run(
	mut command: Command,
	progress: &mut dyn FnMut(Progress),
) -> io::Result<(ExitStatus, String)> {
	stencil_os::console::windowless(&mut command)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	let mut child = {
		let _guard = stencil_os::io(Qos::User).enter();
		tokio::process::Command::from(command).spawn()?
	};
	let (tx, rx) = flume::unbounded();
	if let Some(stdout) = child.stdout.take() {
		forward(stdout, tx.clone());
	}
	if let Some(stderr) = child.stderr.take() {
		forward(stderr, tx);
	} else {
		drop(tx);
	}
	let mut tail = VecDeque::with_capacity(TAIL);
	for line in rx {
		if tail.len() == TAIL {
			tail.pop_front();
		}
		tail.push_back(line.clone());
		progress(Progress::Output(line));
	}
	let (done, waited) = flume::bounded(1);
	stencil_os::io(Qos::User).spawn(async move {
		let _ = done.send_async(child.wait().await).await;
	});
	let status = waited.recv().map_err(io::Error::other)??;
	Ok((status, Vec::from(tail).join("\n")))
}

/// Sends `reader`'s lines over `tx` from an I/O task until it ends.
fn forward(reader: impl AsyncRead + Unpin + Send + 'static, tx: flume::Sender<String>) {
	stencil_os::io(Qos::User).spawn(async move {
		let _ = stencil_os::process::read_lines(reader, |line| {
			let text = String::from_utf8_lossy(line);
			let text = text.trim_end_matches(['\r', '\n']);
			if !text.is_empty() {
				tx.send(text.to_owned()).map_err(io::Error::other)?;
			}
			Ok(())
		})
		.await;
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A temp package dir whose `package.json` has `bin`.
	fn package(bin: &str) -> tempfile::TempDir {
		let dir = tempfile::tempdir().unwrap();
		let json = format!(r#"{{"name":"@scope/agent-acp","version":"1.0.0","bin":{bin}}}"#);
		fs::write(dir.path().join("package.json"), json).unwrap();
		dir
	}

	#[test]
	fn bin_is_a_string_the_only_entry_or_the_unscoped_name() {
		let name = "@scope/agent-acp";
		let string = package(r#""./dist/index.js""#);
		assert_eq!(bin_of(string.path(), name).as_deref(), Some("dist/index.js"));
		let single = package(r#"{"whatever":"bin/run.js"}"#);
		assert_eq!(bin_of(single.path(), name).as_deref(), Some("bin/run.js"));
		let multi = package(r#"{"helper":"bin/helper.js","agent-acp":"bin/agent.js"}"#);
		assert_eq!(bin_of(multi.path(), name).as_deref(), Some("bin/agent.js"));
		let neither = package(r#"{"a":"a.js","b":"b.js"}"#);
		assert_eq!(bin_of(neither.path(), name), None);
	}

	/// An agents directory and a scripted npm that installs into it.
	#[cfg(unix)]
	struct Npm {
		root: tempfile::TempDir,
		dirs: Dirs,
		path: std::ffi::OsString,
	}

	#[cfg(unix)]
	impl Npm {
		/// Unpacks the package like npm, logs its `--prefix`, and fails before
		/// writing the bin while `npm.fail` exists.
		const SCRIPT: &str = r#"#!/bin/sh
echo "$3" >> "$0.log"
for spec; do :; done
package="$3/node_modules/${spec%@*}"
mkdir -p "$package/dist"
echo '{"bin":"dist/index.js"}' > "$package/package.json"
[ -e "$0.fail" ] && exit 1
echo "$spec" > "$package/dist/index.js"
"#;

		fn new() -> Self {
			use std::os::unix::fs::PermissionsExt as _;
			let root = tempfile::tempdir().unwrap();
			for (name, script) in [("npm", Self::SCRIPT), ("node", "#!/bin/sh\n")] {
				let file = root.path().join(name);
				fs::write(&file, script).unwrap();
				fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
			}
			let dirs = Dirs { agents: root.path().join("agents"), cache: root.path().join("cache") };
			let mut path = root.path().as_os_str().to_owned();
			path.push(":/usr/bin:/bin");
			Self { root, dirs, path }
		}

		fn agent(version: &str) -> Agent {
			Agent {
				id:         "fake".to_owned(),
				name:       "Fake".to_owned(),
				cli:        None,
				cli_path:   None,
				launch:     Launch::Npm {
					package: "@scope/fake-acp".to_owned(),
					version: version.to_owned(),
					cli_env: "FAKE_CLI",
				},
				source:     crate::catalog::Source::BuiltIn,
				version:    None,
				icon:       crate::catalog::AgentIcon::None,
				installed:  None,
				available:  true,
				typed:      true,
				host_tools: true,
			}
		}

		fn ensure(&self, version: &str) -> Result<Installed, InstallError> {
			ensure(&Self::agent(version), &self.dirs, &self.path, &mut |_| {})
		}

		/// Whether npm fails from now on.
		fn failing(&self, fails: bool) {
			let flag = self.root.path().join("npm.fail");
			if fails {
				fs::write(flag, "").unwrap();
			} else {
				fs::remove_file(flag).unwrap();
			}
		}

		/// The `--prefix` of every run so far.
		fn prefixes(&self) -> Vec<std::path::PathBuf> {
			let log = fs::read_to_string(self.root.path().join("npm.log")).unwrap();
			log.lines().map(Into::into).collect()
		}

		/// What the script the agent launches with holds: the installed spec.
		fn launched(&self) -> Option<String> {
			let spec = crate::launch::spec(&Self::agent("1.0.0"), &self.dirs, &self.path).ok()?;
			Some(fs::read_to_string(&spec.args[0]).unwrap().trim().to_owned())
		}
	}

	#[cfg(unix)]
	#[test]
	fn an_interrupted_npm_rolling_back_late_leaves_the_retry_installed() {
		let npm = Npm::new();
		npm.failing(true);
		npm.ensure("1.0.0").unwrap_err();
		npm.failing(false);
		npm.ensure("1.0.0").unwrap();
		// The first npm outlived its Tern and only now undoes its install.
		let _ = fs::remove_dir_all(npm.prefixes()[0].join("node_modules"));
		assert_eq!(npm.launched().as_deref(), Some("@scope/fake-acp@1.0.0"));
	}

	#[cfg(unix)]
	#[test]
	fn an_adapter_missing_its_files_is_installed_again() {
		let npm = Npm::new();
		npm.ensure("1.0.0").unwrap();
		fs::remove_dir_all(npm.dirs.agents.join("fake/node_modules")).unwrap();
		assert_eq!(installed("fake", &npm.dirs), None);
		npm.ensure("1.0.0").unwrap();
		assert_eq!(npm.launched().as_deref(), Some("@scope/fake-acp@1.0.0"));
		// Once whole, it isn't installed again.
		npm.ensure("1.0.0").unwrap();
		assert_eq!(npm.prefixes().len(), 2);
	}

	#[cfg(unix)]
	#[test]
	fn a_failed_update_keeps_the_old_adapter_and_the_next_replaces_it() {
		let npm = Npm::new();
		npm.ensure("1.0.0").unwrap();
		npm.failing(true);
		npm.ensure("2.0.0").unwrap_err();
		assert_eq!(npm.launched().as_deref(), Some("@scope/fake-acp@1.0.0"));
		npm.failing(false);
		// A Tern that died mid-install left its staging directory.
		let dir = npm.dirs.agents.join("fake");
		fs::create_dir_all(dir.join(".staging-dead/node_modules")).unwrap();
		npm.ensure("2.0.0").unwrap();
		assert_eq!(npm.launched().as_deref(), Some("@scope/fake-acp@2.0.0"));
		let mut left: Vec<_> = fs::read_dir(&dir)
			.unwrap()
			.map(|entry| entry.unwrap().file_name())
			.collect();
		left.sort();
		assert_eq!(left, [".lock", "installed.json", "node_modules"]);
	}
}
