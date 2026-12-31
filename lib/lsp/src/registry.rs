//! Built-in language server registry, language ID detection, workspace root
//! discovery, and binary resolution on `$PATH`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::types::{LspConfig, ServerOverride};

/// Static specification of a built-in language server candidate.
#[derive(Clone, Copy, Debug)]
pub struct ServerSpec {
	/// Stable registry key (e.g. `"rust-analyzer"`, `"vtsls"`).
	pub name:         &'static str,
	/// Executable binary name to search for on `$PATH`.
	pub binary:       &'static str,
	/// Default CLI arguments passed to the binary.
	pub args:         &'static [&'static str],
	/// LSP language IDs handled by this server.
	pub languages:    &'static [&'static str],
	/// Workspace root marker files/directories searched upward from a file.
	pub root_markers: &'static [&'static str],
}

/// Resolved launch command for a language server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedServer {
	/// Registry key or language key.
	pub name:                   String,
	/// Absolute path of the host-installed executable.
	pub command:                PathBuf,
	/// Absolute host search directories used by this server and its
	/// subprocesses.
	pub path:                   std::ffi::OsString,
	/// Command arguments.
	pub args:                   Vec<String>,
	/// Workspace root directory.
	pub workspace_root:         PathBuf,
	/// Optional initialization options from user override.
	pub initialization_options: Option<Value>,
}

/// Built-in server registry in preference order per language.
pub const BUILTIN_SERVERS: &[ServerSpec] = &[
	ServerSpec {
		name:         "rust-analyzer",
		binary:       "rust-analyzer",
		args:         &[],
		languages:    &["rust"],
		root_markers: &["Cargo.toml", "rust-project.json", ".git"],
	},
	ServerSpec {
		name:         "vtsls",
		binary:       "vtsls",
		args:         &["--stdio"],
		languages:    &["typescript", "typescriptreact", "javascript", "javascriptreact"],
		root_markers: &["tsconfig.json", "jsconfig.json", "package.json", ".git"],
	},
	ServerSpec {
		name:         "typescript-language-server",
		binary:       "typescript-language-server",
		args:         &["--stdio"],
		languages:    &["typescript", "typescriptreact", "javascript", "javascriptreact"],
		root_markers: &["tsconfig.json", "jsconfig.json", "package.json", ".git"],
	},
	ServerSpec {
		name:         "basedpyright",
		binary:       "basedpyright-langserver",
		args:         &["--stdio"],
		languages:    &["python"],
		root_markers: &[
			"pyproject.toml",
			"pyrightconfig.json",
			"setup.py",
			"requirements.txt",
			".git",
		],
	},
	ServerSpec {
		name:         "pyright",
		binary:       "pyright-langserver",
		args:         &["--stdio"],
		languages:    &["python"],
		root_markers: &[
			"pyproject.toml",
			"pyrightconfig.json",
			"setup.py",
			"requirements.txt",
			".git",
		],
	},
	ServerSpec {
		name:         "pylsp",
		binary:       "pylsp",
		args:         &[],
		languages:    &["python"],
		root_markers: &["pyproject.toml", "setup.py", "requirements.txt", ".git"],
	},
	ServerSpec {
		name:         "gopls",
		binary:       "gopls",
		args:         &[],
		languages:    &["go", "gomod", "gowork"],
		root_markers: &["go.work", "go.mod", ".git"],
	},
	ServerSpec {
		name:         "clangd",
		binary:       "clangd",
		args:         &[],
		languages:    &["c", "cpp", "objc", "objcpp"],
		root_markers: &["compile_commands.json", ".clangd", "CMakeLists.txt", "Makefile", ".git"],
	},
	ServerSpec {
		name:         "zls",
		binary:       "zls",
		args:         &[],
		languages:    &["zig"],
		root_markers: &["build.zig", "build.zig.zon", ".git"],
	},
	ServerSpec {
		name:         "lua-language-server",
		binary:       "lua-language-server",
		args:         &[],
		languages:    &["lua", "luau"],
		root_markers: &[".luarc.json", ".luarc.jsonc", ".stylua.toml", ".git"],
	},
	ServerSpec {
		name:         "nixd",
		binary:       "nixd",
		args:         &[],
		languages:    &["nix"],
		root_markers: &["flake.nix", "default.nix", "shell.nix", ".git"],
	},
	ServerSpec {
		name:         "nil",
		binary:       "nil",
		args:         &[],
		languages:    &["nix"],
		root_markers: &["flake.nix", "default.nix", "shell.nix", ".git"],
	},
	ServerSpec {
		name:         "bash-language-server",
		binary:       "bash-language-server",
		args:         &["start"],
		languages:    &["shellscript"],
		root_markers: &[".git"],
	},
	ServerSpec {
		name:         "vscode-html-language-server",
		binary:       "vscode-html-language-server",
		args:         &["--stdio"],
		languages:    &["html"],
		root_markers: &["package.json", ".git"],
	},
	ServerSpec {
		name:         "vscode-css-language-server",
		binary:       "vscode-css-language-server",
		args:         &["--stdio"],
		languages:    &["css", "scss", "less"],
		root_markers: &["package.json", ".git"],
	},
	ServerSpec {
		name:         "vscode-json-language-server",
		binary:       "vscode-json-language-server",
		args:         &["--stdio"],
		languages:    &["json", "jsonc"],
		root_markers: &["package.json", ".git"],
	},
	ServerSpec {
		name:         "yaml-language-server",
		binary:       "yaml-language-server",
		args:         &["--stdio"],
		languages:    &["yaml"],
		root_markers: &[".git"],
	},
	ServerSpec {
		name:         "taplo",
		binary:       "taplo",
		args:         &["lsp", "stdio"],
		languages:    &["toml"],
		root_markers: &["Cargo.toml", "pyproject.toml", ".taplo.toml", ".git"],
	},
	ServerSpec {
		name:         "marksman",
		binary:       "marksman",
		args:         &["server"],
		languages:    &["markdown"],
		root_markers: &[".marksman.toml", ".git"],
	},
	ServerSpec {
		name:         "tinymist",
		binary:       "tinymist",
		args:         &["lsp"],
		languages:    &["typst"],
		root_markers: &["typst.toml", ".git"],
	},
];

