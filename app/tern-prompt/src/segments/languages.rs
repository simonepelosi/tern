//! Language and version-manager segments: the versions pyenv, rbenv, nodenv &
//! co., nvm, nodeenv, rvm, chruby, fvm, perlbrew, stack and asdf select for the
//! current directory, the java/.NET/php/swift/laravel versions, and the
//! `package.json` package.
//!
//! Ported from zsh's p10k emulation
//! (`lib/term/shell/zsh/native-prompt-segments`, the `*env`, `nvm`, `asdf`,
//! … functions) and p10k's own `prompt_*` functions for the elements the
//! emulation never drew (`java_version`, `dotnet_version`, `php_version`,
//! `laravel_version`, `package`, `chruby`, `swift_version`): same states,
//! default colors, icons and content. Version files are read through
//! [`Cx::read`] (cached by mtime and watched, so `pyenv local` in another
//! terminal updates the bar); programs only run through the [`Cx`] caches, so
//! nothing forks again until the program or a file it depends on changes.
//! Options take the values p10k's wizard writes for its presets: `*
//! _PROJECT_ONLY` on for java/.NET/php/perlbrew, brief java versions, and the
//! version managers hide the global version (`PROMPT_ALWAYS_SHOW` off) but show
//! `system` (`SHOW_SYSTEM` on).

use std::{
	collections::{BTreeMap, BTreeSet},
	fs,
	path::{Path, PathBuf},
	sync::Arc,
};

use stencil_term::prompt_bar::model::Generic;

use super::core::deps;
use crate::{Cx, Family, Out, Segment, Watch};

/// Every segment of this family, in the designer's order.
pub fn all() -> Vec<&'static dyn Segment> {
	vec![
		&Asdf,
		&PYENV,
		&GOENV,
		&NODENV,
		&Nvm,
		&Nodeenv,
		&BunVersion,
		&JavaVersion,
		&DotnetVersion,
		&PhpVersion,
		&LaravelVersion,
		&Package,
		&RBENV,
		&Rvm,
		&Chruby,
		&Fvm,
		&LUAENV,
		&JENV,
		&PLENV,
		&Perlbrew,
		&PHPENV,
		&SCALAENV,
		&HaskellStack,
		&SwiftVersion,
	]
}

/// p10k's default foreground on dark color schemes (zsh's `_npp_color1`).
const COLOR1: &str = "0";

/// One generic segment in p10k's default state.
fn one(bg: &str, fg: &str, icon: &str, content: impl Into<String>) -> Out {
	Out::Segments(vec![generic("", bg, fg, icon, content)])
}

/// A generic segment.
fn generic(state: &str, bg: &str, fg: &str, icon: &str, content: impl Into<String>) -> Generic {
	Generic {
		state:   state.to_owned(),
		bg:      bg.to_owned(),
		fg:      fg.to_owned(),
		icon:    icon.to_owned(),
		content: content.into(),
		tone:    String::new(),
	}
}

/// A shell variable, when set and not empty.
fn var<'a>(cx: &'a Cx<'_>, name: &str) -> Option<&'a str> {
	cx.env(name).filter(|v| !v.is_empty())
}

/// `~/rel`, or None without a home directory.
fn in_home(cx: &Cx<'_>, rel: &str) -> Option<PathBuf> {
	cx.home().map(|home| home.join(rel))
}

/// `path` with symlinks resolved, or as it is when it cannot be (zsh's `:A` for
/// missing paths).
fn real(path: &Path) -> PathBuf {
	fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The pane's directory with symlinks resolved (zsh's `$_npp_cwd_a`).
fn real_cwd(cx: &Cx<'_>) -> PathBuf {
	real(cx.cwd())
}

/// Which kind of directory entry an upglob pattern matches (zsh glob
/// qualifiers).
#[derive(Clone, Copy)]
enum Kind {
	/// `-.`: a regular file, through symlinks.
	File,
	/// `@`: a symlink.
	Link,
	/// No qualifier: anything.
	Any,
}

impl Kind {
	/// Whether `path` is an entry of this kind.
	fn holds(self, path: &Path) -> bool {
		match self {
			Self::File => fs::metadata(path).is_ok_and(|m| m.is_file()),
			Self::Link => fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()),
			Self::Any => fs::symlink_metadata(path).is_ok(),
		}
	}
}

/// A p10k upglob pattern: literal names, and `*.ext` alternatives (never
/// matching dot files, like zsh's globs).
struct Glob {
	/// Literal entry names.
	names: &'static [&'static str],
	/// Extensions `*.ext` matches.
	exts:  &'static [&'static str],
	/// The kind of entry that matches.
	kind:  Kind,
}

impl Glob {
	/// Whether `dir` holds a match.
	fn matches_in(&self, dir: &Path) -> bool {
		if self
			.names
			.iter()
			.any(|name| self.kind.holds(&dir.join(name)))
		{
			return true;
		}
		if self.exts.is_empty() {
			return false;
		}
		let Ok(entries) = fs::read_dir(dir) else {
			return false;
		};
		entries.flatten().any(|entry| {
			let name = entry.file_name();
			let Some(name) = name.to_str() else {
				return false;
			};
			!name.starts_with('.')
				&& name
					.rsplit_once('.')
					.is_some_and(|(_, ext)| self.exts.contains(&ext))
				&& self.kind.holds(&entry.path())
		})
	}

	/// The nearest directory from the pane's up holding a match (p10k's
	/// `_p9k_upglob`).
	fn find(&self, cx: &Cx<'_>) -> Option<PathBuf> {
		cx.parents()
			.iter()
			.find(|dir| self.matches_in(dir))
			.cloned()
	}
}

/// The nearest directory from the pane's up where `name` is an entry of `kind`.
fn upfind(cx: &Cx<'_>, name: &str, kind: Kind) -> Option<PathBuf> {
	cx.parents()
		.iter()
		.find(|dir| kind.holds(&dir.join(name)))
		.cloned()
}

/// zsh's default word separators (`$IFS` without the newline, which ends a line
/// first).
const IFS: [char; 3] = [' ', '\t', '\0'];

/// The first word of `text`'s first line, one trailing CR dropped (p10k's
/// `_p9k_read_word`).
fn first_word(text: &str) -> Option<String> {
	let line = text.split('\n').next()?;
	let word = line.split(IFS).find(|w| !w.is_empty())?;
	let word = word.strip_suffix('\r').unwrap_or(word);
	(!word.is_empty()).then(|| word.to_owned())
}

/// A pyenv-style version file: the first word of each line that isn't a
/// comment, `prefix` dropped, joined by `:`
/// (p10k's `_p9k_read_pyenv_like_version_file`; only its first 1024 characters
/// count).
fn pyenv_like(text: &str, prefix: &str) -> Option<String> {
	let head = text
		.char_indices()
		.nth(1024)
		.map_or(text, |(at, _)| &text[..at]);
	let versions: Vec<&str> = head
		.split('\n')
		.filter_map(|line| {
			line
				.trim_end_matches('\r')
				.split(IFS)
				.find(|w| !w.is_empty())
		})
		.filter(|word| !word.starts_with('#'))
		.map(|word| word.strip_prefix(prefix).unwrap_or(word))
		.filter(|word| !word.is_empty())
		.collect();
	(!versions.is_empty()).then(|| versions.join(":"))
}

/// The p10k icon table's names (without `_ICON`): an asdf plugin whose
/// upper-cased name is one of them is drawn with that icon, any other with its
/// name.
const ICON_NAMES: &[&str] = &[
	"ANDROID",
	"APPLE",
	"ARCH",
	"AWS",
	"AWS_EB",
	"AZURE",
	"BACKGROUND_JOBS",
	"BATTERY",
	"CARRIAGE_RETURN",
	"CHEZMOI",
	"DATE",
	"DIRENV",
	"DISK",
	"DOTNET",
	"DOTNET_CORE",
	"DROPBOX",
	"ELIXIR",
	"ERLANG",
	"ETC",
	"EXECUTION_TIME",
	"FAIL",
	"FLUTTER",
	"FOLDER",
	"FREEBSD",
	"GCLOUD",
	"GO",
	"GOLANG",
	"HASKELL",
	"HISTORY",
	"HOME",
	"HOME_SUB",
	"JAVA",
	"JULIA",
	"KUBERNETES",
	"LARAVEL",
	"LF",
	"LINUX",
	"LOAD",
	"LOCK",
	"LUA",
	"MIDNIGHT_COMMANDER",
	"NETWORK",
	"NIX_SHELL",
	"NNN",
	"NODE",
	"NODEJS",
	"NORDVPN",
	"OK",
	"PACKAGE",
	"PERL",
	"PHP",
	"POSTGRES",
	"PROXY",
	"PUBLIC_IP",
	"PYTHON",
	"RAM",
	"RANGER",
	"ROOT",
	"RUBY",
	"RUST",
	"SCALA",
	"SERVER",
	"SSH",
	"SUDO",
	"SUNOS",
	"SWAP",
	"SWIFT",
	"SYMFONY",
	"TASKWARRIOR",
	"TERRAFORM",
	"TEST",
	"TIME",
	"TIMEWARRIOR",
	"TODO",
	"TOOLBOX",
	"VIM",
	"VPN",
	"WIFI",
	"WINDOWS",
	"XPLR",
	"YAZI",
];

// ---------------------------------------------------------------------------------------------------------------
// rbenv-like version managers
// ---------------------------------------------------------------------------------------------------------------

