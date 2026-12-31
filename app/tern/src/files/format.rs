//! External code formatting and minimal-diff application.
//!
//! [`language_id_for_path`] maps file paths to canonical language identifiers.
//! On native targets, [`format_text`] resolves a formatter (from an explicit
//! per-language override or the built-in zero-config `$PATH` registry), runs it
//! over stdin/stdout in the file's directory with a bounded timeout, and
//! returns the formatted output.
//!
//! [`FormatProvider`] and [`format_with_fallback`] expose a clean hook so an
//! LSP formatter can run first and fall back to external formatters when
//! unavailable.
//!
//! [`minimal_diff`] and [`minimal_selection_diff`] turn formatted output into a
//! minimal line-level [`ChangeSet`] via [`super::diff::line_changes`], keeping
//! cursors, selections, folds, scroll anchors and undo history intact.

use std::{ops::Range, path::Path};

use stencil_textbuf::{ChangeSet, Rope};
use thiserror::Error;

/// Which backend produced formatted text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FormatterBackend {
	/// Language Server Protocol formatting (`textDocument/formatting`).
	Lsp,
	/// External CLI formatter invoked over stdin/stdout.
	#[default]
	External,
}

/// Successful formatting result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatResult {
	/// The formatted text.
	pub text:      String,
	/// Human-readable formatter name (e.g. `"rustfmt"`, `"prettier"`).
	pub formatter: String,
	/// Backend that produced the output.
	pub backend:   FormatterBackend,
}

/// Why formatting could not run or failed.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum FormatError {
	/// No built-in or configured formatter matches this file type.
	#[error("no formatter configured for {0}")]
	NoFormatter(String),
	/// The formatter binary was not found on `$PATH`.
	#[error("formatter not found on PATH: {0}")]
	NotFound(String),
	/// The formatter exited with an error or invalid output.
	#[error("{formatter} failed: {message}")]
	Failed {
		/// Name of the formatter that failed.
		formatter: String,
		/// Error output or exit status description.
		message:   String,
	},
	/// The formatter exceeded its execution time limit.
	#[error("{formatter} timed out")]
	TimedOut {
		/// Name of the formatter that timed out.
		formatter: String,
	},
	/// Formatting is not supported on this target.
	#[error("formatting is not available on this host")]
	Unsupported,
}

/// Canonical language identifier inferred from a file's path/extension.
pub fn language_id_for_path(path: &str) -> Option<&'static str> {
	use stencil_filetype::FileType as T;
	match T::from_path(Path::new(path))?.syntax() {
		T::Rust => Some("rust"),
		T::TypeScript | T::Tsx => Some("typescript"),
		T::JavaScript | T::Jsx => Some("javascript"),
		T::Json | T::Jsonc => Some("json"),
		T::Css | T::Scss | T::Less => Some("css"),
		T::Html => Some("html"),
		T::Markdown | T::Mdx => Some("markdown"),
		T::Yaml => Some("yaml"),
		T::Go => Some("go"),
		T::Python => Some("python"),
		T::C => Some("c"),
		T::Cpp => Some("cpp"),
		T::Shell | T::Bash | T::Zsh => Some("shell"),
		T::Toml => Some("toml"),
		T::Nix => Some("nix"),
		T::Lua | T::Luau => Some("lua"),
		T::Zig => Some("zig"),
		_ => None,
	}
}

/// Looks up a configured formatter override for `path` in `overrides` (checking
/// canonical language id first, then raw lowercase extension).
pub fn override_for_path<'a>(
	path: &str,
	overrides: &'a std::collections::BTreeMap<String, String>,
) -> Option<&'a str> {
	if let Some(lang) = language_id_for_path(path)
		&& let Some(cmd) = overrides.get(lang).filter(|c| !c.trim().is_empty())
	{
		return Some(cmd.as_str());
	}
	let ext = path
		.rsplit(['/', '\\'])
		.next()
		.and_then(|n| n.rsplit_once('.'))
		.map(|(_, e)| e.to_ascii_lowercase())?;
	overrides
		.get(&ext)
		.filter(|c| !c.trim().is_empty())
		.map(String::as_str)
}