/// Maps a file path to its standard LSP `languageId`.
#[must_use]
pub fn language_id_for_path(path: &Path) -> Option<&'static str> {
	language_id_for_type(stencil_filetype::FileType::from_path(path)?)
}

/// The `languageId` of an open document: its path's, or for a file its name
/// says nothing about (`deploy`, `~/bin/backup`), its interpreter line's
/// (`#!/usr/bin/env bash`), as the editor highlights it.
#[must_use]
pub fn language_id_for_text(path: &Path, text: &stencil_textbuf::Rope) -> Option<&'static str> {
	use stencil_filetype::FileType as F;
	match F::from_path(path) {
		Some(named) => language_id_for_type(named),
		None => {
			let end = text.floor_char(text.len().min(256));
			language_id_for_type(F::from_shebang(text.text(0..end).as_bytes())?)
		},
	}
}

fn language_id_for_type(kind: stencil_filetype::FileType) -> Option<&'static str> {
	use stencil_filetype::FileType as F;
	Some(match kind.syntax() {
		F::GoMod => "gomod",
		F::GoWork => "gowork",
		F::Makefile => "makefile",
		F::Rust => "rust",
		F::TypeScript => "typescript",
		F::Tsx => "typescriptreact",
		F::JavaScript => "javascript",
		F::Jsx => "javascriptreact",
		F::Python => "python",
		F::Go => "go",
		F::C => "c",
		F::Cpp => "cpp",
		F::ObjectiveC => "objc",
		F::ObjectiveCpp => "objcpp",
		F::Zig | F::Zon => "zig",
		F::Lua => "lua",
		F::Luau => "luau",
		F::Nix => "nix",
		F::Shell | F::Bash | F::Zsh => "shellscript",
		F::Html => "html",
		F::Css => "css",
		F::Scss => "scss",
		F::Less => "less",
		F::Json => "json",
		F::Jsonc => "jsonc",
		F::Yaml => "yaml",
		F::Toml => "toml",
		F::Markdown | F::Mdx => "markdown",
		F::Typst => "typst",
		_ => return None,
	})
}