/// A version manager that selects a version like rbenv: `<TOOL>_VERSION`, else
/// a version file found from `<TOOL>_DIR` or the directory up, else the global
/// `<TOOL>_ROOT/version` (p10k's `prompt_rbenv` and siblings). Shown when
/// installed and the selected version differs from the global one.
pub struct EnvManager {
	/// The element (and command) name.
	name:        &'static str,
	/// The designer's title.
	title_key:   &'static str,
	/// The designer's one-line description.
	about_key:   &'static str,
	/// The local version file.
	file:        &'static str,
	/// The prefix pyenv-style files and variables may put before versions
	/// (`python-`); empty for one-word files.
	prefix:      &'static str,
	/// `<TOOL>_VERSION`, `<TOOL>_DIR`, `<TOOL>_ROOT`.
	version_var: &'static str,
	/// See `version_var`.
	dir_var:     &'static str,
	/// See `version_var`.
	root_var:    &'static str,
	/// The root without `<TOOL>_ROOT`, under the home directory.
	root:        &'static str,
	/// p10k's default background, foreground and icon.
	bg:          &'static str,
	/// See `bg`.
	fg:          &'static str,
	/// See `bg`.
	icon:        &'static str,
	/// The designer's sample version.
	sample:      &'static str,
	/// The variables it reads.
	env:         &'static [&'static str],
	/// The files it reads: the local version file up the tree and the default
	/// global one.
	files:       &'static [&'static str],
}

/// Declares an rbenv-like version manager.
macro_rules! env_manager {
	(
		$static:ident,
		$name:literal,
		$upper:literal,
		$title:literal,
		$about:literal,
		$file:literal,
		$prefix:literal,
		$bg:expr,
		$fg:expr,
		$icon:literal,
		$sample:literal
	) => {
		#[doc = concat!("Version manager for `", $name, "`.")]
		pub static $static: EnvManager = EnvManager {
			name:        $name,
			title_key:   $title,
			about_key:   $about,
			file:        $file,
			prefix:      $prefix,
			version_var: concat!($upper, "_VERSION"),
			dir_var:     concat!($upper, "_DIR"),
			root_var:    concat!($upper, "_ROOT"),
			root:        concat!(".", $name),
			bg:          $bg,
			fg:          $fg,
			icon:        $icon,
			sample:      $sample,
			env:         &[
				concat!($upper, "_VERSION"),
				concat!($upper, "_DIR"),
				concat!($upper, "_ROOT"),
			],
			files:       &[$file, concat!("~/.", $name, "/version")],
		};
	};
}

env_manager!(
	PYENV,
	"pyenv",
	"PYENV",
	"languages.python_pyenv",
	"languages.the_python_version_pyenv_selects_here_hidden_when_it_is_the_",
	".python-version",
	"python-",
	"blue",
	COLOR1,
	"PYTHON_ICON",
	"3.12.4"
);
env_manager!(
	GOENV,
	"goenv",
	"GOENV",
	"languages.go_goenv",
	"languages.the_go_version_goenv_selects_here_hidden_when_it_is_the_glob",
	".go-version",
	"go-",
	"blue",
	COLOR1,
	"GO_ICON",
	"1.22.5"
);
env_manager!(
	NODENV,
	"nodenv",
	"NODENV",
	"languages.node_js_nodenv",
	"languages.the_node_js_version_nodenv_selects_here_hidden_when_it_is_th",
	".node-version",
	"",
	"black",
	"green",
	"NODE_ICON",
	"20.15.1"
);
env_manager!(
	RBENV,
	"rbenv",
	"RBENV",
	"languages.ruby_rbenv",
	"languages.the_ruby_version_rbenv_selects_here_hidden_when_it_is_the_gl",
	".ruby-version",
	"",
	"red",
	COLOR1,
	"RUBY_ICON",
	"3.3.4"
);
env_manager!(
	LUAENV,
	"luaenv",
	"LUAENV",
	"languages.lua_luaenv",
	"languages.the_lua_version_luaenv_selects_here_hidden_when_it_is_the_gl",
	".lua-version",
	"",
	"blue",
	COLOR1,
	"LUA_ICON",
	"5.4.6"
);
env_manager!(
	JENV,
	"jenv",
	"JENV",
	"languages.java_jenv",
	"languages.the_java_version_jenv_selects_here_hidden_when_it_is_the_glo",
	".java-version",
	"",
	"white",
	"red",
	"JAVA_ICON",
	"21"
);
env_manager!(
	PLENV,
	"plenv",
	"PLENV",
	"languages.perl_plenv",
	"languages.the_perl_version_plenv_selects_here_hidden_when_it_is_the_gl",
	".perl-version",
	"",
	"blue",
	COLOR1,
	"PERL_ICON",
	"5.40.0"
);
env_manager!(
	PHPENV,
	"phpenv",
	"PHPENV",
	"languages.php_phpenv",
	"languages.the_php_version_phpenv_selects_here_hidden_when_it_is_the_gl",
	".php-version",
	"",
	"magenta",
	COLOR1,
	"PHP_ICON",
	"8.3.9"
);
env_manager!(
	SCALAENV,
	"scalaenv",
	"SCALAENV",
	"languages.scala_scalaenv",
	"languages.the_scala_version_scalaenv_selects_here_hidden_when_it_is_th",
	".scala-version",
	"",
	"red",
	COLOR1,
	"SCALA_ICON",
	"scala-3.4.2"
);

impl EnvManager {
	/// A version file's version (pyenv-style when the tool has a prefix).
	fn read_version(&self, cx: &Cx<'_>, path: &Path) -> Option<String> {
		let text = cx.read(path)?;
		if self.prefix.is_empty() {
			first_word(&text)
		} else {
			pyenv_like(&text, self.prefix)
		}
	}

	/// The global version (`<TOOL>_ROOT/version`), `system` without one.
	fn global(&self, cx: &Cx<'_>) -> String {
		let root = var(cx, self.root_var)
			.map(PathBuf::from)
			.or_else(|| in_home(cx, self.root));
		root
			.and_then(|root| self.read_version(cx, &root.join("version")))
			.unwrap_or_else(|| "system".to_owned())
	}

	/// The version a local file selects: from `<TOOL>_DIR` up when it names
	/// another directory, else from the pane's directory up.
	fn local(&self, cx: &Cx<'_>) -> Option<String> {
		if let Some(d) = var(cx, self.dir_var).filter(|d| *d != ".") {
			let cwd = real_cwd(cx);
			let start = real(&cwd.join(d));
			if start != cwd {
				let found = start
					.ancestors()
					.find_map(|dir| self.read_version(cx, &dir.join(self.file)));
				if found.is_some() {
					return found;
				}
			}
		}
		let dir = upfind(cx, self.file, Kind::File)?;
		self.read_version(cx, &dir.join(self.file))
	}

	/// nodenv's name for a version as it names installs (p10k's
	/// `_p9k_nodeenv_version_transform`); None when it isn't installed.
	fn node_transform(cx: &Cx<'_>, v: String) -> Option<String> {
		if v.is_empty() || v == "system" {
			return Some(v);
		}
		let root = var(cx, "NODENV_ROOT")
			.map(PathBuf::from)
			.or_else(|| in_home(cx, ".nodenv"))?;
		let versions = root.join("versions");
		let candidates = [
			Some(v.clone()),
			Some(v.replacen('v', "", 1)),
			v.strip_prefix("node-").map(str::to_owned),
			v.strip_prefix("node-v").map(str::to_owned),
		];
		candidates
			.into_iter()
			.flatten()
			.find(|name| versions.join(name).is_dir())
	}

	/// The selected version to show, None when p10k hides it.
	fn version(&self, cx: &Cx<'_>) -> Option<String> {
		let shell = var(cx, self.version_var).map(|v| {
			v.split(':')
				.map(|part| part.strip_prefix(self.prefix).unwrap_or(part))
				.filter(|part| !part.is_empty())
				.collect::<Vec<_>>()
				.join(":")
		});
		let v = if let Some(v) = shell.filter(|v| !v.is_empty()) {
			v
		} else {
			let v = self.local(cx)?;
			if self.name == "nodenv" {
				Self::node_transform(cx, v)?
			} else {
				v
			}
		};
		let global = self.global(cx);
		let global = if self.name == "nodenv" {
			Self::node_transform(cx, global)
		} else {
			Some(global)
		};
		(global.as_deref() != Some(v.as_str())).then_some(v)
	}
}

impl Segment for EnvManager {
	fn name(&self) -> &'static str {
		self.name
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!(self.title_key)
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!(self.about_key)
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch { cwd: true, env: self.env, files: self.files, ..Watch::default() }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which(self.name).is_none() {
			return Out::Hidden;
		}
		match self.version(cx) {
			Some(v) => one(self.bg, self.fg, self.icon, v),
			None => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one(self.bg, self.fg, self.icon, self.sample)
	}
}

// ---------------------------------------------------------------------------------------------------------------
// Node.js: nvm, nodeenv
// ---------------------------------------------------------------------------------------------------------------

/// The Node.js nvm put on PATH, when it isn't nvm's default.
pub struct Nvm;

impl Nvm {
	/// nvm's version name for the `node` on PATH (p10k's `_p9k_nvm_ls_current`):
	/// `v20.1.0`, `iojs-v3.3.1` or `system`.
	fn current(cx: &Cx<'_>, nvm_dir: &Path) -> Option<String> {
		let node = real(&cx.which("node")?);
		let nvm_dir = real(nvm_dir);
		if node.starts_with(nvm_dir.join("versions/io.js")) {
			let v = cx.run("iojs", &["--version"])?;
			Some(format!("iojs-v{}", v.strip_prefix('v').unwrap_or(&v)))
		} else if node.starts_with(&nvm_dir) {
			let v = cx.run("node", &["--version"])?;
			Some(format!("v{}", v.strip_prefix('v').unwrap_or(&v)))
		} else {
			Some("system".to_owned())
		}
	}