/// Computes a minimal line-level [`ChangeSet`] turning `old` into `formatted`.
///
/// Returns an empty `ChangeSet` when the texts are already identical.
pub fn minimal_diff(old: &Rope, formatted: &str) -> ChangeSet {
	let new_rope = Rope::from(formatted);
	super::diff::line_changes(old, &new_rope)
}

/// Computes a minimal [`ChangeSet`] replacing `selection` in `old` with
/// `formatted_slice`, leaving all bytes outside `selection` untouched.
pub fn minimal_selection_diff(
	old: &Rope,
	selection: Range<usize>,
	formatted_slice: &str,
) -> ChangeSet {
	let start = selection.start.min(old.len());
	let end = selection.end.min(old.len()).max(start);
	let mut slice_text = String::with_capacity(end - start);
	for chunk in old.chunks_in(start..end) {
		slice_text.push_str(chunk);
	}
	if slice_text == formatted_slice {
		return ChangeSet::new(old.len());
	}
	let local =
		super::diff::line_changes(&Rope::from(slice_text.as_str()), &Rope::from(formatted_slice));
	let mut builder = ChangeSet::builder(old.len());
	for edit in local.edits() {
		builder.replace(start + edit.range.start..start + edit.range.end, edit.text.clone());
	}
	builder.finish()
}

/// Pluggable formatter provider (LSP or external CLI).
#[cfg(native)]
pub trait FormatProvider: Send + Sync {
	/// Which backend this provider uses.
	fn backend(&self) -> FormatterBackend;

	/// Attempts to format `text` for `path`. Returning `Ok(None)` signals that
	/// this provider does not handle `path` and the caller may fall back.
	fn format(
		&self,
		path: &Path,
		text: &str,
		selection: Option<Range<usize>>,
	) -> Result<Option<FormatResult>, FormatError>;
}

#[cfg(native)]
pub use native::{
	DEFAULT_TIMEOUT, ExternalFormatProvider, FormatterSpec, detect_formatter, format_text,
	format_with_fallback, parse_command_line,
};

#[cfg(native)]
mod native {
	use std::{
		io::{Read, Write},
		ops::Range,
		path::{Path, PathBuf},
		process::{Command, Stdio},
		time::{Duration, Instant},
	};

	use super::{FormatError, FormatProvider, FormatResult, FormatterBackend, language_id_for_path};

	/// Default execution timeout for an external formatter process.
	pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

	/// A resolved external formatter command ready to run.
	#[derive(Clone, Debug, PartialEq, Eq)]
	pub struct FormatterSpec {
		/// Display name (e.g. `"rustfmt"`).
		pub name:    String,
		/// Executable name or path.
		pub program: String,
		/// Command-line arguments.
		pub args:    Vec<String>,
	}

	/// External CLI formatter provider backed by [`detect_formatter`] and
	/// optional per-language overrides.
	#[derive(Clone, Debug, Default)]
	pub struct ExternalFormatProvider {
		/// Optional explicit command line override for this format request.
		pub command_override: Option<String>,
		/// Timeout per formatting invocation.
		pub timeout:          Option<Duration>,
	}

	impl FormatProvider for ExternalFormatProvider {
		fn backend(&self) -> FormatterBackend {
			FormatterBackend::External
		}

		fn format(
			&self,
			path: &Path,
			text: &str,
			selection: Option<Range<usize>>,
		) -> Result<Option<FormatResult>, FormatError> {
			let timeout = self.timeout.unwrap_or(DEFAULT_TIMEOUT);
			let res = format_text(path, text, selection, self.command_override.as_deref(), timeout)?;
			Ok(Some(res))
		}
	}

	/// Formats `text`, preferring `primary` (e.g. an LSP formatter) and falling
	/// back cleanly to external formatters when `primary` is `None` or declines.
	pub fn format_with_fallback(
		primary: Option<&dyn FormatProvider>,
		path: &Path,
		text: &str,
		selection: Option<Range<usize>>,
		command_override: Option<&str>,
	) -> Result<FormatResult, FormatError> {
		if let Some(provider) = primary {
			match provider.format(path, text, selection.clone()) {
				Ok(Some(result)) => return Ok(result),
				Ok(None) => {},
				Err(error) => {
					tracing::debug!(
						path = %path.display(),
						backend = ?provider.backend(),
						%error,
						"primary formatter unavailable; falling back to external formatter"
					);
				},
			}
		}
		format_text(path, text, selection, command_override, DEFAULT_TIMEOUT)
	}