/// Walks upward from `file`'s parent directory to find the closest ancestor
/// containing any of `markers`. Falls back to `file`'s parent directory.
#[must_use]
pub fn find_workspace_root(file: &Path, markers: &[&str]) -> PathBuf {
	let start = if file.is_dir() {
		file
	} else {
		file.parent().unwrap_or(file)
	};
	for dir in start.ancestors() {
		if markers.iter().any(|marker| dir.join(marker).exists()) {
			return dir.to_path_buf();
		}
	}
	start.to_path_buf()
}

fn builtins(lang: &str) -> impl Iterator<Item = &'static ServerSpec> + '_ {
	BUILTIN_SERVERS
		.iter()
		.filter(move |s| s.languages.contains(&lang))
}

fn enabled(spec: &ServerSpec, config: &LspConfig) -> bool {
	!config.servers.get(spec.name).is_some_and(|o| o.disabled)
}

fn command(ov: Option<&ServerOverride>) -> Option<&str> {
	ov?.command.as_deref().filter(|cmd| !cmd.is_empty())
}

/// Which server the configuration selects, before checking the host's PATH.
#[derive(Clone, Copy, Debug)]
pub enum ServerPreference {
	/// Supported but disabled globally, by language, or for every candidate.
	Disabled,
	/// An explicit command, using the language's workspace markers.
	Custom(&'static [&'static str]),
	/// The first eligible builtin. Another may be installed on the host instead.
	Builtin(&'static ServerSpec),
}

/// The configured choice for `lang`, or `None` for an unsupported language.
/// No allocation, PATH lookup, or workspace discovery.
#[must_use]
pub fn preferred_server(lang: &str, config: &LspConfig) -> Option<ServerPreference> {
	let ov = config.servers.get(lang);
	let custom = command(ov).is_some();
	let mut specs = builtins(lang).peekable();
	if !custom && specs.peek().is_none() {
		return None;
	}
	if !config.enabled || ov.is_some_and(|o| o.disabled) {
		return Some(ServerPreference::Disabled);
	}
	let primary = specs.find(|s| enabled(s, config));
	Some(if custom {
		ServerPreference::Custom(primary.map_or(&[".git"][..], |s| s.root_markers))
	} else {
		primary.map_or(ServerPreference::Disabled, ServerPreference::Builtin)
	})
}

#[cfg(native)]
pub(crate) fn server_group(
	file: &Path,
	lang: &str,
	config: &LspConfig,
) -> Option<(String, PathBuf)> {
	let (name, markers) = match preferred_server(lang, config)? {
		ServerPreference::Disabled => return None,
		ServerPreference::Custom(markers) => (format!("custom:{lang}"), markers),
		ServerPreference::Builtin(spec) => (spec.name.to_owned(), spec.root_markers),
	};
	Some((name, find_workspace_root(file, markers)))
}

/// Only a failed search by name can benefit from a later login PATH.
#[cfg(native)]
#[derive(Debug)]
pub(crate) enum ResolveError {
	PathMiss(String),
	Other(String),
}