	/// nvm's default version (p10k's `_p9k_nvm_ls_default`, `nvm_version
	/// default` without forking): the `default` alias followed through its
	/// chain and resolved against the installs.
	fn default(cx: &Cx<'_>, nvm_dir: &Path) -> Option<String> {
		let mut v = "default".to_owned();
		let mut seen = vec![v.clone()];
		while let Some(text) = cx.read(&nvm_dir.join("alias").join(&v)) {
			let target = text.split('\n').next().unwrap_or("");
			let target = target.strip_suffix('\r').unwrap_or(target);
			if target.is_empty() {
				break;
			}
			if seen.iter().any(|s| s == target) {
				return None;
			}
			seen.push(target.to_owned());
			target.clone_into(&mut v);
		}
		match v.as_str() {
			"default" | "N/A" => return None,
			"system" | "v" => return Some("system".to_owned()),
			_ => {},
		}
		if let Some(rest) = v
			.strip_prefix("iojs-")
			.filter(|r| r.starts_with(|c: char| c.is_ascii_digit()))
		{
			v = format!("iojs-v{rest}");
		} else if v.starts_with(|c: char| c.is_ascii_digit()) {
			v = format!("v{v}");
		}
		if v.starts_with('v') && v[1..].matches('.').count() >= 2 {
			let node = |dir: PathBuf| stencil_os::path::executable(&dir.join(&v).join("bin/node"));
			if node(nvm_dir.join("versions/node")) || node(nvm_dir.to_path_buf()) {
				return Some(v);
			}
			if node(nvm_dir.join("versions/io.js")) {
				return Some(format!("iojs-{v}"));
			}
			return None;
		}
		let node_dirs = || vec![nvm_dir.join("versions/node"), nvm_dir.to_path_buf()];
		let (dirs, matches): (Vec<PathBuf>, NameFilter) = match v.as_str() {
			"node" | "node-" | "stable" => {
				(node_dirs(), Box::new(|name: &str| nvm_release(name, true)))
			},
			"unstable" => (node_dirs(), Box::new(|name: &str| nvm_release(name, false))),
			iojs if iojs.starts_with("iojs") => {
				let rest = iojs.strip_prefix("iojs").unwrap_or(iojs);
				let rest = rest.strip_prefix('-').unwrap_or(rest);
				let prefix = format!("v{}", rest.strip_prefix('v').unwrap_or(rest));
				(
					vec![nvm_dir.join("versions/io.js")],
					Box::new(move |name: &str| name.starts_with(&prefix)),
				)
			},
			other => {
				let prefix = format!("v{}", other.strip_prefix('v').unwrap_or(other));
				let mut dirs = node_dirs();
				dirs.push(nvm_dir.join("versions/io.js"));
				(dirs, Box::new(move |name: &str| name.starts_with(&prefix)))
			},
		};
		let mut best: Option<(String, String)> = None;
		for dir in &dirs {
			let Ok(entries) = fs::read_dir(dir) else {
				continue;
			};
			let iojs = dir.ends_with("io.js");
			for entry in entries.flatten() {
				let name = entry.file_name();
				let Some(name) = name.to_str() else {
					continue;
				};
				if !matches(name) || !entry.path().is_dir() {
					continue;
				}
				let Some(key) = nvm_sort_key(name) else {
					continue;
				};
				if best.as_ref().is_none_or(|(max, _)| key > *max) {
					let shown = if iojs {
						format!("iojs-{name}")
					} else {
						name.to_owned()
					};
					best = Some((key, shown));
				}
			}
		}
		best.map(|(_, shown)| shown)
	}
}

/// Which install directory names an nvm alias matches.
type NameFilter = Box<dyn Fn(&str) -> bool>;

/// Whether an install directory name is a stable (`v1+`, or `v0.<even>`) or,
/// with `stable` false, an unstable (`v0.<odd>`) node release, as nvm's
/// `node`/`stable` and `unstable` aliases pick them.
fn nvm_release(name: &str, stable: bool) -> bool {
	if stable && name.starts_with('v') && name[1..].starts_with(|c: char| ('1'..='9').contains(&c)) {
		return true;
	}
	// `v0.*[02468].*`: some digit before a later dot decides.
	let Some(rest) = name.strip_prefix("v0.") else {
		return false;
	};
	let digits: &[char] = if stable {
		&['0', '2', '4', '6', '8']
	} else {
		&['1', '3', '5', '7', '9']
	};
	rest
		.char_indices()
		.any(|(i, c)| digits.contains(&c) && rest[i + 1..].starts_with('.'))
}

/// The comparable form of `vMAJOR.MINOR.PATCH`: each part left-padded with
/// zeros to 6 characters.
fn nvm_sort_key(name: &str) -> Option<String> {
	let rest = name.strip_prefix('v')?;
	let (major, rest) = rest.split_once('.')?;
	let (minor, patch) = rest
		.rsplit_once('.')
		.map_or((rest, None), |(a, b)| (a, Some(b)));
	let patch = patch?;
	Some(format!("{major:0>6}{minor:0>6}{patch:0>6}"))
}

impl Segment for Nvm {
	fn name(&self) -> &'static str {
		"nvm"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.node_js_nvm")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_node_js_version_nvm_put_on_path_hidden_when_it_is_nvm_s_")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch { env: &["NVM_DIR"], ..Watch::default() }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		// nvm is a shell function: installed when NVM_DIR holds it.
		let Some(nvm_dir) = var(cx, "NVM_DIR").map(PathBuf::from) else {
			return Out::Hidden;
		};
		if !nvm_dir.join("nvm.sh").is_file() {
			return Out::Hidden;
		}
		let Some(current) = Self::current(cx, &nvm_dir) else {
			return Out::Hidden;
		};
		if Self::default(cx, &nvm_dir).as_deref() == Some(current.as_str()) {
			return Out::Hidden;
		}
		let v = current.strip_prefix('v').unwrap_or(&current);
		one("magenta", "black", "NODE_ICON", v)
	}

	fn sample(&self) -> Out {
		one("magenta", "black", "NODE_ICON", stencil_i18n::tr!("languages_preview.22_4_1"))
	}
}

/// The active nodeenv environment, with its node version.
pub struct Nodeenv;

impl Segment for Nodeenv {
	fn name(&self) -> &'static str {
		"nodeenv"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.node_js_environment_nodeenv")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_active_nodeenv_environment_and_its_node_js_version_hidde")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch { env: &["NODE_VIRTUAL_ENV"], ..Watch::default() }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		let Some(env) = var(cx, "NODE_VIRTUAL_ENV") else {
			return Out::Hidden;
		};
		let name = Path::new(env)
			.file_name()
			.map_or_else(|| env.into(), |n| n.to_string_lossy());
		let msg = match cx.run("node", &["--version"]) {
			Some(v) => format!("{v} [{name}]"),
			None => format!("[{name}]"),
		};
		one("black", "green", "NODE_ICON", msg)
	}

	fn sample(&self) -> Out {
		one("black", "green", "NODE_ICON", stencil_i18n::tr!("languages_preview.v20_15_1_env"))
	}
}

// ---------------------------------------------------------------------------------------------------------------
// Project versions: Bun, java, .NET, php, laravel, swift, package.json
// ---------------------------------------------------------------------------------------------------------------

/// Don't pick a parent's lock over the package.json of a nearer project.
fn bun_lock(cx: &Cx<'_>) -> Option<PathBuf> {
	for dir in cx.parents() {
		for name in ["bun.lock", "bun.lockb"] {
			let lock = dir.join(name);
			if lock.is_file() {
				return Some(lock);
			}
		}
		if dir.join("package.json").is_file() {
			break;
		}
	}
	None
}

/// The Bun version in a project with a text or binary Bun lockfile.
pub struct BunVersion;

impl Segment for BunVersion {
	fn name(&self) -> &'static str {
		"bun_version"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.bun_version")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_version_of_bun_in_projects_with_a_bun_lock_or_bun_lockb")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch {
			cwd: true,
			files: &[
				"package.json",
				"bun.lock",
				"bun.lockb",
				".bun-version",
				".tool-versions",
				".mise.toml",
			],
			..Watch::default()
		}
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		let Some(lock) = bun_lock(cx) else {
			return Out::Hidden;
		};
		let deps = deps(cx, &lock, &["package.json", ".bun-version"]);
		let deps: Vec<&Path> = deps.iter().map(PathBuf::as_path).collect();
		match cx.run_keyed("bun", &["--version"], &deps) {
			Some(v) if v.starts_with(|c: char| c.is_ascii_digit()) => {
				one("223", "black", "BUN_ICON", v)
			},
			_ => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one("223", "black", "BUN_ICON", stencil_i18n::tr!("languages_preview.1_2_3"))
	}
}

/// Files that make a java project (p10k's `JAVA_VERSION_PROJECT_ONLY` pattern).
const JAVA_PROJECT: Glob = Glob {
	names: &["pom.xml", "build.gradle.kts", "build.sbt", "deps.edn", "project.clj", "build.boot"],
	exts:  &["java", "class", "jar", "gradle", "clj", "cljc"],
	kind:  Kind::File,
};

/// The java version, in java projects.
pub struct JavaVersion;

