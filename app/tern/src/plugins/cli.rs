//! `tern plugin …`: the plugins directory's packages and catalog
//! ([`crate::daemon::cli`] parses and prints).
//!
//! The catalog comes from the session daemon, else from the directory; its
//! packages are installed from git or a local directory, removed, linked
//! and unlinked.
//!
//! An installed package is a copy at `<plugins>/<id>`; a linked one stays
//! where it is, named by `<plugins>/<id>.path`. Every change is staged in a
//! dot-named sibling (which the loader skips) and renamed into place. A
//! copy installed from git holds a [`ORIGIN`] file naming the repository
//! and the commit it came from; the loader reads only the files a manifest
//! names, so it never sees that one.

use std::{
	fs, io,
	path::{Path, PathBuf},
	process::{Command, Output, Stdio},
	time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tern_plugins::{
	catalog::{Catalog, Entry, Status},
	manifest::{self, Manifest},
};

use crate::{daemon::script::Script, settings::Settings};

/// The file in a copy installed from git that holds its [`Origin`].
const ORIGIN: &str = ".tern-origin.json";

/// A package `install` or `link` put in place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Added {
	/// The plugin id.
	pub id:      String,
	/// Its version.
	pub version: String,
	/// Where it lives now: the copy, or the linked directory.
	pub dir:     PathBuf,
	/// The full id of the commit installed from git; `None` for a local
	/// directory or a link.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub commit:  Option<String>,
	/// What its user should know about how it got here: it was cloned over
	/// plain `http://`, which anyone on the network can alter. `None`
	/// otherwise.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub warning: Option<String>,
}

/// Where a copy installed from git came from, kept in it as [`ORIGIN`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Origin {
	/// The repository cloned.
	url:    String,
	/// The package's directory in the repository; its root when `None`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	path:   Option<String>,
	/// The full id of the commit installed.
	commit: String,
}

/// The plugins directory ([`super::dir`]).
///
/// # Errors
/// When this machine has no config directory.
pub fn plugins_dir() -> io::Result<PathBuf> {
	super::dir().ok_or_else(|| {
		io::Error::new(
			io::ErrorKind::NotFound,
			stencil_i18n::tr!("cli.plugins_cli.no_config_directory_for_plugins").into_owned(),
		)
	})
}

/// The catalog of the daemon serving window `window` as it said hello,
/// else the plugins directory's ([`local`]).
pub fn catalog(window: &str) -> Catalog {
	Script::connect(window)
		.ok()
		.and_then(|script| script.plugins().map(Catalog::from_json))
		.and_then(|parsed| {
			parsed
				.inspect_err(|error| tracing::warn!(%error, "cannot decode the daemon's plugins"))
				.ok()
		})
		.unwrap_or_else(local)
}

/// The plugins directory's catalog without running any plugin: every valid
/// package ready unless the settings turn it off.
pub fn local() -> Catalog {
	let Some(dir) = super::dir() else {
		return Catalog { canvas: true, ..Catalog::default() };
	};
	let installed = manifest::load(&dir);
	let switches = super::switches(&Settings::load());
	Catalog {
		plugins:  installed
			.packages
			.iter()
			.map(|package| {
				package.entry(if switches.allows(package.id()) {
					Status::Ready
				} else {
					Status::Disabled
				})
			})
			.collect(),
		problems: installed.problems,
		jit:      false,
		canvas:   true,
	}
}

