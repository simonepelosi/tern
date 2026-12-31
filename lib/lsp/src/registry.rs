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
	/// Markers of a workspace spanning several roots: the closest one up to the
	/// repository's root wins over any nearer `root_markers`.
	pub wide_markers: &'static [&'static str],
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
		wide_markers: &[],
		root_markers: &["Cargo.toml", "rust-project.json", ".git"],
	},
	ServerSpec {
		name:         "vtsls",
		binary:       "vtsls",
		args:         &["--stdio"],
		languages:    &["typescript", "typescriptreact", "javascript", "javascriptreact"],
		wide_markers: &[],
		root_markers: &["tsconfig.json", "jsconfig.json", "package.json", ".git"],
	},
	ServerSpec {
		name:         "typescript-language-server",
		binary:       "typescript-language-server",
		args:         &["--stdio"],
		languages:    &["typescript", "typescriptreact", "javascript", "javascriptreact"],
		wide_markers: &[],
		root_markers: &["tsconfig.json", "jsconfig.json", "package.json", ".git"],
	},
	ServerSpec {
		name:         "basedpyright",
		binary:       "basedpyright-langserver",
		args:         &["--stdio"],
		languages:    &["python"],
		wide_markers: &[],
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
		wide_markers: &[],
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
		wide_markers: &[],
		root_markers: &["pyproject.toml", "setup.py", "requirements.txt", ".git"],
	},
	ServerSpec {
		name:         "gopls",
		binary:       "gopls",
		args:         &[],
		languages:    &["go", "gomod", "gowork"],
		wide_markers: &[],
		root_markers: &["go.work", "go.mod", ".git"],
	},
	ServerSpec {
		name:         "clangd",
		binary:       "clangd",
		args:         &[],
		languages:    &["c", "cpp", "objc", "objcpp"],
		wide_markers: &[],
		root_markers: &["compile_commands.json", ".clangd", "CMakeLists.txt", "Makefile", ".git"],
	},
	ServerSpec {
		name:         "zls",
		binary:       "zls",
		args:         &[],
		languages:    &["zig"],
		wide_markers: &[],
		root_markers: &["build.zig", "build.zig.zon", ".git"],
	},
	ServerSpec {
		name:         "lua-language-server",
		binary:       "lua-language-server",
		args:         &[],
		languages:    &["lua", "luau"],
		wide_markers: &[],
		root_markers: &[".luarc.json", ".luarc.jsonc", ".stylua.toml", ".git"],
	},
	ServerSpec {
		name:         "nixd",
		binary:       "nixd",
		args:         &[],
		languages:    &["nix"],
		wide_markers: &[],
		root_markers: &["flake.nix", "default.nix", "shell.nix", ".git"],
	},
	ServerSpec {
		name:         "nil",
		binary:       "nil",
		args:         &[],
		languages:    &["nix"],
		wide_markers: &[],
		root_markers: &["flake.nix", "default.nix", "shell.nix", ".git"],
	},
	ServerSpec {
		name:         "bash-language-server",
		binary:       "bash-language-server",
		args:         &["start"],
		languages:    &["shellscript"],
		wide_markers: &[],
		root_markers: &[".git"],
	},
	ServerSpec {
		name:         "vscode-html-language-server",
		binary:       "vscode-html-language-server",
		args:         &["--stdio"],
		languages:    &["html"],
		wide_markers: &[],
		root_markers: &["package.json", ".git"],
	},
	ServerSpec {
		name:         "vscode-css-language-server",
		binary:       "vscode-css-language-server",
		args:         &["--stdio"],
		languages:    &["css", "scss", "less"],
		wide_markers: &[],
		root_markers: &["package.json", ".git"],
	},
	ServerSpec {
		name:         "vscode-json-language-server",
		binary:       "vscode-json-language-server",
		args:         &["--stdio"],
		languages:    &["json", "jsonc"],
		wide_markers: &[],
		root_markers: &["package.json", ".git"],
	},
	ServerSpec {
		name:         "yaml-language-server",
		binary:       "yaml-language-server",
		args:         &["--stdio"],
		languages:    &["yaml"],
		wide_markers: &[],
		root_markers: &[".git"],
	},
	ServerSpec {
		name:         "taplo",
		binary:       "taplo",
		args:         &["lsp", "stdio"],
		languages:    &["toml"],
		wide_markers: &[],
		root_markers: &["Cargo.toml", "pyproject.toml", ".taplo.toml", ".git"],
	},
	ServerSpec {
		name:         "marksman",
		binary:       "marksman",
		args:         &["server"],
		languages:    &["markdown"],
		wide_markers: &[],
		root_markers: &[".marksman.toml", ".git"],
	},
	ServerSpec {
		name:         "tinymist",
		binary:       "tinymist",
		args:         &["lsp"],
		languages:    &["typst"],
		wide_markers: &[],
		root_markers: &["typst.toml", ".git"],
	},
	ServerSpec {
		name:         "csharp-ls",
		binary:       "csharp-ls",
		args:         &["server", "--stdio"],
		languages:    &["csharp"],
		// A server started at the project would miss the references other
		// projects of its solution make to it.
		wide_markers: &["*.sln", "*.slnx"],
		root_markers: &["*.csproj", ".git"],
	},
	ServerSpec {
		name:         "elixir-ls",
		binary:       "elixir-ls",
		args:         &[],
		languages:    &["elixir"],
		// An umbrella keeps its one lock file above its apps and dependencies,
		// which would each get a server of their own from their `mix.exs`.
		wide_markers: &["mix.lock"],
		root_markers: &["mix.exs", ".git"],
	},
];