impl Segment for JavaVersion {
	fn name(&self) -> &'static str {
		"java_version"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.java_version")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_version_of_the_java_on_path_shown_in_java_gradle_sbt_and")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch {
			cwd: true,
			env: &["JAVA_HOME"],
			files: JAVA_PROJECT.names,
			// `*.java` and friends appear without a watchable name.
			prompt: true,
			..Watch::default()
		}
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("java").is_none() || JAVA_PROJECT.find(cx).is_none() {
			return Out::Hidden;
		}
		// The release file changes with the JDK JAVA_HOME names even when `java`
		// is a stable launcher.
		let release = var(cx, "JAVA_HOME").map(|home| Path::new(home).join("release"));
		let deps: Vec<&Path> = release.as_deref().into_iter().collect();
		let Some(out) = cx.run_keyed("java", &["-fullversion"], &deps) else {
			return Out::Hidden;
		};
		match java_version(&out) {
			Some(v) => one("red", "white", "JAVA_ICON", v),
			None => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one("red", "white", "JAVA_ICON", stencil_i18n::tr!("languages_preview.21_0_4_7"))
	}
}

/// The brief version in `java -fullversion`'s output (`openjdk full version
/// "21.0.4+7-LTS"` → `21.0.4+7`).
fn java_version(out: &str) -> Option<String> {
	let v = out.split_once('"').map_or(out, |(_, rest)| rest);
	let v = v.rsplit_once('"').map_or(v, |(head, _)| head);
	let v = v.split('-').next().unwrap_or(v);
	(!v.is_empty()).then(|| v.to_owned())
}

/// Files that make a .NET project (p10k's `DOTNET_VERSION_PROJECT_ONLY`
/// pattern).
const DOTNET_PROJECT: Glob = Glob {
	names: &["project.json", "global.json", "packet.dependencies"],
	exts:  &["csproj", "fsproj", "xproj", "sln"],
	kind:  Kind::File,
};

/// The .NET SDK version, in .NET projects.
pub struct DotnetVersion;

impl Segment for DotnetVersion {
	fn name(&self) -> &'static str {
		"dotnet_version"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.net_version")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_net_sdk_version_dotnet_selects_here_global_json_shown_in")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch { cwd: true, files: DOTNET_PROJECT.names, prompt: true, ..Watch::default() }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("dotnet").is_none() || DOTNET_PROJECT.find(cx).is_none() {
			return Out::Hidden;
		}
		// The SDK depends on the nearest global.json: one cached answer per pin.
		let cfg = upfind(cx, "global.json", Kind::File).map(|dir| dir.join("global.json"));
		let deps: Vec<&Path> = cfg.as_deref().into_iter().collect();
		match cx.run_keyed("dotnet", &["--version"], &deps) {
			Some(v) if !v.is_empty() => one("magenta", "white", "DOTNET_ICON", v),
			_ => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one("magenta", "white", "DOTNET_ICON", stencil_i18n::tr!("languages_preview.8_0_303"))
	}
}

/// Files that make a php project (p10k's `PHP_VERSION_PROJECT_ONLY` pattern).
const PHP_PROJECT: Glob = Glob { names: &["composer.json"], exts: &["php"], kind: Kind::File };

/// The php version, in php projects.
pub struct PhpVersion;

impl Segment for PhpVersion {
	fn name(&self) -> &'static str {
		"php_version"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.php_version")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_version_of_the_php_on_path_shown_in_php_projects")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch { cwd: true, files: PHP_PROJECT.names, prompt: true, ..Watch::default() }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("php").is_none() || PHP_PROJECT.find(cx).is_none() {
			return Out::Hidden;
		}
		match cx
			.run("php", &["--version"])
			.as_deref()
			.and_then(php_version)
		{
			Some(v) => one("fuchsia", "grey93", "PHP_ICON", v),
			None => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one("fuchsia", "grey93", "PHP_ICON", stencil_i18n::tr!("languages_preview.8_3_9"))
	}
}

/// The version on `php --version`'s `PHP 8.3.9 (cli) …` line.
fn php_version(out: &str) -> Option<String> {
	out.lines().find_map(|line| {
		let rest = line.strip_prefix("PHP ")?;
		let end = rest
			.find(|c: char| !c.is_ascii_digit() && c != '.')
			.unwrap_or(rest.len());
		(end > 0).then(|| rest[..end].to_owned())
	})
}

/// The Laravel framework version of the enclosing Laravel app.
pub struct LaravelVersion;

/// Where a Laravel app's framework lives, relative to the app.
const LARAVEL_APP: &str = "vendor/laravel/framework/src/Illuminate/Foundation/Application.php";

impl Segment for LaravelVersion {
	fn name(&self) -> &'static str {
		"laravel_version"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.laravel_version")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_laravel_framework_version_of_the_app_around_this_directo")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch { files: &["artisan"], ..Watch::default() }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		let Some(dir) = upfind(cx, "artisan", Kind::Any) else {
			return Out::Hidden;
		};
		// Artisan marks the project root; never run it to discover the version.
		let Some(app) = cx.read(&dir.join(LARAVEL_APP)) else {
			return Out::Hidden;
		};
		match laravel_version(&app) {
			Some(version) => one("maroon", "white", "LARAVEL_ICON", version),
			None => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one("maroon", "white", "LARAVEL_ICON", stencil_i18n::tr!("languages_preview.11_15_0"))
	}
}

/// The literal version declared in the installed framework's `Application.php`.
fn laravel_version(app: &str) -> Option<&str> {
	app.lines().find_map(|line| {
		let (declaration, value) = line.split_once('=')?;
		let mut declaration = declaration.split_ascii_whitespace().peekable();
		declaration.next_if_eq(&"public");
		if !declaration.eq(["const", "VERSION"]) {
			return None;
		}
		let (value, _) = value.split_once(';')?;
		let value = value.trim_ascii();
		let quote = value.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
		let version = value.strip_circumfix(quote, quote)?;
		(version.len() <= 64
			&& version.as_bytes().first().is_some_and(u8::is_ascii_digit)
			&& version
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+')))
		.then_some(version)
	})
}

/// The swift version.
pub struct SwiftVersion;

impl Segment for SwiftVersion {
	fn name(&self) -> &'static str {
		"swift_version"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.swift_version")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_version_of_the_swift_on_path_hidden_without_swift")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch::NONE
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("swift").is_none() {
			return Out::Hidden;
		}
		// p10k's `[^[:digit:]]#([[:digit:].]##)*`: the first run of digits and
		// dots.
		let version = cx.run("swift", &["--version"]).and_then(|out| {
			let start = out.find(|c: char| c.is_ascii_digit())?;
			let rest = &out[start..];
			let end = rest
				.find(|c: char| !c.is_ascii_digit() && c != '.')
				.unwrap_or(rest.len());
			Some(rest[..end].to_owned())
		});
		match version {
			Some(v) => one("magenta", "white", "SWIFT_ICON", v),
			None => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one("magenta", "white", "SWIFT_ICON", stencil_i18n::tr!("languages_preview.5_10_1"))
	}
}

/// The `name@version` of the nearest `package.json`.
pub struct Package;

impl Segment for Package {
	fn name(&self) -> &'static str {
		"package"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.package")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.name_version_from_the_nearest_package_json_hidden_when_it_ha")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch { cwd: true, files: &["package.json"], ..Watch::default() }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		let Some(dir) = upfind(cx, "package.json", Kind::File) else {
			return Out::Hidden;
		};
		let Some(text) = cx.read(&dir.join("package.json")) else {
			return Out::Hidden;
		};
		match package(&text) {
			Some((name, version)) => one("cyan", COLOR1, "PACKAGE_ICON", format!("{name}@{version}")),
			None => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one("cyan", COLOR1, "PACKAGE_ICON", stencil_i18n::tr!("languages_preview.my_app_1_4_2"))
	}
}

/// A `package.json`'s top-level `name` and `version`, both non-empty strings on
/// one line (p10k's rules).
fn package(text: &str) -> Option<(String, String)> {
	let json: serde_json::Value = serde_json::from_str(text).ok()?;
	let field = |key: &str| {
		json
			.get(key)?
			.as_str()
			.filter(|s| !s.is_empty() && !s.contains(['\n', '\\']))
			.map(str::to_owned)
	};
	Some((field("name")?, field("version")?))
}

// ---------------------------------------------------------------------------------------------------------------
// Ruby: rvm, chruby
// ---------------------------------------------------------------------------------------------------------------

/// The ruby (and gemset) rvm selected.
pub struct Rvm;

impl Segment for Rvm {
	fn name(&self) -> &'static str {
		"rvm"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.ruby_rvm")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_ruby_version_rvm_selected_hidden_outside_rvm_rubies")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch {
			env: &["GEM_HOME", "rvm_path", "ruby_string", "rvm_gemset_separator"],
			..Watch::default()
		}
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("rvm-prompt").is_none() {
			return Out::Hidden;
		}
		let Some(gem_home) = var(cx, "GEM_HOME").filter(|g| g.contains("rvm")) else {
			return Out::Hidden;
		};
		let rvm_ruby = format!("{}/bin/ruby", cx.env("rvm_path").unwrap_or(""));
		if cx.env("ruby_string").unwrap_or("") == rvm_ruby {
			return Out::Hidden;
		}
		let v = gem_home.rsplit('/').next().unwrap_or(gem_home);
		let separator = var(cx, "rvm_gemset_separator").unwrap_or("@");
		let v = v.split_once(separator).map_or(v, |(ruby, _)| ruby);
		let v = v.split_once('-').map_or(v, |(_, version)| version);
		if v.is_empty() {
			return Out::Hidden;
		}
		one("240", COLOR1, "RUBY_ICON", v)
	}

	fn sample(&self) -> Out {
		one("240", COLOR1, "RUBY_ICON", stencil_i18n::tr!("languages_preview.3_3_4"))
	}
}