/// Has the daemon serving window `window` reload plugin `plugin`, or all
/// its plugins when `plugin` is empty (its windows reload the same); its
/// new catalog.
///
/// # Errors
/// When no daemon runs, or it does not answer with a catalog.
pub fn reload(window: &str, plugin: &str) -> io::Result<Catalog> {
	let script = Script::connect(window).map_err(|_| {
		io::Error::new(
			io::ErrorKind::NotConnected,
			stencil_i18n::tr!("cli.plugins_cli.no_daemon_running").into_owned(),
		)
	})?;
	let json = script.reload_plugins(plugin)?;
	Catalog::from_json(&json).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Reloads the daemon serving window `window` after a change to the
/// plugins directory.
///
/// Returns what to tell the user: whether there is no daemon, why the reload
/// failed, the plugins that fail and the directory's problems, or nothing.
pub fn apply(window: &str) -> String {
	let Ok(script) = Script::connect(window) else {
		return stencil_i18n::tr!("cli.plugins_cli.apply_next_start").into_owned();
	};
	match script.reload_plugins("").and_then(|json| {
		Catalog::from_json(&json).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
	}) {
		Ok(catalog) => trouble(&catalog),
		Err(error) => stencil_i18n::tr!(
			"cli.plugins_cli.the_daemon_did_not_reload_its_plugins",
			error = stencil_i18n::Arg::display(&error),
		),
	}
}

/// Whether every plugin in `catalog` loaded and nothing else is wrong.
pub fn healthy(catalog: &Catalog) -> bool {
	catalog.problems.is_empty()
		&& catalog
			.plugins
			.iter()
			.all(|entry| !matches!(entry.status, Status::Failed(_)))
}

/// `catalog` as text: a line per plugin (`ID VERSION NAME — N blocks, M
/// lenses[, window]  STATUS`), then a line per problem.
pub fn text(catalog: &Catalog) -> String {
	if catalog.plugins.is_empty() && catalog.problems.is_empty() {
		return stencil_i18n::tr!("cli.plugins_cli.no_plugins").into_owned();
	}
	let lines: Vec<String> = catalog
		.plugins
		.iter()
		.map(line)
		.chain(catalog.problems.iter().map(|p| {
			stencil_i18n::tr!(
				"cli.plugins_cli.problem",
				value_1 = stencil_i18n::Arg::display(&p.dir),
				value_2 = stencil_i18n::Arg::display(&p.error),
			)
		}))
		.collect();
	lines.join("\n")
}

/// The lines of [`text`] about what failed: plugins that did not load and
/// the problems.
fn trouble(catalog: &Catalog) -> String {
	let lines: Vec<String> = catalog
		.plugins
		.iter()
		.filter(|entry| matches!(entry.status, Status::Failed(_)))
		.map(line)
		.chain(catalog.problems.iter().map(|p| {
			stencil_i18n::tr!(
				"cli.plugins_cli.problem",
				value_1 = stencil_i18n::Arg::display(&p.dir),
				value_2 = stencil_i18n::Arg::display(&p.error),
			)
		}))
		.collect();
	lines.join("\n")
}

/// One plugin's line of [`text`].
fn line(entry: &Entry) -> String {
	let status = match &entry.status {
		Status::Ready => stencil_i18n::tr!("cli.plugins_cli.ready"),
		Status::Disabled => stencil_i18n::tr!("cli.plugins_cli.disabled"),
		Status::Failed(why) => return format!("{}failed: {}", head(entry), first_line(why)),
	};
	if entry.paused.is_empty() {
		format!("{}{status}", head(entry))
	} else {
		stencil_i18n::tr!(
			"cli.plugins_cli.paused_over_budget",
			value_1 = head(entry),
			status = status,
			value_3 = entry.paused.join(", "),
		)
	}
}

/// A plugin line up to its status.
fn head(entry: &Entry) -> String {
	let window = if entry.window {
		stencil_i18n::tr!("cli.plugins_cli.window_suffix")
	} else {
		std::borrow::Cow::Borrowed("")
	};
	stencil_i18n::tr!(
		"cli.plugins_cli.catalog_head",
		id = entry.id.as_str(),
		version = entry.version.as_str(),
		name = entry.localized_name(),
		blocks = entry.blocks.len(),
		lenses = entry.lenses.len(),
		window = window,
	)
}

/// The first line of `text`.
fn first_line(text: &str) -> &str {
	text.lines().next().unwrap_or_default()
}

/// Installs the package at `source` as `<plugins>/<id>`.
///
/// A git source (an `https://`, `http://`, `git@` or `ssh://` URL, or
/// `github.com/OWNER/REPO[/PATH]`, whose package is the clone's directory
/// PATH) is cloned first, and the copy records the repository and the
/// commit installed; anything else is a local directory. `force` replaces
/// an installed copy of the same id. A clone over plain `http://` installs
/// with a warning for the caller to show ([`Added::warning`]).
///
/// # Errors
/// When `source` is not a valid package, git fails, PATH is not a directory
/// inside the clone, the id is already installed (always when linked), or
/// copying fails.
pub fn install(source: &str, force: bool) -> io::Result<Added> {
	let plugins = plugins_dir()?;
	let Some(git) = remote(source) else {
		return put(&plugins, &local_dir(source)?, None, force, crate::release());
	};
	let fetched = git.fetch()?;
	let mut added = put(&plugins, &fetched.dir, Some(&fetched.origin), force, crate::release())?;
	added.warning = git.warning();
	Ok(added)
}

/// Installs the package in directory `from` as `<plugins>/<id>`, with
/// `origin` recorded in the copy ([`install`]).
fn put(
	plugins: &Path,
	from: &Path,
	origin: Option<&Origin>,
	force: bool,
	release: Option<&str>,
) -> io::Result<Added> {
	let manifest = validate(from, release)?;
	let id = manifest.id.clone();
	let dest = plugins.join(&id);
	let found = manifest::load(plugins)
		.packages
		.into_iter()
		.find(|p| p.id() == id)
		.map(|p| p.dir);
	let linked = plugins.join(format!("{id}.path")).is_file()
		|| found
			.as_deref()
			.is_some_and(|dir| dir.parent() != Some(plugins));
	let at = found.as_deref().unwrap_or(&dest).display();
	if linked {
		return Err(io::Error::new(
			io::ErrorKind::AlreadyExists,
			stencil_i18n::tr!(
				"cli.plugins_cli.is_linked_use_unlink_first",
				id = stencil_i18n::Arg::display(&id),
				at = stencil_i18n::Arg::display(&at),
			),
		));
	}
	if !force && (found.is_some() || fs::symlink_metadata(&dest).is_ok()) {
		return Err(io::Error::new(
			io::ErrorKind::AlreadyExists,
			stencil_i18n::tr!(
				"cli.plugins_cli.is_already_installed_force_replaces_it",
				id = stencil_i18n::Arg::display(&id),
				at = stencil_i18n::Arg::display(&at),
			),
		));
	}
	fs::create_dir_all(plugins)?;
	let staging = Scratch(sibling(plugins, &id, "new"));
	remove_any(&staging.0).or_else(absent)?;
	copy(from, &staging.0)?;
	if let Some(origin) = origin {
		let text = serde_json::to_vec_pretty(origin).map_err(io::Error::other)?;
		fs::write(staging.0.join(ORIGIN), text)?;
	}
	replace(&staging.0, &dest)?;
	if let Some(old) = found.filter(|dir| *dir != dest) {
		remove_any(&old)?;
	}
	Ok(Added {
		id,
		version: manifest.version,
		dir: dest,
		commit: origin.map(|o| o.commit.clone()),
		warning: None,
	})
}

/// Removes installed package `id` (a directory in the plugins directory).
///
/// # Errors
/// When `id` is linked (`unlink` removes those), not installed, or cannot
/// be removed.
pub fn remove(id: &str) -> io::Result<PathBuf> {
	let plugins = plugins_dir()?;
	named(id)?;
	let linked = || {
		io::Error::new(
			io::ErrorKind::InvalidInput,
			stencil_i18n::tr!(
				"cli.plugins_cli.is_linked_use_unlink",
				id = stencil_i18n::Arg::display(&id),
			),
		)
	};
	if plugins.join(format!("{id}.path")).is_file() {
		return Err(linked());
	}
	let found = manifest::load(&plugins)
		.packages
		.into_iter()
		.find(|p| p.id() == id)
		.map(|p| p.dir);
	let dir = match found {
		Some(dir) if dir.parent() == Some(plugins.as_path()) => dir,
		Some(_) => return Err(linked()),
		None => {
			let dir = plugins.join(id);
			if fs::symlink_metadata(&dir).is_err() {
				return Err(not_found(id, &plugins));
			}
			dir
		},
	};
	remove_any(&dir)?;
	Ok(dir)
}

/// Links the package in directory `dir` as `<plugins>/<id>.path`, which
/// names its absolute path.
///
/// # Errors
/// When `dir` is not a valid package, another package has its id, or the
/// link cannot be written.
pub fn link(dir: &str) -> io::Result<Added> {
	let plugins = plugins_dir()?;
	let target = local_dir(dir)?;
	let manifest = validate(&target, crate::release())?;
	let id = manifest.id;
	let file = plugins.join(format!("{id}.path"));
	let other = manifest::load(&plugins)
		.packages
		.into_iter()
		.find(|p| p.id() == id && p.dir != target);
	if let Some(other) = other.filter(|_| !file.is_file()) {
		return Err(io::Error::new(
			io::ErrorKind::AlreadyExists,
			stencil_i18n::tr!(
				"cli.plugins_cli.is_already_installed",
				id = stencil_i18n::Arg::display(&id),
				value_2 = stencil_i18n::Arg::display(&(other.dir.display())),
			),
		));
	}
	let text = target.to_str().ok_or_else(|| {
		io::Error::new(
			io::ErrorKind::InvalidInput,
			stencil_i18n::tr!(
				"cli.plugins_cli.is_not_utf",
				value_1 = stencil_i18n::Arg::display(&(target.display())),
			),
		)
	})?;
	fs::create_dir_all(&plugins)?;
	let staging = sibling(&plugins, &id, "link");
	fs::write(&staging, format!("{text}\n"))?;
	fs::rename(&staging, &file).inspect_err(|_| {
		let _ = fs::remove_file(&staging);
	})?;
	Ok(Added { id, version: manifest.version, dir: target, commit: None, warning: None })
}

/// Removes linked package `id`'s `.path` file (the package stays where it
/// is); the file removed.
///
/// # Errors
/// When `id` is installed rather than linked, not there at all, or the
/// file cannot be removed.
pub fn unlink(id: &str) -> io::Result<PathBuf> {
	let plugins = plugins_dir()?;
	named(id)?;
	let file = plugins.join(format!("{id}.path"));
	if file.is_file() {
		fs::remove_file(&file)?;
		return Ok(file);
	}
	let found = manifest::load(&plugins)
		.packages
		.into_iter()
		.find(|p| p.id() == id)
		.map(|p| p.dir);
	match found {
		Some(dir) if dir.parent() != Some(plugins.as_path()) => {
			let file = link_to(&plugins, &dir)?.ok_or_else(|| not_found(id, &plugins))?;
			fs::remove_file(&file)?;
			Ok(file)
		},
		Some(_) => Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			stencil_i18n::tr!(
				"cli.plugins_cli.is_installed_not_linked_use_remove",
				id = stencil_i18n::Arg::display(&id),
			),
		)),
		None => Err(not_found(id, &plugins)),
	}
}