/// Resolves an LSP `languageId` from a configured extension, a known file
/// type, or the interpreter line of a file whose name doesn't identify its
/// type.
#[must_use]
pub fn language_id<'a>(
	path: &Path,
	text: Option<&stencil_textbuf::Rope>,
	config: Option<&'a LspConfig>,
) -> Option<&'a str> {
	match_language(path, text, config).map(|language| language.id())
}

/// Distinguishes IDs borrowed from settings from static built-in IDs.
pub(super) enum LanguageMatch<'a> {
	Configured(&'a str),
	Builtin(&'static str),
}

impl<'a> LanguageMatch<'a> {
	/// The ID sent to the server for this document.
	pub(super) fn id(&self) -> &'a str {
		match self {
			Self::Configured(id) => id,
			Self::Builtin(id) => id,
		}
	}
}

/// Resolves a document's language without allocating an owned ID.
pub(super) fn match_language<'a>(
	path: &Path,
	text: Option<&stencil_textbuf::Rope>,
	config: Option<&'a LspConfig>,
) -> Option<LanguageMatch<'a>> {
	use stencil_filetype::FileType as F;
	if let Some(config) = config
		&& let Some(ext) = path
			.extension()
			.and_then(|ext| ext.to_str())
			.filter(|ext| !ext.is_empty())
		&& let Some((id, _)) = config.servers.iter().find(|(_, entry)| {
			entry
				.extensions
				.iter()
				.any(|e| e.strip_prefix('.').unwrap_or(e).eq_ignore_ascii_case(ext))
		}) {
		return Some(LanguageMatch::Configured(id));
	}

	let kind = F::from_path(path).or_else(|| {
		let text = text?;
		let end = text.floor_char(text.len().min(256));
		F::from_shebang(text.text(0..end).as_bytes())
	})?;
	language_id_for_type(kind).map(LanguageMatch::Builtin)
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
		F::CSharp => "csharp",
		F::Elixir => "elixir",
		_ => return None,
	})
}

/// Finds the workspace of `file`, walking upward from its parent directory.
///
/// It is the closest ancestor containing any of the `configured` markers, else
/// the closest one containing any of `wide_markers`, else the closest one
/// containing any of `root_markers`, else the parent directory itself. A
/// `*.ext` marker is any file with that extension.
///
/// Inside a repository, `wide_markers` are looked for up to its root and never
/// beyond it: a stray solution in a home folder must not become the workspace
/// of every checkout below it. Without a repository nothing bounds the walk, so
/// that an unpacked source archive still opens as a whole.
#[cfg(any(native, test))]
fn find_workspace_root(
	file: &Path,
	configured: &[String],
	wide_markers: &[&str],
	root_markers: &[&str],
) -> PathBuf {
	let start = if file.is_dir() {
		file
	} else {
		file.parent().unwrap_or(file)
	};
	closest_ancestor(start, configured)
		.or_else(|| wide_ancestor(start, wide_markers))
		.or_else(|| closest_ancestor(start, root_markers))
		.unwrap_or(start)
		.to_path_buf()
}