/// The ruby chruby selected: engine and version.
pub struct Chruby;

impl Segment for Chruby {
	fn name(&self) -> &'static str {
		"chruby"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.ruby_chruby")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_ruby_engine_and_version_chruby_selected_hidden_without_o")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch { env: &["RUBY_ENGINE", "RUBY_VERSION"], ..Watch::default() }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		let Some(engine) = var(cx, "RUBY_ENGINE") else {
			return Out::Hidden;
		};
		let content = match var(cx, "RUBY_VERSION") {
			Some(version) => format!("{engine} {version}"),
			None => engine.to_owned(),
		};
		one("red", COLOR1, "RUBY_ICON", content)
	}

	fn sample(&self) -> Out {
		one("red", COLOR1, "RUBY_ICON", stencil_i18n::tr!("languages_preview.ruby_3_3_4"))
	}
}

// ---------------------------------------------------------------------------------------------------------------
// fvm, perlbrew, haskell stack
// ---------------------------------------------------------------------------------------------------------------

/// The flutter version fvm pinned for the project (`.fvm/flutter_sdk`, or the
/// old `fvm` link).
pub struct Fvm;

impl Segment for Fvm {
	fn name(&self) -> &'static str {
		"fvm"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.flutter_fvm")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_flutter_version_fvm_pinned_for_this_project_hidden_elsew")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch { cwd: true, files: &[".fvm/flutter_sdk", "fvm"], ..Watch::default() }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("fvm").is_none() {
			return Out::Hidden;
		}
		if let Some(dir) = upfind(cx, ".fvm/flutter_sdk", Kind::Link) {
			let sdk = real(&dir.join(".fvm/flutter_sdk"));
			if sdk
				.parent()
				.is_some_and(|p| p.file_name().is_some_and(|n| n == "versions"))
				&& let Some(v) = sdk.file_name()
			{
				return one("blue", COLOR1, "FLUTTER_ICON", v.to_string_lossy());
			}
		}
		let Some(dir) = upfind(cx, "fvm", Kind::Link) else {
			return Out::Hidden;
		};
		// `…/versions/<version>/bin/flutter`.
		let flutter = real(&dir.join("fvm"));
		let mut up = flutter.iter().rev();
		match (up.next(), up.next(), up.next(), up.next()) {
			(Some(f), Some(bin), Some(v), Some(versions))
				if f == "flutter" && bin == "bin" && versions == "versions" =>
			{
				one("blue", COLOR1, "FLUTTER_ICON", v.to_string_lossy())
			},
			_ => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one("blue", COLOR1, "FLUTTER_ICON", stencil_i18n::tr!("languages_preview.3_22_2"))
	}
}

/// Files that make a perl project (p10k's `PERLBREW_PROJECT_ONLY` pattern).
const PERL_PROJECT: Glob = Glob {
	names: &[
		"cpanfile",
		".perltidyrc",
		"META.yml",
		"META.json",
		"MYMETA.yml",
		"MYMETA.json",
		"Makefile.PL",
		"Build.PL",
	],
	exts:  &["pl", "pm", "t", "pod"],
	kind:  Kind::File,
};

/// The perl perlbrew selected, in perl projects.
pub struct Perlbrew;

impl Segment for Perlbrew {
	fn name(&self) -> &'static str {
		"perlbrew"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.perl_perlbrew")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_perl_version_perlbrew_selected_shown_in_perl_projects")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch {
			cwd: true,
			env: &["PERLBREW_PERL"],
			files: PERL_PROJECT.names,
			prompt: true,
			..Watch::default()
		}
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		let Some(perl) = var(cx, "PERLBREW_PERL") else {
			return Out::Hidden;
		};
		if PERL_PROJECT.find(cx).is_none() {
			return Out::Hidden;
		}
		let v = perl.split_once('-').map_or(perl, |(_, version)| version);
		if v.is_empty() {
			return Out::Hidden;
		}
		one("blue", COLOR1, "PERL_ICON", v)
	}

	fn sample(&self) -> Out {
		one("blue", COLOR1, "PERL_ICON", stencil_i18n::tr!("languages_preview.5_40_0"))
	}
}

/// The GHC version of the stack project around the directory (or
/// `STACK_YAML`'s).
pub struct HaskellStack;

impl HaskellStack {
	/// The compiler stack resolves for `stack_yaml` (p10k's
	/// `_p9k_haskell_stack_version`), cached on the file and stack's databases.
	fn version(cx: &Cx<'_>, stack_yaml: &Path) -> Option<String> {
		let root = var(cx, "STACK_ROOT")
			.map(PathBuf::from)
			.or_else(|| in_home(cx, ".stack"))?;
		let pantry = root.join("pantry/pantry.sqlite3");
		let db = root.join("stack.sqlite3");
		let yaml = stack_yaml.to_str()?;
		let args = [
			"--stack-yaml",
			yaml,
			"--silent",
			"--no-install-ghc",
			"--skip-ghc-check",
			"--no-terminal",
			"--color=never",
			"--lock-file=read-only",
			"query",
			"compiler",
			"actual",
		];
		cx.run_keyed("stack", &args, &[stack_yaml, &pantry, &db])
			.filter(|v| !v.is_empty())
	}
}

impl Segment for HaskellStack {
	fn name(&self) -> &'static str {
		"haskell_stack"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.haskell_stack")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.the_ghc_version_of_the_stack_project_here_or_stack_yaml_s_hi")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch {
			cwd: true,
			env: &["STACK_YAML", "STACK_ROOT"],
			files: &["stack.yaml"],
			..Watch::default()
		}
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("stack").is_none() {
			return Out::Hidden;
		}
		let stack_yaml = match var(cx, "STACK_YAML") {
			Some(file) => cx.cwd().join(file),
			None => match upfind(cx, "stack.yaml", Kind::File) {
				Some(dir) => dir.join("stack.yaml"),
				None => return Out::Hidden,
			},
		};
		match Self::version(cx, &stack_yaml) {
			Some(v) => one("yellow", COLOR1, "HASKELL_ICON", v),
			None => Out::Hidden,
		}
	}

	fn sample(&self) -> Out {
		one("yellow", COLOR1, "HASKELL_ICON", stencil_i18n::tr!("languages_preview.ghc_9_6_6"))
	}
}

// ---------------------------------------------------------------------------------------------------------------
// asdf
// ---------------------------------------------------------------------------------------------------------------

/// `ASDF_<PLUGIN>_VERSION` for the common plugins (a shell reports only the
/// variables segments name).
const ASDF_ENV: &[&str] = &[
	"ASDF_CONFIG_FILE",
	"ASDF_DATA_DIR",
	"ASDF_DEFAULT_TOOL_VERSIONS_FILENAME",
	"ASDF_BUN_VERSION",
	"ASDF_CRYSTAL_VERSION",
	"ASDF_DART_VERSION",
	"ASDF_DENO_VERSION",
	"ASDF_DOTNET_CORE_VERSION",
	"ASDF_DOTNET_VERSION",
	"ASDF_ELIXIR_VERSION",
	"ASDF_ERLANG_VERSION",
	"ASDF_FLUTTER_VERSION",
	"ASDF_GOLANG_VERSION",
	"ASDF_GRADLE_VERSION",
	"ASDF_HASKELL_VERSION",
	"ASDF_HELM_VERSION",
	"ASDF_JAVA_VERSION",
	"ASDF_JULIA_VERSION",
	"ASDF_KOTLIN_VERSION",
	"ASDF_KUBECTL_VERSION",
	"ASDF_LUA_VERSION",
	"ASDF_MAVEN_VERSION",
	"ASDF_NIM_VERSION",
	"ASDF_NODEJS_VERSION",
	"ASDF_OCAML_VERSION",
	"ASDF_PERL_VERSION",
	"ASDF_PHP_VERSION",
	"ASDF_POSTGRES_VERSION",
	"ASDF_PYTHON_VERSION",
	"ASDF_R_VERSION",
	"ASDF_RUBY_VERSION",
	"ASDF_RUST_VERSION",
	"ASDF_SCALA_VERSION",
	"ASDF_TERRAFORM_VERSION",
	"ASDF_ZIG_VERSION",
];

/// asdf's plugins and what their versions are read from (p10k's
/// `_p9k_asdf_init_meta`).
struct AsdfMeta {
	/// The asdf data directory.
	root:    PathBuf,
	/// Plugin → its installed versions (and `system`).
	plugins: BTreeMap<String, BTreeSet<String>>,
	/// Legacy version file name (`.nvmrc`) → the plugins that read it and
	/// whether they parse it themselves.
	legacy:  BTreeMap<String, Vec<(String, bool)>>,
}