/// Writes the `tern` module's Luau type definitions to `dir/tern.d.luau`
/// (for luau-lsp); the file written.
///
/// # Errors
/// When the file cannot be written.
pub fn types(dir: &str) -> io::Result<PathBuf> {
	let dir = std::env::current_dir()?.join(dir);
	fs::create_dir_all(&dir)?;
	let file = dir.join("tern.d.luau");
	fs::write(&file, tern_plugins::TYPES)?;
	Ok(file)
}

/// Runs `scenarios` headless with the package in `dir` loaded first, and
/// answers how they went: `tern shot`'s exit code.
///
/// A scenario is a file, or a directory for its `.txt` files; with none,
/// the package's `tests` directory. Each plays in this executable's `tern
/// shot` after a `plugins load` of the package, so the user's plugins and
/// their data stay out of it. Its shots go to `out`, else to a temporary
/// directory of the run's own: never into the package, whose directory a
/// window that links it watches and reloads on.
///
/// # Errors
/// When `dir` holds no valid package, there is no scenario to run, or this
/// executable cannot be started.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn test(
	dir: &str,
	scenarios: &[&str],
	out: Option<&str>,
) -> io::Result<std::process::ExitCode> {
	use std::{io::Write as _, process::ExitCode};

	let package = local_dir(dir)?;
	validate(&package, crate::release())?;
	let named: Vec<PathBuf> = if scenarios.is_empty() {
		vec![package.join("tests")]
	} else {
		scenarios.iter().map(PathBuf::from).collect()
	};
	// `tern shot` lists the scenarios; with none it would play Tern's own.
	for path in &named {
		let none = if path.is_dir() {
			!fs::read_dir(path)?
				.filter_map(Result::ok)
				.any(|entry| entry.path().extension().is_some_and(|e| e == "txt"))
		} else {
			scenarios.is_empty()
		};
		if none {
			return Err(io::Error::new(
				io::ErrorKind::NotFound,
				stencil_i18n::tr!(
					"cli.plugins_cli.no_scenarios",
					path = stencil_i18n::Arg::display(&path.display()),
				),
			));
		}
	}
	let mut prelude = tempfile::NamedTempFile::new()?;
	writeln!(prelude, "{}", crate::view::world::Plugins::Load(package.display().to_string()))?;
	let out = match out {
		Some(dir) => PathBuf::from(dir),
		None => tempfile::Builder::new()
			.prefix("tern-plugin-test-")
			.tempdir()?
			.keep(),
	};
	let status = Command::new(std::env::current_exe()?)
		.arg("shot")
		.arg("--prelude")
		.arg(prelude.path())
		.arg("--out")
		.arg(out)
		.args(&named)
		.status()?;
	Ok(status
		.code()
		.and_then(|code| u8::try_from(code).ok())
		.map_or(ExitCode::FAILURE, ExitCode::from))
}