/// Chooses the first installed candidate on the host, then one Zed downloaded
/// for itself into `zed` ([`zed_languages`]). A configured command is
/// authoritative; a typo must not silently launch another server. Never
/// search relative PATH entries (including the workspace via an empty entry).
#[cfg(native)]
pub(crate) fn resolve_server(
	lang: &str,
	workspace_root: &Path,
	config: &LspConfig,
	path: &std::ffi::OsStr,
	zed: &[PathBuf],
) -> Result<ResolvedServer, ResolveError> {
	let invalid_path = |err| ResolveError::Other(format!("Invalid host PATH: {err}"));
	let path = std::env::join_paths(std::env::split_paths(path).filter(|dir| dir.is_absolute()))
		.map_err(invalid_path)?;
	let locate = |program: &str| {
		let explicit = program.contains('/') || (cfg!(windows) && program.contains('\\'));
		if explicit && !Path::new(program).is_absolute() {
			return Err(ResolveError::Other(format!("Use an absolute host path for `{program}`.")));
		}
		stencil_os::path::which(program, &path, None).ok_or_else(|| {
			let cause = format!("Executable `{program}` not found on the host.");
			if explicit {
				ResolveError::Other(cause)
			} else {
				ResolveError::PathMiss(cause)
			}
		})
	};
	let ov = config.servers.get(lang);
	if let Some(program) = command(ov) {
		let binary = locate(program)?;
		return Ok(ResolvedServer {
			name: format!("custom:{lang}"),
			command: binary,
			path,
			args: ov.and_then(|o| o.args.clone()).unwrap_or_default(),
			workspace_root: workspace_root.to_owned(),
			initialization_options: ov.and_then(|o| o.initialization_options.clone()),
		});
	}

	let specs = || builtins(lang).filter(move |s| enabled(s, config));
	let mut found = None;
	for spec in specs() {
		let server_ov = config.servers.get(spec.name);
		if let Some(program) = command(server_ov) {
			found = Some((spec, locate(program)?, None));
			break;
		}
		if let Some(binary) = stencil_os::path::which(spec.binary, &path, None) {
			found = Some((spec, binary, None));
			break;
		}
	}
	let found = found.or_else(|| {
		specs().find_map(|spec| {
			let (binary, node) = zed
				.iter()
				.find_map(|dir| zed_server(dir, spec.binary, &path))?;
			Some((spec, binary, node))
		})
	});
	if let Some((spec, binary, node)) = found {
		let server_ov = config.servers.get(spec.name);
		// Zed's npm servers start through `env node`: lend them Zed's Node.js.
		let path = match node {
			Some(dir) => std::env::join_paths(
				std::env::split_paths(&path)
					.filter(|dir| dir.is_absolute())
					.chain([dir]),
			)
			.map_err(invalid_path)?,
			None => path,
		};
		return Ok(ResolvedServer {
			name: spec.name.to_owned(),
			command: binary,
			path,
			args: server_ov
				.and_then(|o| o.args.clone())
				.or_else(|| ov.and_then(|o| o.args.clone()))
				.unwrap_or_else(|| spec.args.iter().map(|s| (*s).to_owned()).collect()),
			workspace_root: workspace_root.to_owned(),
			initialization_options: server_ov
				.and_then(|o| o.initialization_options.clone())
				.or_else(|| ov.and_then(|o| o.initialization_options.clone())),
		});
	}
	let programs: Vec<_> = specs().map(|s| s.binary).collect();
	Err(ResolveError::PathMiss(format!(
		"No language server on the host PATH. Install {} or configure an absolute command.",
		programs.join(" or ")
	)))
}

/// The folders where Zed stores downloaded language servers (`languages/` and
/// `extensions/work/`), resolved from `var`; only existing directories.
#[cfg(native)]
pub(crate) fn zed_languages(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
	let dir = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
	let home = dir("HOME");
	let mut data = Vec::new();
	if cfg!(target_os = "macos") {
		data.extend(home.map(|h| h.join("Library/Application Support/Zed")));
	} else if cfg!(windows) {
		data.extend(dir("LOCALAPPDATA").map(|d| d.join("Zed")));
	} else {
		data.extend(
			dir("XDG_DATA_HOME")
				.or_else(|| home.as_ref().map(|h| h.join(".local/share")))
				.map(|d| d.join("zed")),
		);
		// The Flatpak build keeps its own data folder.
		data.extend(home.map(|h| h.join(".var/app/dev.zed.Zed/data/zed")));
	}
	data
		.into_iter()
		.flat_map(|d| [d.join("languages"), d.join("extensions").join("work")])
		.filter(|d| d.is_dir())
		.collect()
}

/// `binary` among the servers Zed downloaded into `languages`: an npm package's
/// `node_modules/.bin` entry, or a versioned download
/// (`rust-analyzer-2025-06-02`, `clangd_19.1.2/bin/clangd`), newest first. Also
/// Zed's own Node.js folder when the server is an npm package and `path` runs
/// no `node`.
#[cfg(native)]
fn zed_server(
	languages: &Path,
	binary: &str,
	path: &std::ffi::OsStr,
) -> Option<(PathBuf, Option<PathBuf>)> {
	use stencil_os::path::which;
	let sorted_desc = |dir: &Path| -> Vec<PathBuf> {
		let mut entries: Vec<_> = std::fs::read_dir(dir)
			.into_iter()
			.flatten()
			.filter_map(|e| Some(e.ok()?.path()))
			.collect();
		entries.sort_unstable_by(|a, b| b.cmp(a));
		entries
	};
	let adapters = sorted_desc(languages);
	for adapter in &adapters {
		let bin = adapter.join("node_modules").join(".bin");
		if let Some(found) = which(binary, bin.as_os_str(), None) {
			let node = if which("node", path, None).is_some() {
				None
			} else {
				zed_node(languages)
			};
			return Some((found, node));
		}
	}
	for adapter in &adapters {
		for entry in sorted_desc(adapter) {
			let name = entry
				.file_name()
				.and_then(|n| n.to_str())
				.unwrap_or_default();
			let versioned = name
				.strip_prefix(binary)
				.is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '_']));
			if !versioned {
				continue;
			}
			let found = if entry.is_dir() {
				which(binary, entry.join("bin").as_os_str(), None)
					.or_else(|| which(binary, entry.as_os_str(), None))
			} else {
				which(name, adapter.as_os_str(), None)
			};
			if found.is_some() {
				return found.map(|f| (f, None));
			}
		}
	}
	None
}