	/// Formats `text` (or `selection` within `text`) for `path` using either
	/// `command_override` or the zero-config `$PATH` registry.
	pub fn format_text(
		path: &Path,
		text: &str,
		selection: Option<Range<usize>>,
		command_override: Option<&str>,
		timeout: Duration,
	) -> Result<FormatResult, FormatError> {
		let _span = tracing::debug_span!("format_text", path = %path.display()).entered();
		let spec = if let Some(cmd) = command_override.filter(|c| !c.trim().is_empty()) {
			spec_from_override(cmd, path)?
		} else {
			detect_formatter(path)?
		};
		let input = match &selection {
			Some(range) => {
				let start = range.start.min(text.len());
				let end = range.end.min(text.len()).max(start);
				let Some(slice) = text.get(start..end) else {
					return Err(FormatError::Failed {
						formatter: spec.name,
						message:   "selection is not on UTF-8 character boundaries".to_owned(),
					});
				};
				slice
			},
			None => text,
		};
		let formatted = run_formatter(&spec, path, input, timeout)?;
		Ok(FormatResult {
			text:      formatted,
			formatter: spec.name,
			backend:   FormatterBackend::External,
		})
	}

	/// Resolves the best available built-in formatter on `$PATH` for `path`.
	pub fn detect_formatter(path: &Path) -> Result<FormatterSpec, FormatError> {
		let path_str = path.to_string_lossy();
		let Some(lang) = language_id_for_path(&path_str) else {
			let label = path
				.extension()
				.and_then(|e| e.to_str())
				.unwrap_or("this file");
			return Err(FormatError::NoFormatter(label.to_owned()));
		};
		let filename = path_str.into_owned();
		let candidates: Vec<FormatterSpec> = match lang {
			"rust" => {
				let edition = detect_rust_edition(path).unwrap_or("2024");
				vec![FormatterSpec {
					name:    String::from("rustfmt"),
					program: String::from("rustfmt"),
					args:    vec![
						String::from("--emit"),
						String::from("stdout"),
						String::from("--edition"),
						String::from(edition),
					],
				}]
			},
			"javascript" | "typescript" | "json" | "css" => {
				let biome = FormatterSpec {
					name:    String::from("biome"),
					program: String::from("biome"),
					args:    vec![
						String::from("format"),
						String::from("--stdin-file-path"),
						filename.clone(),
					],
				};
				let prettier = FormatterSpec {
					name:    String::from("prettier"),
					program: String::from("prettier"),
					args:    vec![String::from("--stdin-filepath"), filename],
				};
				if has_ancestor_file(path, &["biome.json", "biome.jsonc"]) {
					vec![biome, prettier]
				} else {
					vec![prettier, biome]
				}
			},
			"html" | "markdown" | "yaml" => vec![FormatterSpec {
				name:    String::from("prettier"),
				program: String::from("prettier"),
				args:    vec![String::from("--stdin-filepath"), filename],
			}],
			"go" => vec![FormatterSpec {
				name:    String::from("gofmt"),
				program: String::from("gofmt"),
				args:    Vec::new(),
			}],
			"python" => vec![
				FormatterSpec {
					name:    String::from("ruff"),
					program: String::from("ruff"),
					args:    vec![
						String::from("format"),
						String::from("--stdin-filename"),
						filename.clone(),
						String::from("-"),
					],
				},
				FormatterSpec {
					name:    String::from("black"),
					program: String::from("black"),
					args:    vec![String::from("--stdin-filename"), filename, String::from("-")],
				},
			],
			"c" | "cpp" => vec![FormatterSpec {
				name:    String::from("clang-format"),
				program: String::from("clang-format"),
				args:    vec![format!("--assume-filename={filename}")],
			}],
			"shell" => vec![FormatterSpec {
				name:    String::from("shfmt"),
				program: String::from("shfmt"),
				args:    vec![String::from("-filename"), filename],
			}],
			"toml" => vec![FormatterSpec {
				name:    String::from("taplo"),
				program: String::from("taplo"),
				args:    vec![
					String::from("fmt"),
					String::from("--stdin-filepath"),
					filename,
					String::from("-"),
				],
			}],
			"nix" => vec![FormatterSpec {
				name:    String::from("nixfmt"),
				program: String::from("nixfmt"),
				args:    Vec::new(),
			}],
			"lua" => vec![FormatterSpec {
				name:    String::from("stylua"),
				program: String::from("stylua"),
				args:    vec![String::from("--stdin-filepath"), filename, String::from("-")],
			}],
			"zig" => vec![FormatterSpec {
				name:    String::from("zig fmt"),
				program: String::from("zig"),
				args:    vec![String::from("fmt"), String::from("--stdin")],
			}],
			other => return Err(FormatError::NoFormatter(other.to_owned())),
		};

		for spec in &candidates {
			if find_on_path(&spec.program).is_some() {
				return Ok(spec.clone());
			}
		}
		let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
		Err(FormatError::NotFound(names.join(" or ")))
	}