/// The `.path` file in `plugins` that names `dir`.
fn link_to(plugins: &Path, dir: &Path) -> io::Result<Option<PathBuf>> {
	for entry in fs::read_dir(plugins)? {
		let path = entry?.path();
		if path.extension().is_some_and(|e| e == "path")
			&& fs::read_to_string(&path).is_ok_and(|text| Path::new(text.trim()) == dir)
		{
			return Ok(Some(path));
		}
	}
	Ok(None)
}

/// A git source of [`install`]: the repository and the package's directory
/// in it.
#[derive(Debug, PartialEq, Eq)]
struct Git {
	url: String,
	/// The package's directory in the clone; its root when `None`.
	dir: Option<String>,
}

/// A repository [`Git::fetch`] cloned.
struct Fetched {
	/// The clone, removed when dropped.
	_clone: Scratch,
	/// The package's directory in the clone.
	dir:    PathBuf,
	/// The repository and the commit cloned.
	origin: Origin,
}

impl Git {
	/// A shallow clone of the repository, the package's directory in it and
	/// the commit checked out.
	///
	/// # Errors
	/// When git fails, or `dir` is missing, a file or outside the clone.
	fn fetch(&self) -> io::Result<Fetched> {
		let scratch = clone(&self.url, self.dir.as_deref())?;
		let dir = match &self.dir {
			Some(dir) => inside(&scratch.0, dir, &self.url)?,
			None => scratch.0.clone(),
		};
		let rev_parse = git()
			.arg("-C")
			.arg(&scratch.0)
			.args(["rev-parse", "--verify", "HEAD"])
			.output();
		let head = ran(rev_parse, &format!("git rev-parse HEAD in the clone of {}", self.url))?;
		let commit = String::from_utf8_lossy(&head.stdout).trim().to_owned();
		let url = without_credentials(&self.url);
		let origin = Origin { url, path: self.dir.clone(), commit };
		Ok(Fetched { _clone: scratch, dir, origin })
	}