impl AsdfMeta {
	/// Reads the plugins, their installs and (with `legacy_version_file = yes`)
	/// their legacy file names.
	fn load(cx: &Cx<'_>) -> Option<Self> {
		let root = var(cx, "ASDF_DATA_DIR")
			.map(PathBuf::from)
			.or_else(|| in_home(cx, ".asdf"))?;
		let cfg = var(cx, "ASDF_CONFIG_FILE")
			.map(PathBuf::from)
			.or_else(|| in_home(cx, ".asdfrc"))?;
		let legacy_on = cx.read(&cfg).is_some_and(|text| {
			let lines: Vec<&str> = text
				.lines()
				.map(|l| l.trim_end_matches('\r'))
				.filter(|l| {
					l.trim_start()
						.strip_prefix("legacy_version_file")
						.is_some_and(|r| r.trim_start().starts_with('='))
				})
				.collect();
			lines.len() == 1
				&& lines[0]
					.split('=')
					.nth(1)
					.is_some_and(|v| v.trim() == "yes")
		});
		let mut meta = Self { root, plugins: BTreeMap::new(), legacy: BTreeMap::new() };
		for plugin in dir_names(&meta.root.join("plugins")) {
			let mut installed = dir_names(&meta.root.join("installs").join(&plugin));
			installed.insert("system".to_owned());
			if legacy_on {
				let bin = meta.root.join("plugins").join(&plugin).join("bin");
				let list = bin.join("list-legacy-filenames");
				if stencil_os::path::executable(&list)
					&& let Some(names) = list.to_str().and_then(|list| cx.run_keyed(list, &[], &[]))
				{
					let parse = stencil_os::path::executable(&bin.join("parse-legacy-file"));
					for name in names.split_whitespace() {
						if name.contains('/') || name == ".tool-versions" {
							continue;
						}
						meta
							.legacy
							.entry(name.to_owned())
							.or_default()
							.push((plugin.clone(), parse));
					}
				}
			}
			meta.plugins.insert(plugin, installed);
		}
		Some(meta)
	}

	/// The versions a `.tool-versions` file pins (p10k's
	/// `_p9k_asdf_parse_version_file`): per known plugin, the first listed
	/// version that is installed, else the first.
	fn tool_versions(&self, text: &str, versions: &mut BTreeMap<String, String>) {
		for line in text.lines() {
			let line = line.trim_end_matches('\r');
			let line = line.split_once('#').map_or(line, |(code, _)| code);
			let words: Vec<&str> = line.split_whitespace().collect();
			let [plugin, listed @ ..] = words.as_slice() else {
				continue;
			};
			if listed.is_empty() {
				continue;
			}
			let Some(installed) = self.plugins.get(*plugin) else {
				continue;
			};
			let v = listed
				.iter()
				.find(|v| installed.contains(**v))
				.unwrap_or(&listed[0]);
			versions
				.entry((*plugin).to_owned())
				.or_insert_with(|| (*v).to_owned());
		}
	}

	/// The versions a legacy file (`.nvmrc`, `.ruby-version`) pins for the
	/// plugins that read it.
	fn legacy_versions(
		&self,
		cx: &Cx<'_>,
		file: &Path,
		text: &str,
		versions: &mut BTreeMap<String, String>,
	) {
		let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
			return;
		};
		for (plugin, parse) in self.legacy.get(name).into_iter().flatten() {
			let parsed;
			let words: Vec<&str> = if *parse {
				let script = self
					.root
					.join("plugins")
					.join(plugin)
					.join("bin/parse-legacy-file");
				let (Some(script), Some(arg)) = (script.to_str(), file.to_str()) else {
					continue;
				};
				parsed = cx.run_keyed(script, &[arg], &[file]).unwrap_or_default();
				parsed.split_whitespace().collect()
			} else {
				text.split_whitespace().collect()
			};
			let installed = self.plugins.get(plugin);
			let v = words
				.iter()
				.find(|w| installed.is_some_and(|i| i.contains(**w)))
				.or_else(|| words.first());
			if let Some(v) = v.filter(|v| !v.is_empty()) {
				versions
					.entry(plugin.clone())
					.or_insert_with(|| (*v).to_owned());
			}
		}
	}

	/// The version files in `dir`: `.tool-versions` first, then the legacy
	/// files, each with its text and whether it is a legacy file.
	fn files(&self, cx: &Cx<'_>, dir: &Path) -> Vec<(PathBuf, Arc<str>, bool)> {
		let tool_versions = dir.join(".tool-versions");
		let tool_versions = cx
			.read(&tool_versions)
			.map(|text| (tool_versions, text, false));
		let legacy = self.legacy.keys().filter_map(|name| {
			let file = dir.join(name);
			cx.read(&file).map(|text| (file, text, true))
		});
		tool_versions.into_iter().chain(legacy).collect()
	}
}

/// The names of the subdirectories of `dir` without whitespace (zsh's
/// `[^[:space:]]##(/N:t)`).
fn dir_names(dir: &Path) -> BTreeSet<String> {
	let Ok(entries) = fs::read_dir(dir) else {
		return BTreeSet::new();
	};
	entries
		.flatten()
		.filter(|e| e.path().is_dir())
		.filter_map(|e| e.file_name().into_string().ok())
		.filter(|n| !n.starts_with('.') && !n.contains(char::is_whitespace))
		.collect()
}

/// asdf's per-tool versions selected here: one segment per tool pinned locally
/// (or by `ASDF_<TOOL>_VERSION`), in state `<TOOL>` with `<TOOL>_ICON`.
pub struct Asdf;

impl Segment for Asdf {
	fn name(&self) -> &'static str {
		"asdf"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.asdf_tools")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("languages.each_tool_version_asdf_pins_here_tool_versions_global_versio")
	}

	fn family(&self) -> Family {
		Family::Languages
	}

	fn watch(&self) -> Watch {
		Watch {
			cwd: true,
			env: ASDF_ENV,
			files: &[".tool-versions", "~/.asdfrc"],
			..Watch::default()
		}
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("asdf").is_none() {
			return Out::Hidden;
		}
		let Some(meta) = AsdfMeta::load(cx) else {
			return Out::Hidden;
		};
		let home = cx.home().map(Path::to_path_buf);
		let mut dirs: Vec<PathBuf> = cx.parents().to_vec();
		if let Some(home) = &home
			&& dirs.last() != Some(home)
		{
			dirs.push(home.clone());
		}
		// Nearer pins win. Those below the home directory are local; the home
		// directory's and the default file's are global.
		let mut versions = BTreeMap::new();
		let mut local = None;
		for dir in &dirs {
			let files = meta.files(cx, dir);
			if home.as_ref() == Some(dir) && !files.is_empty() {
				local = Some(std::mem::take(&mut versions));
			}
			for (file, text, legacy) in files {
				if legacy {
					meta.legacy_versions(cx, &file, &text, &mut versions);
				} else {
					meta.tool_versions(&text, &mut versions);
				}
			}
		}
		let (local, mut global) = match local {
			Some(local) => (local, versions),
			None => (versions, BTreeMap::new()),
		};
		if let Some(file) = var(cx, "ASDF_DEFAULT_TOOL_VERSIONS_FILENAME")
			&& let Some(text) = cx.read(&cx.cwd().join(file))
		{
			meta.tool_versions(&text, &mut global);
		}
		let mut out = Vec::new();
		for plugin in meta.plugins.keys() {
			let upper = plugin.to_uppercase().replace('-', "_").replace('İ', "I");
			let version = match var(cx, &format!("ASDF_{upper}_VERSION")) {
				Some(v) => v.to_owned(),
				None => match local.get(plugin).or_else(|| global.get(plugin)) {
					Some(v) => v.clone(),
					None => continue,
				},
			};
			if global.get(plugin) == Some(&version) {
				continue;
			}
			let icon = if ICON_NAMES.contains(&upper.as_str()) {
				format!("{upper}_ICON")
			} else {
				format!("\u{1}{plugin}")
			};
			out.push(generic(&upper, "green", COLOR1, &icon, version));
		}
		if out.is_empty() {
			Out::Hidden
		} else {
			Out::Segments(out)
		}
	}

	fn sample(&self) -> Out {
		Out::Segments(vec![
			generic("NODEJS", "green", COLOR1, "NODEJS_ICON", "22.4.1"),
			generic("PYTHON", "green", COLOR1, "PYTHON_ICON", "3.12.4"),
		])
	}
}

#[cfg(all(test, unix))]
mod tests {
	use std::os::unix::fs::{PermissionsExt, symlink};

	use tempfile::TempDir;

	use super::*;
	use crate::testing::Fixture;

	/// A temporary machine: `home/` is HOME, `bin/` is PATH, everything else is
	/// free for projects and installs.
	struct World {
		dir: TempDir,
	}

	impl World {
		fn new() -> Self {
			let world = Self { dir: TempDir::new().unwrap() };
			fs::create_dir_all(world.path("home")).unwrap();
			fs::create_dir_all(world.path("bin")).unwrap();
			world
		}

		/// `rel` under the world's root (symlinks in the temp path resolved, as
		/// the shell's cwd would be).
		fn path(&self, rel: &str) -> PathBuf {
			fs::canonicalize(self.dir.path()).unwrap().join(rel)
		}

		/// Writes `text` to `rel`, creating its directories.
		fn file(&self, rel: &str, text: &str) -> PathBuf {
			let path = self.path(rel);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(&path, text).unwrap();
			path
		}

		/// An executable shell script at `rel`.
		fn script(&self, rel: &str, body: &str) -> PathBuf {
			let path = self.file(rel, &format!("#!/bin/sh\n{body}\n"));
			fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
			path
		}

		/// A fake program on PATH.
		fn program(&self, name: &str, body: &str) {
			self.script(&format!("bin/{name}"), body);
		}

		/// A directory (and its parents).
		fn dir(&self, rel: &str) -> PathBuf {
			let path = self.path(rel);
			fs::create_dir_all(&path).unwrap();
			path
		}