	/// Parses a user-configured formatter command line, substituting `{path}`.
	pub fn parse_command_line(cmd: &str, path: &Path) -> Vec<String> {
		let path_str = path.to_string_lossy();
		let mut parts = Vec::new();
		let mut current = String::new();
		let mut quote: Option<char> = None;
		let mut chars = cmd.chars().peekable();
		while let Some(ch) = chars.next() {
			if let Some(q) = quote {
				if ch == '\\'
					&& q == '"'
					&& let Some(&next) = chars.peek()
				{
					current.push(next);
					chars.next();
				} else if ch == q {
					quote = None;
				} else {
					current.push(ch);
				}
			} else if ch == '\'' || ch == '"' {
				quote = Some(ch);
			} else if ch.is_whitespace() {
				if !current.is_empty() {
					parts.push(current.replace("{path}", &path_str));
					current.clear();
				}
			} else {
				current.push(ch);
			}
		}
		if !current.is_empty() {
			parts.push(current.replace("{path}", &path_str));
		}
		parts
	}

	fn spec_from_override(cmd: &str, path: &Path) -> Result<FormatterSpec, FormatError> {
		let mut parts = parse_command_line(cmd, path);
		if parts.is_empty() {
			return Err(FormatError::NoFormatter(String::from("empty command")));
		}
		let program = parts.remove(0);
		let name = Path::new(&program)
			.file_name()
			.and_then(|n| n.to_str())
			.unwrap_or(&program)
			.to_owned();
		Ok(FormatterSpec { name, program, args: parts })
	}

	fn run_formatter(
		spec: &FormatterSpec,
		path: &Path,
		input: &str,
		timeout: Duration,
	) -> Result<String, FormatError> {
		let mut cmd = Command::new(&spec.program);
		cmd.args(&spec.args)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped());
		if let Some(dir) = path
			.parent()
			.filter(|d| !d.as_os_str().is_empty() && d.is_dir())
		{
			cmd.current_dir(dir);
		}
		stencil_os::console::windowless(&mut cmd);
		let mut child = cmd.spawn().map_err(|err| {
			if err.kind() == std::io::ErrorKind::NotFound {
				FormatError::NotFound(spec.program.clone())
			} else {
				FormatError::Failed { formatter: spec.name.clone(), message: err.to_string() }
			}
		})?;

		// Feed stdin and drain stdout/stderr concurrently on short-lived helper
		// threads so large files never deadlock OS pipe buffers.
		let mut stdin = child.stdin.take();
		let mut stdout = child.stdout.take();
		let mut stderr = child.stderr.take();
		let payload = input.as_bytes().to_vec();

		let write_thread = stencil_thread::Builder::new("fmt-stdin", stencil_thread::Qos::User)
			.spawn(move || {
				if let Some(mut s) = stdin.take() {
					let _ = s.write_all(&payload);
				}
			})
			.ok();

		let (out_tx, out_rx) = flume::bounded(1);
		let _ =
			stencil_thread::Builder::new("fmt-stdout", stencil_thread::Qos::User).spawn(move || {
				let mut buf = Vec::new();
				if let Some(mut s) = stdout.take() {
					let _ = s.read_to_end(&mut buf);
				}
				let _ = out_tx.send(buf);
			});