	/// What to tell the user who installs from this URL: plain `http://`
	/// lets anyone on the network alter the plugin, which runs with the
	/// user's access. `None` for any other URL.
	fn warning(&self) -> Option<String> {
		self.url.starts_with("http://").then(|| {
			stencil_i18n::tr!("cli.plugins_cli.plain_http", url = without_credentials(&self.url))
		})
	}
}

/// `url` without the user part an `https://` or `http://` URL may carry:
/// often an access token, which a record on disk or a message must not
/// keep.
fn without_credentials(url: &str) -> String {
	let Some((scheme, rest)) = url
		.split_once("://")
		.filter(|(scheme, _)| matches!(*scheme, "https" | "http"))
	else {
		return url.to_owned();
	};
	let host = rest.find('/').unwrap_or(rest.len());
	match rest[..host].rfind('@') {
		Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
		None => url.to_owned(),
	}
}

/// The git source `source` names; `None` for a local path. A URL is cloned
/// as written; `github.com/OWNER/REPO/PATH` clones the repository and takes
/// the package from PATH.
fn remote(source: &str) -> Option<Git> {
	if ["https://", "http://", "git@", "ssh://"]
		.iter()
		.any(|scheme| source.starts_with(scheme))
	{
		return Some(Git { url: source.to_owned(), dir: None });
	}
	let path = source.strip_prefix("github.com/")?;
	let (repo, dir) = match path.match_indices('/').nth(1) {
		Some((at, _)) => (&path[..at], path[at + 1..].trim_matches('/')),
		None => (path, ""),
	};
	Some(Git {
		url: format!("https://github.com/{repo}"),
		dir: (!dir.is_empty()).then(|| dir.to_owned()),
	})
}

/// Directory `dir` of the clone at `root`, which may not lead out of it
/// (through `..` or a symbolic link); `url` names the clone in errors.
fn inside(root: &Path, dir: &str, url: &str) -> io::Result<PathBuf> {
	let found = dunce::canonicalize(root.join(dir)).map_err(|e| {
		io::Error::new(
			e.kind(),
			stencil_i18n::tr!(
				"cli.plugins_cli.no_directory_in",
				dir = stencil_i18n::Arg::display(&dir),
				url = stencil_i18n::Arg::display(&url),
			),
		)
	})?;
	if found.is_dir() && found.starts_with(dunce::canonicalize(root)?) {
		Ok(found)
	} else {
		Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			stencil_i18n::tr!(
				"cli.plugins_cli.is_not_a_directory_in",
				dir = stencil_i18n::Arg::display(&dir),
				url = stencil_i18n::Arg::display(&url),
			),
		))
	}
}