		/// A pane in `cwd` (created) whose shell has HOME, PATH = `bin` and
		/// `env`.
		fn pane(&self, cwd: &str, env: &[(&str, &str)]) -> Fixture {
			let home = self.path("home");
			let bin = self.path("bin");
			let (home, bin) = (home.to_str().unwrap(), bin.to_str().unwrap());
			let mut all = vec![("HOME", home), ("PATH", bin)];
			all.retain(|(k, _)| !env.iter().any(|(e, _)| e == k));
			all.extend_from_slice(env);
			Fixture::new(self.dir(cwd), &all)
		}
	}

	/// The segments shown, as (state, bg, fg, icon, content).
	fn shown(out: Out) -> Vec<(String, String, String, String, String)> {
		match out {
			Out::Segments(segments) => segments
				.into_iter()
				.map(|g| (g.state, g.bg, g.fg, g.icon, g.content))
				.collect(),
			Out::Hidden => Vec::new(),
			other => panic!("unexpected {other:?}"),
		}
	}

	/// The content of the single segment shown, None when hidden.
	fn content(out: Out) -> Option<String> {
		let mut segments = shown(out);
		assert!(segments.len() <= 1, "{segments:?}");
		segments.pop().map(|s| s.4)
	}

	#[test]
	fn version_file_reading_follows_p10k() {
		assert_eq!(first_word("3.1.2 # pinned\nignored").as_deref(), Some("3.1.2"));
		assert_eq!(first_word("2.7.8\r\n").as_deref(), Some("2.7.8"));
		assert_eq!(first_word("\n3.0"), None);
		assert_eq!(
			pyenv_like("# comment\npython-3.12.1 extra\n\n3.11.0\r\n", "python-").as_deref(),
			Some("3.12.1:3.11.0")
		);
		assert_eq!(pyenv_like("# only a comment\n", "python-"), None);
	}

	#[test]
	fn rbenv_shows_the_local_version_unless_it_is_the_global_one() {
		let w = World::new();
		w.program("rbenv", "exit 0");
		w.file("home/.rbenv/version", "3.3.0\n");
		w.file("home/app/.ruby-version", "3.1.2\n");
		let pane = w.pane("home/app/lib/deep", &[]);
		assert_eq!(shown(pane.compute(&RBENV)), [(
			String::new(),
			"red".into(),
			COLOR1.into(),
			"RUBY_ICON".into(),
			"3.1.2".into()
		)]);
		w.file("home/app/.ruby-version", "3.3.0\n");
		assert_eq!(
			content(w.pane("home/app", &[]).compute(&RBENV)),
			None,
			"the global version hides"
		);
		assert_eq!(
			content(w.pane("home/elsewhere", &[]).compute(&RBENV)),
			None,
			"no local file hides"
		);
		assert_eq!(
			content(
				w.pane("home/elsewhere", &[("RBENV_VERSION", "2.7.8")])
					.compute(&RBENV)
			)
			.as_deref(),
			Some("2.7.8"),
			"the shell's choice wins"
		);
	}

	#[test]
	fn env_managers_hide_without_their_program() {
		let w = World::new();
		w.file("home/app/.ruby-version", "3.1.2\n");
		assert_eq!(content(w.pane("home/app", &[]).compute(&RBENV)), None);
	}

	#[test]
	fn version_files_above_home_do_not_count() {
		let w = World::new();
		w.program("rbenv", "exit 0");
		w.file(".ruby-version", "3.1.2\n");
		assert_eq!(content(w.pane("home/app", &[]).compute(&RBENV)), None);
	}

	#[test]
	fn rbenv_dir_names_where_the_version_file_is_looked_for() {
		let w = World::new();
		w.program("rbenv", "exit 0");
		w.file("srv/other/.ruby-version", "3.2.0\n");
		let other = w.path("srv/other/nested");
		fs::create_dir_all(&other).unwrap();
		let pane = w.pane("home/app", &[("RBENV_DIR", other.to_str().unwrap())]);
		assert_eq!(content(pane.compute(&RBENV)).as_deref(), Some("3.2.0"));
	}

	#[test]
	fn pyenv_reads_multi_version_files_and_drops_the_prefix() {
		let w = World::new();
		w.program("pyenv", "exit 0");
		w.file("home/py/.python-version", "# pinned\npython-3.12.1\n3.11.0\n");
		let pane = w.pane("home/py", &[]);
		assert_eq!(shown(pane.compute(&PYENV)), [(
			String::new(),
			"blue".into(),
			COLOR1.into(),
			"PYTHON_ICON".into(),
			"3.12.1:3.11.0".into()
		)]);
		let pane = w.pane("home/py", &[("PYENV_VERSION", "python-3.10.4:system")]);
		assert_eq!(content(pane.compute(&PYENV)).as_deref(), Some("3.10.4:system"));
	}

	#[test]
	fn nodenv_names_versions_as_installed() {
		let w = World::new();
		w.program("nodenv", "exit 0");
		w.dir("home/.nodenv/versions/20.1.0");
		w.file("home/web/.node-version", "v20.1.0\n");
		assert_eq!(content(w.pane("home/web", &[]).compute(&NODENV)).as_deref(), Some("20.1.0"));
		w.file("home/web/.node-version", "18.0.0\n");
		assert_eq!(content(w.pane("home/web", &[]).compute(&NODENV)), None, "not installed");
	}

	#[test]
	fn nvm_shows_the_node_on_path_unless_it_is_the_default() {
		let w = World::new();
		let nvm = w.dir("home/.nvm");
		w.file("home/.nvm/nvm.sh", "");
		w.script("home/.nvm/versions/node/v20.1.0/bin/node", "echo v20.1.0");
		w.script("home/.nvm/versions/node/v18.2.0/bin/node", "echo v18.2.0");
		w.script("home/.nvm/versions/node/v18.10.1/bin/node", "echo v18.10.1");
		w.file("home/.nvm/alias/default", "18\n");
		let path = format!("{}/versions/node/v20.1.0/bin", nvm.display());
		let env = [("NVM_DIR", nvm.to_str().unwrap()), ("PATH", path.as_str())];
		assert_eq!(shown(w.pane("home", &env).compute(&Nvm)), [(
			String::new(),
			"magenta".into(),
			"black".into(),
			"NODE_ICON".into(),
			"20.1.0".into()
		)]);
		// `default` → `lts` → `20`, resolved to the newest install matching it.
		w.file("home/.nvm/alias/default", "lts\n");
		w.file("home/.nvm/alias/lts", "20\n");
		assert_eq!(content(w.pane("home", &env).compute(&Nvm)), None);
		// 18 picks v18.10.1 (numeric order), so v18.2.0 on PATH shows.
		w.file("home/.nvm/alias/default", "18\n");
		let path = format!("{}/versions/node/v18.2.0/bin", nvm.display());
		let env = [("NVM_DIR", nvm.to_str().unwrap()), ("PATH", path.as_str())];
		assert_eq!(content(w.pane("home", &env).compute(&Nvm)).as_deref(), Some("18.2.0"));
		// A node outside nvm is `system`.
		let env = [("NVM_DIR", nvm.to_str().unwrap())];
		w.program("node", "echo v22.0.0");
		assert_eq!(content(w.pane("home", &env).compute(&Nvm)).as_deref(), Some("system"));
	}

	#[test]
	fn nvm_needs_nvm_installed() {
		let w = World::new();
		w.program("node", "echo v22.0.0");
		assert_eq!(content(w.pane("home", &[]).compute(&Nvm)), None);
		let nvm = w.dir("home/.nvm");
		assert_eq!(
			content(
				w.pane("home", &[("NVM_DIR", nvm.to_str().unwrap())])
					.compute(&Nvm)
			),
			None
		);
	}

	#[test]
	fn nvm_release_aliases_pick_even_or_odd_minor_versions() {
		assert!(nvm_release("v20.1.0", true));
		assert!(nvm_release("v0.12.18", true));
		assert!(!nvm_release("v0.11.16", true));
		assert!(nvm_release("v0.11.16", false));
		assert!(!nvm_release("v20.1.0", false));
		assert!(nvm_sort_key("v18.10.1") > nvm_sort_key("v18.2.0"));
	}

	#[test]
	fn nodeenv_shows_the_environment_and_its_node() {
		let w = World::new();
		let env = w.dir("envs/my-env");
		let vars = [("NODE_VIRTUAL_ENV", env.to_str().unwrap())];
		assert_eq!(content(w.pane("home", &vars).compute(&Nodeenv)).as_deref(), Some("[my-env]"));
		w.program("node", "echo v20.1.0");
		assert_eq!(shown(w.pane("home", &vars).compute(&Nodeenv)), [(
			String::new(),
			"black".into(),
			"green".into(),
			"NODE_ICON".into(),
			"v20.1.0 [my-env]".into()
		)]);
		assert_eq!(content(w.pane("home", &[]).compute(&Nodeenv)), None);
	}