		let (err_tx, err_rx) = flume::bounded(1);
		let _ =
			stencil_thread::Builder::new("fmt-stderr", stencil_thread::Qos::User).spawn(move || {
				let mut buf = Vec::new();
				if let Some(mut s) = stderr.take() {
					let _ = s.read_to_end(&mut buf);
				}
				let _ = err_tx.send(buf);
			});

		let deadline = Instant::now() + timeout;
		let status = loop {
			match child.try_wait() {
				Ok(Some(status)) => break status,
				Ok(None) => {
					if Instant::now() >= deadline {
						let _ = child.kill();
						let _ = child.wait();
						return Err(FormatError::TimedOut { formatter: spec.name.clone() });
					}
					std::thread::sleep(Duration::from_millis(10));
				},
				Err(err) => {
					return Err(FormatError::Failed {
						formatter: spec.name.clone(),
						message:   err.to_string(),
					});
				},
			}
		};

		if let Some(handle) = write_thread {
			let _ = handle.join();
		}
		let stdout_bytes = out_rx
			.recv_timeout(Duration::from_secs(2))
			.unwrap_or_default();
		let stderr_bytes = err_rx
			.recv_timeout(Duration::from_secs(2))
			.unwrap_or_default();

		if !status.success() {
			let stderr_msg = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
			let message = if stderr_msg.is_empty() {
				format!("exited with status {status}")
			} else {
				stderr_msg
			};
			return Err(FormatError::Failed { formatter: spec.name.clone(), message });
		}