/// A shallow clone of `url` in a temporary directory. With `dir`, the clone
/// is partial and sparse: only `dir` and the files at the root are checked
/// out, and only their contents download, so a plugin in a large repository
/// costs little more than itself.
fn clone(url: &str, dir: Option<&str>) -> io::Result<Scratch> {
	let scratch =
		Scratch(std::env::temp_dir().join(format!("tern-plugin-{}-{}", std::process::id(), nanos())));
	let mut clone = git();
	clone.args(["clone", "--depth", "1", "--quiet"]);
	if dir.is_some() {
		clone.args(["--filter=blob:none", "--sparse"]);
	}
	let output = clone.arg("--").arg(url).arg(&scratch.0).output();
	ran(output, &format!("git clone {url}"))?;
	if let Some(dir) = dir {
		let output = git()
			.arg("-C")
			.arg(&scratch.0)
			.args(["sparse-checkout", "set", "--", dir])
			.output();
		ran(output, &format!("git sparse-checkout set {dir} in {url}"))?;
	}
	Ok(scratch)
}

/// A git command that never prompts and opens no console window.
fn git() -> Command {
	let mut git = Command::new("git");
	// Settings › Plugins installs from the windowed `tern.exe` too.
	stencil_os::console::windowless(&mut git)
		.env("GIT_TERMINAL_PROMPT", "0")
		.stdin(Stdio::null());
	git
}

/// The output of a [`git`] run, which `what` names in errors.
///
/// # Errors
/// When git is missing, cannot run or fails.
fn ran(output: io::Result<Output>, what: &str) -> io::Result<Output> {
	let output = output.map_err(|error| {
		if error.kind() == io::ErrorKind::NotFound {
			io::Error::new(
				io::ErrorKind::NotFound,
				stencil_i18n::tr!("cli.plugins_cli.installing_from_git_needs_git").into_owned(),
			)
		} else {
			error
		}
	})?;
	if !output.status.success() {
		let why = String::from_utf8_lossy(&output.stderr);
		return Err(io::Error::other(format!("{what} failed: {}", why.trim())));
	}
	Ok(output)
}

/// Local directory `path` (`~` or `~/…` under the home directory, else
/// relative to the current directory), absolute.
fn local_dir(path: &str) -> io::Result<PathBuf> {
	let dir = match path.strip_prefix('~') {
		Some("") => crate::session::home_dir(),
		Some(rest) if rest.starts_with('/') => {
			crate::session::home_dir().join(rest.trim_start_matches('/'))
		},
		_ => std::env::current_dir()?.join(path),
	};
	let dir = dunce::canonicalize(&dir).map_err(|e| {
		io::Error::new(
			e.kind(),
			stencil_i18n::tr!(
				"cli.plugins_cli.no_directory",
				path = stencil_i18n::Arg::display(&path),
				e = stencil_i18n::Arg::display(&e),
			),
		)
	})?;
	if dir.is_dir() {
		Ok(dir)
	} else {
		Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			stencil_i18n::tr!(
				"cli.plugins_cli.is_not_a_directory",
				path = stencil_i18n::Arg::display(&path),
			),
		))
	}
}

/// The manifest of the package in `dir`, whose entries and styles exist.
fn validate(dir: &Path, release: Option<&str>) -> io::Result<Manifest> {
	let invalid = |why: String| {
		io::Error::new(
			io::ErrorKind::InvalidData,
			stencil_i18n::tr!(
				"cli.plugins_cli.is_not_a_plugin",
				value_1 = stencil_i18n::Arg::display(&(dir.display())),
				why = stencil_i18n::Arg::display(&why),
			),
		)
	};
	let manifest = manifest::package(dir).map_err(invalid)?.manifest;
	manifest.check_version(release).map_err(io::Error::other)?;
	Ok(manifest)
}

/// Fails for an id that could name something outside the plugins
/// directory.
fn named(id: &str) -> io::Result<()> {
	if id.is_empty() || id.starts_with('.') || id.contains(['/', '\\']) {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			stencil_i18n::tr!("cli.plugins_cli.no_plugin_id", id = stencil_i18n::Arg::display(&id),),
		));
	}
	Ok(())
}

/// No plugin `id` in `plugins`.
fn not_found(id: &str, plugins: &Path) -> io::Error {
	io::Error::new(
		io::ErrorKind::NotFound,
		stencil_i18n::tr!(
			"cli.plugins_cli.no_plugin_in",
			id = stencil_i18n::Arg::display(&id),
			value_2 = stencil_i18n::Arg::display(&(plugins.display())),
		),
	)
}