/// The Zed data directory holding `dir` (`…/languages` or `…/extensions/work`).
#[cfg(native)]
fn zed_data_root(dir: &Path) -> Option<&Path> {
	let parent = dir.parent()?;
	if dir.file_name().is_some_and(|n| n == "work")
		&& parent.file_name().is_some_and(|n| n == "extensions")
	{
		parent.parent()
	} else {
		Some(parent)
	}
}

/// The newest Node.js Zed installed in the data directory holding `dir`
/// (`…/node/node-v22…`): the folder holding its `node`.
#[cfg(native)]
fn zed_node(dir: &Path) -> Option<PathBuf> {
	let mut installs: Vec<_> = std::fs::read_dir(zed_data_root(dir)?.join("node"))
		.ok()?
		.filter_map(|e| Some(e.ok()?.path()))
		.collect();
	installs.sort_unstable_by(|a, b| b.cmp(a));
	installs.into_iter().find_map(|install| {
		[install.join("bin"), install]
			.into_iter()
			.find(|dir| stencil_os::path::which("node", dir.as_os_str(), None).is_some())
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn detects_common_language_ids() {
		assert_eq!(language_id_for_path(Path::new("src/main.rs")), Some("rust"));
		assert_eq!(language_id_for_path(Path::new("app.tsx")), Some("typescriptreact"));
		assert_eq!(language_id_for_path(Path::new("script.py")), Some("python"));
		assert_eq!(language_id_for_path(Path::new("main.go")), Some("go"));
		assert_eq!(language_id_for_path(Path::new("Cargo.toml")), Some("toml"));
		assert_eq!(language_id_for_path(Path::new("README.md")), Some("markdown"));
		assert_eq!(language_id_for_path(Path::new("paper.typ")), Some("typst"));
		assert_eq!(language_id_for_path(Path::new("PAPER.TYP")), Some("typst"));
		assert_eq!(language_id_for_path(Path::new("init.luau")), Some("luau"));
		assert_eq!(language_id_for_path(Path::new("flake.nix")), Some("nix"));
		assert_eq!(language_id_for_path(Path::new("mod.cppm")), Some("cpp"));
		assert_eq!(language_id_for_path(Path::new("mod.ixx")), Some("cpp"));
		assert_eq!(language_id_for_path(Path::new("mod.mxx")), Some("cpp"));
		assert_eq!(language_id_for_path(Path::new("mod.ccm")), Some("cpp"));
		assert_eq!(language_id_for_path(Path::new("mod.cxxm")), Some("cpp"));
		assert_eq!(language_id_for_path(Path::new("unknown.xyz")), None);
	}

	#[test]
	fn an_unnamed_script_takes_its_interpreter_lines_language_but_a_name_wins() {
		let bash = stencil_textbuf::Rope::from("#!/usr/bin/env bash\necho hi\n");
		assert_eq!(language_id_for_text(Path::new("bin/deploy"), &bash), Some("shellscript"));
		assert_eq!(language_id_for_text(Path::new("notes.txt"), &bash), None);
		let python = stencil_textbuf::Rope::from("#!/usr/bin/python3\n");
		assert_eq!(language_id_for_text(Path::new("tool.rs"), &python), Some("rust"));
		assert_eq!(language_id_for_text(Path::new("tool"), &python), Some("python"));
	}

	#[test]
	fn workspace_root_finds_nearest_marker() {
		let dir = std::env::temp_dir().join(format!("stencil-lsp-root-{}", std::process::id()));
		let nested = dir.join("crates/foo/src");
		let _ = std::fs::create_dir_all(&nested);
		std::fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
		let file = nested.join("lib.rs");
		let root = find_workspace_root(&file, &["Cargo.toml", ".git"]);
		assert_eq!(root, dir);
		let nearer = nested.parent().unwrap();
		std::fs::create_dir(nearer.join(".git")).unwrap();
		assert_eq!(find_workspace_root(&file, &["Cargo.toml", ".git"]), nearer);
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[cfg(native)]
	#[test]
	fn disabled_config_resolves_nothing() {
		let cfg = LspConfig::default();
		assert!(!cfg.enabled);
		assert!(server_group(Path::new("/tmp/main.rs"), "rust", &cfg).is_none());
	}

	#[cfg(native)]
	#[test]
	fn language_override_resolves_custom_command() {
		let mut cfg = LspConfig { enabled: true, ..LspConfig::default() };
		let exe = std::env::current_exe().unwrap();
		cfg.servers.insert("rust".to_owned(), ServerOverride {
			command: Some(exe.to_string_lossy().into_owned()),
			args: Some(vec!["--stdio".to_owned()]),
			..ServerOverride::default()
		});
		let resolved = resolve_server("rust", Path::new("/tmp"), &cfg, "".as_ref(), &[]).unwrap();
		assert_eq!(resolved.command, exe);
		assert_eq!(resolved.args, vec!["--stdio"]);
	}

	#[cfg(unix)]
	#[test]
	fn servers_zed_downloaded_start_when_the_path_has_none() {
		use std::os::unix::fs::PermissionsExt;
		let data = std::env::temp_dir().join(format!("stencil-lsp-zed-{}", std::process::id()));
		let executable = |file: PathBuf| {
			std::fs::create_dir_all(file.parent().unwrap()).unwrap();
			std::fs::write(&file, "#!/bin/sh\n").unwrap();
			std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
			file
		};
		let languages = data.join("languages");
		executable(languages.join("rust-analyzer/rust-analyzer-2025-01-06"));
		let newest = executable(languages.join("rust-analyzer/rust-analyzer-2025-06-02"));
		let bash =
			executable(languages.join("bash-language-server/node_modules/.bin/bash-language-server"));
		let node = executable(data.join("node/node-v22.5.1-linux-x64/bin/node"));
		let cfg = LspConfig { enabled: true, ..LspConfig::default() };
		let zed = [languages];

		let rust = resolve_server("rust", Path::new("/tmp"), &cfg, "".as_ref(), &zed).unwrap();
		assert_eq!(rust.command, newest);
		let shell =
			resolve_server("shellscript", Path::new("/tmp"), &cfg, "".as_ref(), &zed).unwrap();
		assert_eq!(shell.command, bash);
		assert_eq!(shell.args, ["start"]);
		assert!(
			std::env::split_paths(&shell.path).any(|dir| dir == node.parent().unwrap()),
			"an npm server without node on PATH borrows Zed's"
		);
		assert!(resolve_server("go", Path::new("/tmp"), &cfg, "".as_ref(), &zed).is_err());
		let _ = std::fs::remove_dir_all(&data);
	}

	#[cfg(native)]
	#[test]
	fn typst_workspace_root_and_overrides() {
		let base = tempfile::tempdir().unwrap();
		let repo = base.path().join("repo");
		let pkg = repo.join("package");
		let chapter = pkg.join("chapters/intro.typ");
		let note = repo.join("notes/draft.typ");
		let solo = base.path().join("standalone/paper.typ");
		std::fs::create_dir_all(repo.join(".git")).unwrap();
		std::fs::create_dir_all(chapter.parent().unwrap()).unwrap();
		std::fs::create_dir_all(note.parent().unwrap()).unwrap();
		std::fs::create_dir_all(solo.parent().unwrap()).unwrap();
		std::fs::write(pkg.join("typst.toml"), "[package]\nname = \"demo\"\n").unwrap();

		let cfg = LspConfig { enabled: true, ..LspConfig::default() };
		assert_eq!(server_group(&chapter, "typst", &cfg), Some(("tinymist".to_owned(), pkg.clone())));
		assert_eq!(server_group(&note, "typst", &cfg), Some(("tinymist".to_owned(), repo)));
		assert_eq!(
			server_group(&solo, "typst", &cfg),
			Some(("tinymist".to_owned(), solo.parent().unwrap().to_path_buf()))
		);

		let missing = resolve_server("typst", &pkg, &cfg, "".as_ref(), &[]).unwrap_err();
		assert!(matches!(missing, ResolveError::PathMiss(msg) if msg.contains("tinymist")));

		let exe = std::env::current_exe().unwrap();
		let mut custom = cfg.clone();
		custom.servers.insert("typst".to_owned(), ServerOverride {
			command: Some(exe.to_string_lossy().into_owned()),
			args: Some(vec!["lsp".to_owned()]),
			initialization_options: Some(serde_json::json!({"exportPdf": "never"})),
			..ServerOverride::default()
		});
		assert_eq!(
			server_group(&chapter, "typst", &custom),
			Some(("custom:typst".to_owned(), pkg.clone()))
		);
		let resolved = resolve_server("typst", &pkg, &custom, "".as_ref(), &[]).unwrap();
		assert_eq!(resolved.name, "custom:typst");
		assert_eq!(resolved.command, exe);
		assert_eq!(resolved.args, vec!["lsp"]);
		assert_eq!(resolved.initialization_options, Some(serde_json::json!({"exportPdf": "never"})));

		let mut disabled_builtin = cfg.clone();
		disabled_builtin
			.servers
			.insert("tinymist".to_owned(), ServerOverride {
				disabled: true,
				..ServerOverride::default()
			});
		assert!(server_group(&chapter, "typst", &disabled_builtin).is_none());

		let mut disabled_lang = cfg;
		disabled_lang
			.servers
			.insert("typst".to_owned(), ServerOverride {
				disabled: true,
				..ServerOverride::default()
			});
		assert!(server_group(&chapter, "typst", &disabled_lang).is_none());
	}

	#[cfg(unix)]
	#[test]
	fn typst_resolves_builtin_tinymist_from_path_and_zed_extension() {
		use std::os::unix::fs::PermissionsExt;
		let base = tempfile::tempdir().unwrap();
		let executable = |file: PathBuf| {
			std::fs::create_dir_all(file.parent().unwrap()).unwrap();
			std::fs::write(&file, "#!/bin/sh\n").unwrap();
			std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
			file
		};
		let bin_dir = base.path().join("bin");
		let on_path = executable(bin_dir.join("tinymist"));
		let zed_data = if cfg!(target_os = "macos") {
			base.path().join("Library/Application Support/Zed")
		} else {
			base.path().join("zed")
		};
		let work = zed_data.join("extensions/work");
		executable(work.join("typst/tinymist-v0.14.0/tinymist"));
		let in_zed = executable(work.join("typst/tinymist-v0.15.14/tinymist"));
		let zed_npm = executable(work.join("yaml/node_modules/.bin/yaml-language-server"));
		let zed_node_bin = executable(zed_data.join("node/node-v22.5.1/bin/node"));
		let zed = zed_languages(|name| match name {
			"HOME" | "XDG_DATA_HOME" => Some(base.path().as_os_str().to_owned()),
			_ => None,
		});
		assert_eq!(zed, vec![work]);
		let cfg = LspConfig { enabled: true, ..LspConfig::default() };

		let from_path =
			resolve_server("typst", base.path(), &cfg, bin_dir.as_os_str(), &zed).unwrap();
		assert_eq!(from_path.name, "tinymist");
		assert_eq!(from_path.command, on_path);
		assert_eq!(from_path.args, vec!["lsp"]);

		let from_zed = resolve_server("typst", base.path(), &cfg, "".as_ref(), &zed).unwrap();
		assert_eq!(from_zed.name, "tinymist");
		assert_eq!(from_zed.command, in_zed);
		assert_eq!(from_zed.args, vec!["lsp"]);

		let yaml = resolve_server("yaml", base.path(), &cfg, "".as_ref(), &zed).unwrap();
		assert_eq!(yaml.command, zed_npm);
		assert!(
			std::env::split_paths(&yaml.path).any(|dir| dir == zed_node_bin.parent().unwrap()),
			"an npm extension server without node on PATH borrows Zed's"
		);
	}
}