		String::from_utf8(stdout_bytes).map_err(|err| FormatError::Failed {
			formatter: spec.name.clone(),
			message:   format!("formatter emitted non-UTF-8 output: {err}"),
		})
	}

	/// Checks whether `program` exists on `$PATH` (or as a direct executable
	/// path).
	fn find_on_path(program: &str) -> Option<PathBuf> {
		let candidate = Path::new(program);
		if candidate.components().count() > 1 {
			return candidate.is_file().then(|| candidate.to_path_buf());
		}
		let path_var = std::env::var_os("PATH")?;
		for dir in std::env::split_paths(&path_var) {
			let full = dir.join(program);
			if is_executable(&full) {
				return Some(full);
			}
			#[cfg(windows)]
			{
				for ext in ["exe", "cmd", "bat"] {
					let with_ext = dir.join(format!("{program}.{ext}"));
					if is_executable(&with_ext) {
						return Some(with_ext);
					}
				}
			}
		}
		None
	}

	fn is_executable(path: &Path) -> bool {
		let Ok(meta) = std::fs::metadata(path) else {
			return false;
		};
		if !meta.is_file() {
			return false;
		}
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			meta.permissions().mode() & 0o111 != 0
		}
		#[cfg(not(unix))]
		{
			true
		}
	}

	fn has_ancestor_file(path: &Path, names: &[&str]) -> bool {
		for dir in path.ancestors().skip(1) {
			for name in names {
				if dir.join(name).is_file() {
					return true;
				}
			}
		}
		false
	}

	fn detect_rust_edition(path: &Path) -> Option<&'static str> {
		for dir in path.ancestors().skip(1) {
			let manifest = dir.join("Cargo.toml");
			if let Ok(content) = std::fs::read_to_string(&manifest) {
				for line in content.lines() {
					let trimmed = line.trim();
					if let Some(rest) = trimmed.strip_prefix("edition")
						&& let Some((_, val)) = rest.split_once('=')
					{
						let v = val.trim().trim_matches(['"', '\'']);
						return match v {
							"2015" => Some("2015"),
							"2018" => Some("2018"),
							"2021" => Some("2021"),
							"2024" => Some("2024"),
							_ => None,
						};
					}
				}
			}
		}
		None
	}
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;

	use stencil_textbuf::{Bias, Rope};

	use super::*;

	#[test]
	fn maps_extensions_and_overrides_cleanly() {
		assert_eq!(language_id_for_path("/repo/src/lib.rs"), Some("rust"));
		assert_eq!(language_id_for_path("/repo/app.tsx"), Some("typescript"));
		assert_eq!(language_id_for_path("/repo/script.py"), Some("python"));
		assert_eq!(language_id_for_path("/repo/main.go"), Some("go"));
		assert_eq!(language_id_for_path("/repo/Cargo.toml"), Some("toml"));
		assert_eq!(language_id_for_path("/repo/.prettierrc"), Some("json"));
		assert_eq!(language_id_for_path("/repo/bun.lock"), Some("json"));
		assert_eq!(language_id_for_path("/repo/.zshrc"), Some("shell"));
		assert_eq!(language_id_for_path("/repo/flake.nix"), Some("nix"));
		assert_eq!(language_id_for_path("/repo/init.lua"), Some("lua"));
		assert_eq!(language_id_for_path("/repo/main.zig"), Some("zig"));
		assert_eq!(language_id_for_path("/repo/README.unknown"), None);

		let mut map = BTreeMap::new();
		map.insert(String::from("rust"), String::from("rustfmt --edition 2024"));
		map.insert(String::from("tsx"), String::from("biome format --stdin-file-path {path}"));
		assert_eq!(override_for_path("/a/b.rs", &map), Some("rustfmt --edition 2024"));
		assert_eq!(
			override_for_path("/a/c.tsx", &map),
			Some("biome format --stdin-file-path {path}")
		);
	}

	#[test]
	fn minimal_diff_preserves_untouched_cursor_positions_and_selection_edits() {
		let original = "fn alpha() {\n    let x=1;\n}\n\nfn beta() {\n    let keep = 42;\n}\n";
		let formatted = "fn alpha() {\n    let x = 1;\n}\n\nfn beta() {\n    let keep = 42;\n}\n";
		let rope = Rope::from(original);
		let changes = minimal_diff(&rope, formatted);
		assert_eq!(changes.edits().len(), 1, "only the changed line is edited");

		let keep_at = original.find("keep").expect("keep");
		let mapped = changes.map(keep_at, Bias::After);
		let mut applied = rope.clone();
		changes.apply(&mut applied);
		assert_eq!(applied, formatted);
		assert_eq!(&applied.to_string()[mapped..mapped + 4], "keep");

		// Identical text yields an empty changeset (no undo entry needed).
		assert!(minimal_diff(&rope, original).is_empty());

		// Selection formatting only edits inside the chosen range.
		let sel_start = original.find("let x=1;").expect("x=1");
		let sel_end = sel_start + "let x=1;".len();
		let sel_changes = minimal_selection_diff(&rope, sel_start..sel_end, "let x = 1;");
		let mut sel_applied = rope.clone();
		sel_changes.apply(&mut sel_applied);
		assert_eq!(sel_applied, formatted);
	}

	#[cfg(all(native, unix))]
	#[test]
	fn custom_formatter_command_formats_stdin_and_respects_lsp_fallback() {
		let dir = tempfile::tempdir().expect("tempdir");
		let file = dir.path().join("demo.txt");
		std::fs::write(&file, "hello world\n").expect("write");
		// Use `/usr/bin/tr` as a deterministic external formatter.
		let res = format_text(&file, "hello world\n", None, Some("tr a-z A-Z"), DEFAULT_TIMEOUT)
			.expect("format");
		assert_eq!(res.text, "HELLO WORLD\n");
		assert_eq!(res.backend, FormatterBackend::External);

		// Fallback provider: primary returns Ok(None) -> falls back to external.
		struct NoopLsp;
		impl FormatProvider for NoopLsp {
			fn backend(&self) -> FormatterBackend {
				FormatterBackend::Lsp
			}

			fn format(
				&self,
				_path: &Path,
				_text: &str,
				_selection: Option<Range<usize>>,
			) -> Result<Option<FormatResult>, FormatError> {
				Ok(None)
			}
		}
		let res2 = format_with_fallback(Some(&NoopLsp), &file, "abc\n", None, Some("tr a-z A-Z"))
			.expect("fallback");
		assert_eq!(res2.text, "ABC\n");
		assert_eq!(res2.backend, FormatterBackend::External);
	}

	#[cfg(native)]
	#[test]
	fn format_text_rejects_non_char_boundary_selection() {
		for range in [1..2, 0..1] {
			let err =
				format_text(Path::new("a.rs"), "é", Some(range), Some("custom-fmt"), DEFAULT_TIMEOUT)
					.expect_err("mid-UTF-8 selection must be rejected");
			assert!(
				matches!(err, FormatError::Failed { ref message, .. } if message.contains("UTF-8")),
				"unexpected error: {err:?}"
			);
		}
	}
}