/// Copies directory `from` to new directory `to`, following symbolic
/// links and leaving out `.git` and [`ORIGIN`] (which only the install
/// that fetched a copy may write).
fn copy(from: &Path, to: &Path) -> io::Result<()> {
	fs::create_dir(to)?;
	for entry in fs::read_dir(from)? {
		let entry = entry?;
		if entry.file_name() == ".git" || entry.file_name() == ORIGIN {
			continue;
		}
		let source = entry.path();
		let target = to.join(entry.file_name());
		if fs::metadata(&source)?.is_dir() {
			copy(&source, &target)?;
		} else {
			fs::copy(&source, &target)?;
		}
	}
	Ok(())
}

/// Puts directory `new` at `dest`, moving what was there aside first and
/// back if the move fails.
fn replace(new: &Path, dest: &Path) -> io::Result<()> {
	if fs::symlink_metadata(dest).is_err() {
		return fs::rename(new, dest);
	}
	let parent = dest.parent().unwrap_or(dest);
	let name = dest
		.file_name()
		.and_then(|n| n.to_str())
		.unwrap_or("plugin");
	let old = sibling(parent, name, "old");
	fs::rename(dest, &old)?;
	if let Err(error) = fs::rename(new, dest) {
		let _ = fs::rename(&old, dest);
		return Err(error);
	}
	remove_any(&old)
}

/// Removes `path`: a file or symbolic link itself, a directory with all
/// it holds.
fn remove_any(path: &Path) -> io::Result<()> {
	if fs::symlink_metadata(path)?.is_dir() {
		fs::remove_dir_all(path)
	} else {
		fs::remove_file(path)
	}
}

/// Accepts a failure that only says the path was not there.
fn absent(error: io::Error) -> io::Result<()> {
	if error.kind() == io::ErrorKind::NotFound {
		Ok(())
	} else {
		Err(error)
	}
}

/// A dot-named path beside `name` in `dir` for `what` (the loader skips
/// dot names), unique to this process.
fn sibling(dir: &Path, name: &str, what: &str) -> PathBuf {
	dir.join(format!(".{name}.{what}-{}-{}", std::process::id(), nanos()))
}

/// The clock's nanoseconds, to tell this process's scratch paths apart.
fn nanos() -> u128 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or_default(|d| d.as_nanos())
}