	#[test]
	fn java_version_shows_the_brief_version_in_java_projects() {
		let w = World::new();
		w.program("java", r#"echo 'openjdk full version "21.0.4+7-LTS"' >&2"#);
		w.dir("home/plain");
		assert_eq!(content(w.pane("home/plain", &[]).compute(&JavaVersion)), None, "not a project");
		w.file("home/mvn/pom.xml", "<project/>");
		assert_eq!(shown(w.pane("home/mvn/src", &[]).compute(&JavaVersion)), [(
			String::new(),
			"red".into(),
			"white".into(),
			"JAVA_ICON".into(),
			"21.0.4+7".into()
		)]);
		w.file("home/loose/Main.java", "class Main {}");
		assert_eq!(
			content(w.pane("home/loose", &[]).compute(&JavaVersion)).as_deref(),
			Some("21.0.4+7")
		);
	}

	#[test]
	fn dotnet_version_shows_in_dotnet_projects() {
		let w = World::new();
		w.program("dotnet", "echo 8.0.303");
		w.dir("home/plain");
		assert_eq!(content(w.pane("home/plain", &[]).compute(&DotnetVersion)), None);
		w.file("home/api/Api.csproj", "<Project/>");
		assert_eq!(shown(w.pane("home/api", &[]).compute(&DotnetVersion)), [(
			String::new(),
			"magenta".into(),
			"white".into(),
			"DOTNET_ICON".into(),
			"8.0.303".into()
		)]);
	}

	#[test]
	fn php_version_shows_in_php_projects() {
		let w = World::new();
		w.program(
			"php",
			r#"printf 'PHP 8.3.9 (cli) (built: Jul  2 2024)\nCopyright (c) The PHP Group\n'"#,
		);
		w.dir("home/plain");
		assert_eq!(content(w.pane("home/plain", &[]).compute(&PhpVersion)), None);
		w.file("home/site/composer.json", "{}");
		assert_eq!(shown(w.pane("home/site", &[]).compute(&PhpVersion)), [(
			String::new(),
			"fuchsia".into(),
			"grey93".into(),
			"PHP_ICON".into(),
			"8.3.9".into()
		)]);
	}

	#[test]
	fn laravel_version_uses_the_installed_framework_without_php() {
		let w = World::new();
		let app = format!("home/site/{LARAVEL_APP}");
		let pane = w.pane("home/site/app", &[]);
		w.file("home/site/artisan", "");
		assert_eq!(content(pane.compute(&LaravelVersion)), None, "no framework installed");

		w.file(&app, "");
		assert_eq!(content(pane.compute(&LaravelVersion)), None, "empty framework file");
		w.file(&app, "<?php\nclass Application {\n    const VERSION = '11.15.0';\n}\n");
		assert_eq!(content(pane.compute(&LaravelVersion)).as_deref(), Some("11.15.0"));

		w.file(
			&app,
			"<?php\nclass Application {\n    public const VERSION = \"12.0.0-beta.1\";\n}\n",
		);
		assert_eq!(content(pane.compute(&LaravelVersion)).as_deref(), Some("12.0.0-beta.1"));

		w.file("home/site/app/artisan", "");
		assert_eq!(content(pane.compute(&LaravelVersion)), None, "nearest app has no framework");
	}

	#[test]
	fn version_parsers() {
		assert_eq!(
			java_version(r#"openjdk full version "1.8.0_412-b08""#).as_deref(),
			Some("1.8.0_412")
		);
		assert_eq!(php_version("PHP Warning: x\nPHP 8.2.1 (cli)").as_deref(), Some("8.2.1"));
	}

	#[test]
	fn package_shows_name_at_version() {
		let w = World::new();
		w.file(
			"home/web/package.json",
			r#"{"name": "web", "version": "1.4.2", "dependencies": {"version": "x"}}"#,
		);
		assert_eq!(shown(w.pane("home/web/src", &[]).compute(&Package)), [(
			String::new(),
			"cyan".into(),
			COLOR1.into(),
			"PACKAGE_ICON".into(),
			"web@1.4.2".into()
		)]);
		w.file("home/web/package.json", r#"{"name": "web"}"#);
		assert_eq!(content(w.pane("home/web", &[]).compute(&Package)), None, "no version");
		w.dir("home/none");
		assert_eq!(content(w.pane("home/none", &[]).compute(&Package)), None);
	}

	#[test]
	fn rvm_and_chruby_show_the_selected_ruby() {
		let w = World::new();
		w.program("rvm-prompt", "exit 0");
		let gems = [("GEM_HOME", "/u/.rvm/gems/ruby-3.2.2@project")];
		assert_eq!(shown(w.pane("home", &gems).compute(&Rvm)), [(
			String::new(),
			"240".into(),
			COLOR1.into(),
			"RUBY_ICON".into(),
			"3.2.2".into()
		)]);
		assert_eq!(content(w.pane("home", &[("GEM_HOME", "/u/.gem")]).compute(&Rvm)), None);
		let ruby = [("RUBY_ENGINE", "ruby"), ("RUBY_VERSION", "3.3.4")];
		assert_eq!(content(w.pane("home", &ruby).compute(&Chruby)).as_deref(), Some("ruby 3.3.4"));
		assert_eq!(content(w.pane("home", &[]).compute(&Chruby)), None);
	}

	#[test]
	fn perlbrew_shows_in_perl_projects() {
		let w = World::new();
		let perl = [("PERLBREW_PERL", "perl-5.38.0")];
		w.dir("home/plain");
		assert_eq!(content(w.pane("home/plain", &perl).compute(&Perlbrew)), None);
		w.file("home/tool/script.pl", "print 1;");
		assert_eq!(content(w.pane("home/tool", &perl).compute(&Perlbrew)).as_deref(), Some("5.38.0"));
		w.file("home/dots/.hidden.pl", "");
		assert_eq!(
			content(w.pane("home/dots", &perl).compute(&Perlbrew)),
			None,
			"globs skip dot files"
		);
	}

	#[test]
	fn fvm_shows_the_pinned_flutter() {
		let w = World::new();
		w.program("fvm", "exit 0");
		let sdk = w.dir("home/fvm/versions/3.22.2");
		w.dir("home/app/.fvm");
		symlink(&sdk, w.path("home/app/.fvm/flutter_sdk")).unwrap();
		assert_eq!(shown(w.pane("home/app/lib", &[]).compute(&Fvm)), [(
			String::new(),
			"blue".into(),
			COLOR1.into(),
			"FLUTTER_ICON".into(),
			"3.22.2".into()
		)]);
		w.dir("home/plain");
		assert_eq!(content(w.pane("home/plain", &[]).compute(&Fvm)), None);
	}

	#[test]
	fn haskell_stack_asks_stack_for_the_project_compiler() {
		let w = World::new();
		w.program("stack", r#"[ "$1" = --stack-yaml ] && [ -f "$2" ] && echo ghc-9.6.6"#);
		w.dir("home/plain");
		assert_eq!(content(w.pane("home/plain", &[]).compute(&HaskellStack)), None);
		w.file("home/hs/stack.yaml", "resolver: lts-22.0\n");
		assert_eq!(shown(w.pane("home/hs/src", &[]).compute(&HaskellStack)), [(
			String::new(),
			"yellow".into(),
			COLOR1.into(),
			"HASKELL_ICON".into(),
			"ghc-9.6.6".into()
		)]);
	}

	#[test]
	fn swift_version_is_the_first_version_number() {
		let w = World::new();
		assert_eq!(content(w.pane("home", &[]).compute(&SwiftVersion)), None);
		w.program("swift", "echo 'Swift version 5.10.1 (swift-5.10.1-RELEASE)'");
		assert_eq!(content(w.pane("home", &[]).compute(&SwiftVersion)).as_deref(), Some("5.10.1"));
	}

	/// asdf installed with `nodejs` (20.1.0 installed) and `foo` plugins.
	fn asdf_world() -> World {
		let w = World::new();
		w.program("asdf", "exit 0");
		w.dir("home/.asdf/plugins/nodejs/bin");
		w.dir("home/.asdf/plugins/foo");
		w.dir("home/.asdf/installs/nodejs/20.1.0");
		w.file("home/.tool-versions", "nodejs 18.0.0\nfoo 0.9\n");
		w
	}

	#[test]
	fn asdf_shows_each_locally_pinned_tool() {
		let w = asdf_world();
		w.file(
			"home/proj/.tool-versions",
			"# tools\nnodejs 19.0.0 20.1.0\nfoo 1.0 # comment\nbar 2.0\n",
		);
		assert_eq!(
			shown(w.pane("home/proj/src", &[]).compute(&Asdf)),
			[
				("FOO".into(), "green".into(), COLOR1.into(), "\u{1}foo".into(), "1.0".into()),
				("NODEJS".into(), "green".into(), COLOR1.into(), "NODEJS_ICON".into(), "20.1.0".into()),
			],
			"installed versions win; unknown plugins are skipped"
		);
		w.file("home/proj/.tool-versions", "nodejs 18.0.0\n");
		assert_eq!(shown(w.pane("home/proj", &[]).compute(&Asdf)), [], "global versions hide");
		let pane = w.pane("home/proj", &[("ASDF_FOO_VERSION", "2.0")]);
		assert_eq!(content(pane.compute(&Asdf)).as_deref(), Some("2.0"), "the shell's choice wins");
	}

	#[test]
	fn asdf_reads_legacy_version_files_when_enabled() {
		let w = asdf_world();
		w.script("home/.asdf/plugins/nodejs/bin/list-legacy-filenames", "echo .nvmrc .node-version");
		w.file("home/proj/.nvmrc", "20.1.0\n");
		assert_eq!(
			shown(w.pane("home/proj", &[]).compute(&Asdf)),
			[],
			"legacy files are off by default"
		);
		w.file("home/.asdfrc", "legacy_version_file = yes\n");
		assert_eq!(content(w.pane("home/proj", &[]).compute(&Asdf)).as_deref(), Some("20.1.0"));
	}

	#[test]
	fn every_segment_is_a_language_with_a_sample() {
		for segment in all() {
			assert_eq!(segment.family(), Family::Languages, "{}", segment.name());
			assert!(!shown(segment.sample()).is_empty(), "{}", segment.name());
		}
	}
}