#[cfg(any(native, test))]
fn closest_ancestor<'a>(start: &'a Path, markers: &[impl AsRef<str>]) -> Option<&'a Path> {
	if markers.is_empty() {
		return None;
	}
	start.ancestors().find(|dir| holds_any(dir, markers))
}

#[cfg(any(native, test))]
fn wide_ancestor<'a>(start: &'a Path, markers: &[&str]) -> Option<&'a Path> {
	if markers.is_empty() {
		return None;
	}
	for dir in start.ancestors() {
		if holds_any(dir, markers) {
			return Some(dir);
		}
		if dir.join(".git").exists() {
			return None;
		}
	}
	None
}

#[cfg(any(native, test))]
fn holds_any(dir: &Path, markers: &[impl AsRef<str>]) -> bool {
	markers.iter().any(|marker| {
		let marker = marker.as_ref();
		let Some(suffix) = marker.strip_prefix('*') else {
			return dir.join(marker).exists();
		};
		std::fs::read_dir(dir).is_ok_and(|entries| {
			entries.flatten().any(|entry| {
				entry
					.file_name()
					.as_encoded_bytes()
					.ends_with(suffix.as_bytes())
			})
		})
	})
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
	/// An explicit command, using the workspace markers of the language's first
	/// eligible builtin, if any.
	Custom(Option<&'static ServerSpec>),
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
		ServerPreference::Custom(primary)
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
	let markers = |entry: &str| {
		let markers = config.servers.get(entry)?.root_markers.as_slice();
		(!markers.is_empty()).then_some(markers)
	};
	let (name, spec, configured) = match preferred_server(lang, config)? {
		ServerPreference::Disabled => return None,
		ServerPreference::Custom(spec) => (format!("custom:{lang}"), spec, markers(lang)),
		ServerPreference::Builtin(spec) => {
			(spec.name.to_owned(), Some(spec), markers(spec.name).or_else(|| markers(lang)))
		},
	};
	let (wide_markers, root_markers) =
		spec.map_or((&[][..], &[".git"][..]), |s| (s.wide_markers, s.root_markers));
	let configured = configured.unwrap_or_default();
	Some((name, find_workspace_root(file, configured, wide_markers, root_markers)))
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
/// A command's leading `~/` is `home`, the host's home directory.
#[cfg(native)]
pub(crate) fn resolve_server(
	lang: &str,
	workspace_root: &Path,
	config: &LspConfig,
	path: &std::ffi::OsStr,
	home: Option<&Path>,
	zed: &[PathBuf],
) -> Result<ResolvedServer, ResolveError> {
	let invalid_path = |err| ResolveError::Other(format!("Invalid host PATH: {err}"));
	let path = std::env::join_paths(std::env::split_paths(path).filter(|dir| dir.is_absolute()))
		.map_err(invalid_path)?;
	let locate = |program: &str| {
		let missing = || format!("Executable `{program}` not found on the host.");
		if let Some(rest) = program
			.strip_prefix('~')
			.and_then(|s| s.strip_prefix(std::path::is_separator))
		{
			let rest = Path::new(rest);
			// Windows reparses the suffix when joining it. A drive prefix
			// (even drive-relative) or a root would replace the host home.
			if rest.has_root()
				|| matches!(rest.components().next(), Some(std::path::Component::Prefix(_)))
			{
				return Err(ResolveError::Other(format!(
					"Expected a path relative to the host home after `~/` in `{program}`."
				)));
			}
			let home = home.ok_or_else(|| {
				ResolveError::Other(format!("No home directory on the host for `{program}`."))
			})?;
			let binary = home.join(rest);
			return (binary.is_absolute() && stencil_os::path::executable(&binary))
				.then_some(binary)
				.ok_or_else(|| ResolveError::Other(missing()));
		}
		let explicit = program.contains('/') || (cfg!(windows) && program.contains('\\'));
		if explicit && !Path::new(program).is_absolute() {
			return Err(ResolveError::Other(format!("Use an absolute host path for `{program}`.")));
		}
		stencil_os::path::which(program, &path, None).ok_or_else(|| {
			if explicit {
				ResolveError::Other(missing())
			} else {
				ResolveError::PathMiss(missing())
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
pub(crate) fn zed_languages(
	home: Option<&Path>,
	var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
	let dir = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
	let mut data = Vec::new();
	if cfg!(target_os = "macos") {
		data.extend(home.map(|h| h.join("Library/Application Support/Zed")));
	} else if cfg!(windows) {
		data.extend(dir("LOCALAPPDATA").map(|d| d.join("Zed")));
	} else {
		data.extend(
			dir("XDG_DATA_HOME")
				.or_else(|| home.map(|h| h.join(".local/share")))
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
		let lang = |path| language_id(Path::new(path), None, None);
		assert_eq!(lang("src/main.rs"), Some("rust"));
		assert_eq!(lang("app.tsx"), Some("typescriptreact"));
		assert_eq!(lang("script.py"), Some("python"));
		assert_eq!(lang("main.go"), Some("go"));
		assert_eq!(lang("Cargo.toml"), Some("toml"));
		assert_eq!(lang("README.md"), Some("markdown"));
		assert_eq!(lang("paper.typ"), Some("typst"));
		assert_eq!(lang("PAPER.TYP"), Some("typst"));
		assert_eq!(lang("init.luau"), Some("luau"));
		assert_eq!(lang("flake.nix"), Some("nix"));
		assert_eq!(lang("mod.cppm"), Some("cpp"));
		assert_eq!(lang("mod.ixx"), Some("cpp"));
		assert_eq!(lang("mod.mxx"), Some("cpp"));
		assert_eq!(lang("mod.ccm"), Some("cpp"));
		assert_eq!(lang("mod.cxxm"), Some("cpp"));
		assert_eq!(lang("src/Program.cs"), Some("csharp"));
		assert_eq!(lang("lib/app.ex"), Some("elixir"));
		assert_eq!(lang("mix.exs"), Some("elixir"));
		assert_eq!(lang("unknown.xyz"), None);
	}

	#[test]
	fn an_unnamed_script_takes_its_interpreter_lines_language_but_a_name_wins() {
		let bash = stencil_textbuf::Rope::from("#!/usr/bin/env bash\necho hi\n");
		assert_eq!(language_id(Path::new("bin/deploy"), Some(&bash), None), Some("shellscript"));
		assert_eq!(language_id(Path::new("notes.txt"), Some(&bash), None), None);
		let python = stencil_textbuf::Rope::from("#!/usr/bin/python3\n");
		assert_eq!(language_id(Path::new("tool.rs"), Some(&python), None), Some("rust"));
		assert_eq!(language_id(Path::new("tool"), Some(&python), None), Some("python"));
	}

	#[test]
	fn configured_extensions_take_precedence_over_builtin_detection() {
		let config: LspConfig = serde_json::from_value(serde_json::json!({
			"enabled": true,
			"servers": {
				"zulu": {"command": "other", "extensions": ["blood"]},
				"Blood": {"command": "blood", "extensions": [".bl", "blood", "rs"], "disabled": true}
			}
		}))
		.unwrap();
		let bash = stencil_textbuf::Rope::from("#!/usr/bin/env bash\n");
		let lang = |p| language_id(Path::new(p), Some(&bash), Some(&config));
		assert_eq!(lang("src/Main.BLOOD"), Some("Blood"));
		assert_eq!(lang("src/main.bl"), Some("Blood"));
		assert_eq!(lang("src/main.rs"), Some("Blood"));
		assert_eq!(lang("src/main.py"), Some("python"));
		assert!(matches!(
			preferred_server(lang("src/main.rs").unwrap(), &config),
			Some(ServerPreference::Disabled)
		));
	}

	#[test]
	fn workspace_root_finds_nearest_marker() {
		let dir = std::env::temp_dir().join(format!("stencil-lsp-root-{}", std::process::id()));
		let nested = dir.join("crates/foo/src");
		let _ = std::fs::create_dir_all(&nested);
		std::fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
		let file = nested.join("lib.rs");
		let root = find_workspace_root(&file, &[], &[], &["Cargo.toml", ".git"]);
		assert_eq!(root, dir);
		let nearer = nested.parent().unwrap();
		std::fs::create_dir(nearer.join(".git")).unwrap();
		assert_eq!(find_workspace_root(&file, &[], &[], &["Cargo.toml", ".git"]), nearer);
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
		let resolved =
			resolve_server("rust", Path::new("/tmp"), &cfg, "".as_ref(), None, &[]).unwrap();
		assert_eq!(resolved.command, exe);
		assert_eq!(resolved.args, vec!["--stdio"]);
	}

	#[cfg(native)]
	#[test]
	fn server_overrides_expand_only_a_leading_home_component() {
		let exe = std::env::current_exe().unwrap();
		let home = exe.parent().unwrap();
		let name = exe.file_name().unwrap().to_str().unwrap();
		let resolve = |program: &str, home: Option<&Path>| {
			let mut cfg = LspConfig { enabled: true, ..LspConfig::default() };
			cfg.servers
				.insert("rust-analyzer".to_owned(), ServerOverride {
					command: Some(program.to_owned()),
					args: Some(vec!["~/literal".to_owned()]),
					..ServerOverride::default()
				});
			resolve_server("rust", Path::new("."), &cfg, "".as_ref(), home, &[])
		};
		let program = format!("~/{name}");
		let resolved = resolve(&program, Some(home)).unwrap();
		assert_eq!(resolved.command, exe);
		assert_eq!(resolved.args, ["~/literal"]);
		assert!(resolve(&program, None).is_err());
		for prefix in [".", "~other", "$HOME"] {
			assert!(resolve(&format!("{prefix}/{name}"), Some(home)).is_err());
		}
		// Use an executable that exists so a join that drops the home
		// would actually launch it (including a drive-qualified path on Windows).
		assert!(resolve(&format!("~/{}", exe.display()), Some(home)).is_err());
		#[cfg(windows)]
		assert_eq!(resolve(&format!(r"~\{name}"), Some(home)).unwrap().command, exe);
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

		let resolve = |lang| resolve_server(lang, Path::new("/tmp"), &cfg, "".as_ref(), None, &zed);
		let rust = resolve("rust").unwrap();
		assert_eq!(rust.command, newest);
		let shell = resolve("shellscript").unwrap();
		assert_eq!(shell.command, bash);
		assert_eq!(shell.args, ["start"]);
		assert!(
			std::env::split_paths(&shell.path).any(|dir| dir == node.parent().unwrap()),
			"an npm server without node on PATH borrows Zed's"
		);
		assert!(resolve("go").is_err());
		let _ = std::fs::remove_dir_all(&data);
	}

	#[cfg(native)]
	#[test]
	fn csharp_workspace_prefers_the_solution_then_the_project() {
		let base = tempfile::tempdir().unwrap();
		let touch = |file: &str| {
			let file = base.path().join(file);
			std::fs::create_dir_all(file.parent().unwrap()).unwrap();
			std::fs::write(&file, "").unwrap();
			file
		};
		touch("repo/.git/HEAD");
		touch("repo/dotnet/App.slnx");
		touch("repo/dotnet/Api/Api.csproj");
		let in_solution = touch("repo/dotnet/Api/Controllers/Home.cs");
		touch("repo/old/Old.sln");
		let in_old_solution = touch("repo/old/Lib/Thing.cs");
		touch("repo/loose/Tool/Tool.csproj");
		let in_project = touch("repo/loose/Tool/src/Program.cs");
		let script = touch("repo/scripts/run.cs");

		let cfg = LspConfig { enabled: true, ..LspConfig::default() };
		let root = |file: &Path| server_group(file, "csharp", &cfg).unwrap();
		let at = |dir: &str| ("csharp-ls".to_owned(), base.path().join(dir));
		assert_eq!(root(&in_solution), at("repo/dotnet"));
		assert_eq!(root(&in_old_solution), at("repo/old"));
		// No solution above: the nearest project, else the repository.
		assert_eq!(root(&in_project), at("repo/loose/Tool"));
		assert_eq!(root(&script), at("repo"));

		// A solution outside the repository is someone else's.
		touch("Stray.sln");
		assert_eq!(root(&script), at("repo"));
		assert_eq!(root(&in_project), at("repo/loose/Tool"));

		// Without a repository the closest solution wins however far up it is.
		touch("unpacked/Tool/Tool.csproj");
		let unpacked = touch("unpacked/Tool/src/Program.cs");
		assert_eq!(root(&unpacked), at(""));
		touch("unpacked/Unpacked.sln");
		assert_eq!(root(&unpacked), at("unpacked"));

		// A custom command roots the same way.
		let mut custom = cfg.clone();
		custom.servers.insert("csharp".to_owned(), ServerOverride {
			command: Some("my-server".to_owned()),
			..ServerOverride::default()
		});
		assert_eq!(
			server_group(&in_solution, "csharp", &custom),
			Some(("custom:csharp".to_owned(), base.path().join("repo/dotnet")))
		);
	}

	#[cfg(native)]
	#[test]
	fn elixir_umbrella_shares_one_workspace() {
		let base = tempfile::tempdir().unwrap();
		let touch = |file: &str| {
			let file = base.path().join(file);
			std::fs::create_dir_all(file.parent().unwrap()).unwrap();
			std::fs::write(&file, "").unwrap();
			file
		};
		touch("repo/.git/HEAD");
		touch("repo/umbrella/mix.exs");
		touch("repo/umbrella/mix.lock");
		touch("repo/umbrella/apps/web/mix.exs");
		touch("repo/umbrella/deps/plug/mix.exs");
		touch("repo/solo/mix.exs");
		let app = touch("repo/umbrella/apps/web/lib/web.ex");
		let dep = touch("repo/umbrella/deps/plug/lib/plug.ex");
		let solo = touch("repo/solo/lib/solo.ex");

		let cfg = LspConfig { enabled: true, ..LspConfig::default() };
		let root = |file: &Path| server_group(file, "elixir", &cfg).unwrap().1;
		assert_eq!(root(&app), base.path().join("repo/umbrella"));
		assert_eq!(root(&dep), base.path().join("repo/umbrella"));
		assert_eq!(root(&solo), base.path().join("repo/solo"));

		// Markers set under the server's name win over its own.
		let mut nearest = cfg.clone();
		nearest
			.servers
			.insert("elixir-ls".to_owned(), ServerOverride {
				root_markers: vec!["mix.exs".to_owned()],
				..ServerOverride::default()
			});
		assert_eq!(
			server_group(&app, "elixir", &nearest).unwrap().1,
			base.path().join("repo/umbrella/apps/web")
		);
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

		let missing = resolve_server("typst", &pkg, &cfg, "".as_ref(), None, &[]).unwrap_err();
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
		let resolved = resolve_server("typst", &pkg, &custom, "".as_ref(), None, &[]).unwrap();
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
		let home = Some(base.path());
		let zed = zed_languages(home, |name| {
			(name == "XDG_DATA_HOME").then(|| base.path().as_os_str().to_owned())
		});
		assert_eq!(zed, vec![work]);
		let cfg = LspConfig { enabled: true, ..LspConfig::default() };

		let resolve = |lang, path| resolve_server(lang, base.path(), &cfg, path, home, &zed).unwrap();
		let from_path = resolve("typst", bin_dir.as_os_str());
		assert_eq!(from_path.name, "tinymist");
		assert_eq!(from_path.command, on_path);
		assert_eq!(from_path.args, vec!["lsp"]);

		let from_zed = resolve("typst", "".as_ref());
		assert_eq!(from_zed.name, "tinymist");
		assert_eq!(from_zed.command, in_zed);
		assert_eq!(from_zed.args, vec!["lsp"]);

		let yaml = resolve("yaml", "".as_ref());
		assert_eq!(yaml.command, zed_npm);
		assert!(
			std::env::split_paths(&yaml.path).any(|dir| dir == zed_node_bin.parent().unwrap()),
			"an npm extension server without node on PATH borrows Zed's"
		);
	}
}