/// A scratch directory, removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn git_sources_are_urls_and_github_paths() {
		let git = |url: &str, dir: Option<&str>| {
			Some(Git { url: url.to_owned(), dir: dir.map(str::to_owned) })
		};
		for url in ["https://example.com/p.git", "http://h/p", "git@github.com:o/p.git", "ssh://h/p"]
		{
			assert_eq!(remote(url), git(url, None));
		}
		assert_eq!(remote("github.com/o/p"), git("https://github.com/o/p", None));
		assert_eq!(remote("github.com/o/p/"), git("https://github.com/o/p", None));
		assert_eq!(
			remote("github.com/o/p/plugins/examples/x/"),
			git("https://github.com/o/p", Some("plugins/examples/x"))
		);
		assert_eq!(remote("plugins/github.com/o"), None);
		assert_eq!(remote("./hello"), None);
	}

	#[test]
	fn recorded_urls_keep_no_credentials() {
		assert_eq!(without_credentials("https://tok:x@github.com/o/p"), "https://github.com/o/p");
		assert_eq!(without_credentials("http://tok@box.lan/o/p"), "http://box.lan/o/p");
		for url in ["https://github.com/o/p@v", "git@github.com:o/p.git", "ssh://git@h/p"] {
			assert_eq!(without_credentials(url), url);
		}
	}

	/// Only a clone over plain `http://` warns, naming the URL without the
	/// token it may carry.
	#[test]
	fn only_plain_http_sources_warn() {
		let warning = |url: &str| remote(url).and_then(|git| git.warning());
		let warned = warning("http://tok@box.lan/x.git").expect("a warning");
		assert!(warned.starts_with("http://box.lan/x.git "), "{warned}");
		for url in ["https://example.com/x.git", "git@github.com:o/p.git", "github.com/o/p"] {
			assert_eq!(warning(url), None, "{url}");
		}
	}

	/// Writes a package with id `id` in `dir`.
	fn write_package(dir: &Path, id: &str) {
		fs::create_dir_all(dir).unwrap();
		fs::write(
			dir.join("plugin.toml"),
			format!(
				"schema = 1\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1\"\nhost = \"host.luau\"\n"
			),
		)
		.unwrap();
		fs::write(dir.join("host.luau"), "").unwrap();
	}

	/// Runs git in `dir`; its output, trimmed.
	fn run_git(dir: &Path, args: &[&str]) -> String {
		let output = Command::new("git")
			.current_dir(dir)
			.args(args)
			.output()
			.unwrap();
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		String::from_utf8(output.stdout).unwrap().trim().to_owned()
	}

	/// The ids `plugins` loads, with no problem in it.
	fn loaded(plugins: &Path) -> Vec<String> {
		let installed = manifest::load(plugins);
		assert!(installed.problems.is_empty(), "{:?}", installed.problems);
		installed
			.packages
			.iter()
			.map(|p| p.id().to_owned())
			.collect()
	}

	#[test]
	fn a_git_install_records_the_commit_it_installed() {
		let tmp = tempfile::tempdir().unwrap();
		let repo = tmp.path().join("repo");
		write_package(&repo.join("plugins/x"), "x");
		fs::create_dir_all(repo.join("other")).unwrap();
		fs::write(repo.join("other/large"), "").unwrap();
		run_git(&repo, &["init", "--quiet"]);
		run_git(&repo, &["config", "user.name", "Test"]);
		run_git(&repo, &["config", "user.email", "test@example.invalid"]);
		run_git(&repo, &["config", "commit.gpgsign", "false"]);
		run_git(&repo, &["add", "."]);
		run_git(&repo, &["commit", "--quiet", "-m", "x"]);
		let head = run_git(&repo, &["rev-parse", "HEAD"]);
		let url = repo.display().to_string();

		let fetched = Git { url: url.clone(), dir: Some("plugins/x".into()) }
			.fetch()
			.unwrap();
		// Only the package's directory is checked out.
		assert!(!fetched._clone.0.join("other").exists());
		let plugins = tmp.path().join("plugins");
		let added = put(&plugins, &fetched.dir, Some(&fetched.origin), false, None).unwrap();

		assert_eq!(added.commit.as_deref(), Some(head.as_str()));
		let record = fs::read_to_string(added.dir.join(ORIGIN)).unwrap();
		assert_eq!(serde_json::from_str::<Origin>(&record).unwrap(), Origin {
			url,
			path: Some("plugins/x".into()),
			commit: head
		});
		assert_eq!(loaded(&plugins), ["x"]);
	}

	#[test]
	fn a_rejected_minimum_tern_version_keeps_the_installed_copy() {
		let tmp = tempfile::tempdir().unwrap();
		let source = tmp.path().join("source");
		let plugins = tmp.path().join("plugins");
		write_package(&source, "x");
		let old = put(&plugins, &source, None, false, Some("1.0.4")).unwrap();
		let manifest = fs::read_to_string(source.join("plugin.toml")).unwrap();
		fs::write(source.join("plugin.toml"), format!("{manifest}min_tern_version = '1.0.5'\n"))
			.unwrap();
		fs::write(source.join("host.luau"), "error('replaced')").unwrap();

		let error = put(&plugins, &source, None, true, Some("1.0.4")).unwrap_err();
		assert!(error.to_string().contains("1.0.5"), "{error}");
		assert_eq!(fs::read_to_string(old.dir.join("plugin.toml")).unwrap(), manifest);
		assert_eq!(fs::read_to_string(old.dir.join("host.luau")).unwrap(), "");
	}

	#[test]
	fn a_directory_install_records_no_origin() {
		let tmp = tempfile::tempdir().unwrap();
		let source = tmp.path().join("source");
		write_package(&source, "x");
		// A copy of a git install carries the record it no longer matches.
		fs::write(source.join(ORIGIN), r#"{"url": "u", "commit": "c"}"#).unwrap();
		let plugins = tmp.path().join("plugins");

		let added = put(&plugins, &source, None, false, None).unwrap();

		assert_eq!(added.commit, None);
		assert!(!added.dir.join(ORIGIN).exists());
		assert_eq!(loaded(&plugins), ["x"]);
	}

	#[test]
	fn a_package_directory_stays_inside_its_clone() {
		let tmp = tempfile::tempdir().unwrap();
		let root = tmp.path().join("clone");
		fs::create_dir_all(root.join("plugins/x")).unwrap();
		fs::create_dir_all(tmp.path().join("outside")).unwrap();
		fs::write(root.join("file"), "").unwrap();
		assert_eq!(
			inside(&root, "plugins/x", "u").unwrap(),
			dunce::canonicalize(root.join("plugins/x")).unwrap()
		);
		for dir in ["missing", "file", "../outside"] {
			assert!(inside(&root, dir, "u").is_err(), "{dir}");
		}
		#[cfg(unix)]
		{
			std::os::unix::fs::symlink(tmp.path().join("outside"), root.join("link")).unwrap();
			assert!(inside(&root, "link", "u").is_err());
		}
	}
}
