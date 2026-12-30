//! Per-language file settings, `.editorconfig` resolution, and editor visual
//! polish preferences (line number modes, whitespace rendering, column rulers).

use std::path::Path;

use serde::{Deserialize, Serialize};
use stencil_code::{LineNumberMode, WhitespaceMode, WrapIndent};
use stencil_editor::GitChanges;
use stencil_textbuf::encoding::Indent;

use super::FileSettings;

/// Serializable line-number display mode (mirrors
/// [`stencil_code::LineNumberMode`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineNumberSetting {
	/// No line numbers.
	Off,
	/// 1-based absolute line numbers.
	#[default]
	Absolute,
	/// Distance from the primary caret's line.
	Relative,
	/// Absolute line number on the caret's line; relative distances elsewhere.
	Hybrid,
}

impl LineNumberSetting {
	/// Cycles `Absolute -> Relative -> Hybrid -> Off -> Absolute`.
	#[must_use]
	pub const fn cycle(self) -> Self {
		match self {
			Self::Absolute => Self::Relative,
			Self::Relative => Self::Hybrid,
			Self::Hybrid => Self::Off,
			Self::Off => Self::Absolute,
		}
	}

	/// Whether line numbers are shown in the gutter.
	#[must_use]
	pub const fn is_on(self) -> bool {
		!matches!(self, Self::Off)
	}

	/// Human-readable label for toasts and status feedback.
	#[must_use]
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!(match self {
			Self::Off => "prefs.files.line_number_off",
			Self::Absolute => "prefs.files.line_number_absolute",
			Self::Relative => "prefs.files.line_number_relative",
			Self::Hybrid => "prefs.files.line_number_hybrid",
		})
	}
}

impl From<LineNumberSetting> for LineNumberMode {
	fn from(value: LineNumberSetting) -> Self {
		match value {
			LineNumberSetting::Off => Self::Off,
			LineNumberSetting::Absolute => Self::Absolute,
			LineNumberSetting::Relative => Self::Relative,
			LineNumberSetting::Hybrid => Self::Hybrid,
		}
	}
}

/// How the file editor indents soft-wrapped rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WrapIndentSetting {
	/// Align with the left edge of the text area.
	None,
	/// Match the line's leading whitespace.
	Same,
	/// Add two columns to the line's indent where there is room.
	#[default]
	Indent,
}

impl From<WrapIndentSetting> for WrapIndent {
	fn from(value: WrapIndentSetting) -> Self {
		match value {
			WrapIndentSetting::None => Self::None,
			WrapIndentSetting::Same => Self::Same,
			WrapIndentSetting::Indent => Self::Indent,
		}
	}
}

/// Serializable whitespace rendering mode (mirrors
/// [`stencil_code::WhitespaceMode`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhitespaceSetting {
	/// Never render whitespace dots/arrows.
	None,
	/// Render whitespace inside selections.
	#[default]
	Selection,
	/// Render leading, trailing, and multi-space runs.
	Boundary,
	/// Render only trailing whitespace.
	Trailing,
	/// Render all spaces and tabs.
	All,
}

impl WhitespaceSetting {
	/// Cycles `None -> Selection -> Boundary -> Trailing -> All -> None`.
	#[must_use]
	pub const fn cycle(self) -> Self {
		match self {
			Self::None => Self::Selection,
			Self::Selection => Self::Boundary,
			Self::Boundary => Self::Trailing,
			Self::Trailing => Self::All,
			Self::All => Self::None,
		}
	}

	/// Human-readable label for toasts and status feedback.
	#[must_use]
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!(match self {
			Self::None => "prefs.files.whitespace_none",
			Self::Selection => "prefs.files.whitespace_selection",
			Self::Boundary => "prefs.files.whitespace_boundary",
			Self::Trailing => "prefs.files.whitespace_trailing",
			Self::All => "prefs.files.whitespace_all",
		})
	}
}

impl From<WhitespaceSetting> for WhitespaceMode {
	fn from(value: WhitespaceSetting) -> Self {
		match value {
			WhitespaceSetting::None => Self::None,
			WhitespaceSetting::Selection => Self::Selection,
			WhitespaceSetting::Boundary => Self::Boundary,
			WhitespaceSetting::Trailing => Self::Trailing,
			WhitespaceSetting::All => Self::All,
		}
	}
}

/// Serializable git change display in file editors (mirrors [`GitChanges`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitChangesSetting {
	/// Line and word highlights, with the old lines between.
	#[default]
	Full,
	/// Markers in the gutter alone.
	Gutter,
	/// No sign of git changes.
	Off,
}

impl GitChangesSetting {
	/// Human-readable label for Settings and toasts.
	#[must_use]
	pub fn label(self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!(match self {
			Self::Full => "prefs.files.git_changes_full",
			Self::Gutter => "prefs.files.git_changes_gutter",
			Self::Off => "prefs.files.git_changes_off",
		})
	}
}

impl From<GitChangesSetting> for GitChanges {
	fn from(value: GitChangesSetting) -> Self {
		match value {
			GitChangesSetting::Full => Self::Full,
			GitChangesSetting::Gutter => Self::Gutter,
			GitChangesSetting::Off => Self::Off,
		}
	}
}

/// Serializable indentation style override for per-language settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndentSetting {
	/// Hard tab characters (`\t`).
	Tabs,
	/// Spaces of the given width.
	Spaces(u8),
}

impl From<IndentSetting> for Indent {
	fn from(value: IndentSetting) -> Self {
		match value {
			IndentSetting::Tabs => Self::Tabs,
			IndentSetting::Spaces(n) => Self::Spaces(n.clamp(1, 16)),
		}
	}
}

/// Per-language overrides under `files.languages` (keyed by language name or
/// file extension, matched ASCII case-insensitively, e.g. `"rust"`, `"python"`,
/// `"markdown"`, `"go"`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LanguageSettings {
	/// Cells per tab stop.
	pub tab_width:         Option<u8>,
	/// Indentation style (tabs or N spaces).
	pub indent:            Option<IndentSetting>,
	/// Soft-wrap override for this language.
	pub wrap:              Option<bool>,
	/// Column rulers / wrap guides override (e.g. `[80]` or `[100]`).
	pub rulers:            Option<Vec<u32>>,
	/// Programming font ligatures override.
	pub font_ligatures:    Option<bool>,
	/// Whitespace rendering mode override.
	pub render_whitespace: Option<WhitespaceSetting>,
	/// Line number display mode override.
	pub line_numbers:      Option<LineNumberSetting>,
}

/// Effective `.editorconfig` properties discovered for a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorConfigOverrides {
	/// `tab_width` (or `indent_size` when numeric).
	pub tab_width:       Option<u8>,
	/// `indent_style` + `indent_size`.
	pub indent:          Option<IndentSetting>,
	/// `max_line_length` (when numeric, mapped to a column ruler).
	pub max_line_length: Option<u32>,
}

impl EditorConfigOverrides {
	/// Walks parent directories of `path` (stopping at `root = true`) and
	/// collects `.editorconfig` overrides matching `path`. Reads a file per
	/// directory, which can block for as long as a disk takes to answer: never
	/// call it on the window thread.
	#[cfg(native)]
	#[must_use]
	pub fn for_path(path: &Path) -> Option<Self> {
		let mut configs = Vec::new();
		let mut dir = path.parent();
		while let Some(d) = dir {
			let ec = d.join(".editorconfig");
			if let Ok(text) = std::fs::read_to_string(&ec) {
				let (is_root, parsed) = parse_editorconfig(path, &text);
				configs.push(parsed);
				if is_root {
					break;
				}
			}
			dir = d.parent();
		}
		if configs.is_empty() {
			return None;
		}
		// Outer configs apply first; closer configs override them.
		let mut merged = Self::default();
		for cfg in configs.into_iter().rev() {
			if cfg.tab_width.is_some() {
				merged.tab_width = cfg.tab_width;
			}
			if cfg.indent.is_some() {
				merged.indent = cfg.indent;
			}
			if cfg.max_line_length.is_some() {
				merged.max_line_length = cfg.max_line_length;
			}
		}
		(merged.tab_width.is_some() || merged.indent.is_some() || merged.max_line_length.is_some())
			.then_some(merged)
	}
}

/// Parses one `.editorconfig` file's contents against `path`, returning
/// `(is_root, overrides)`.
#[must_use]
pub fn parse_editorconfig(path: &Path, content: &str) -> (bool, EditorConfigOverrides) {
	let file_name = path
		.file_name()
		.and_then(|n| n.to_str())
		.unwrap_or_default();
	let path_str = path.to_string_lossy().replace('\\', "/");

	let mut is_root = false;
	let mut in_section = false;
	let mut section_matches = false;
	let mut indent_style: Option<&str> = None;
	let mut indent_size: Option<u8> = None;
	let mut indent_size_tab = false;
	let mut tab_width: Option<u8> = None;
	let mut max_line_length: Option<u32> = None;

	for raw in content.lines() {
		let line = raw.trim();
		if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
			continue;
		}
		if line.starts_with('[') && line.ends_with(']') {
			in_section = true;
			let pat = &line[1..line.len() - 1];
			section_matches = editorconfig_glob_matches(pat, file_name, &path_str);
			continue;
		}
		let Some((k, v)) = line.split_once('=') else {
			continue;
		};
		let key = k.trim().to_ascii_lowercase();
		let val = v.trim().to_ascii_lowercase();
		if !in_section {
			if key == "root" && val == "true" {
				is_root = true;
			}
			continue;
		}
		if !section_matches {
			continue;
		}
		match key.as_str() {
			"indent_style" => match val.as_str() {
				"tab" => indent_style = Some("tab"),
				"space" => indent_style = Some("space"),
				"unset" => indent_style = None,
				_ => {},
			},
			"indent_size" => {
				if val == "tab" {
					indent_size_tab = true;
					indent_size = None;
				} else if val == "unset" {
					indent_size_tab = false;
					indent_size = None;
				} else if let Ok(n) = val.parse::<u8>()
					&& n >= 1
				{
					indent_size_tab = false;
					indent_size = Some(n.clamp(1, 16));
				}
			},
			"tab_width" => {
				if val == "unset" {
					tab_width = None;
				} else if let Ok(n) = val.parse::<u8>()
					&& n >= 1
				{
					tab_width = Some(n.clamp(1, 16));
				}
			},
			"max_line_length" => {
				if val == "off" || val == "unset" {
					max_line_length = None;
				} else if let Ok(n) = val.parse::<u32>()
					&& n >= 1
				{
					max_line_length = Some(n);
				}
			},
			_ => {},
		}
	}

	let eff_tab = tab_width.or(indent_size);
	let eff_indent = match indent_style {
		Some("tab") => Some(IndentSetting::Tabs),
		Some("space") => {
			let width = if indent_size_tab {
				tab_width.unwrap_or(4)
			} else {
				indent_size.or(tab_width).unwrap_or(4)
			};
			Some(IndentSetting::Spaces(width))
		},
		_ => indent_size.map(IndentSetting::Spaces),
	};
	(is_root, EditorConfigOverrides { tab_width: eff_tab, indent: eff_indent, max_line_length })
}

/// Minimal `.editorconfig` section glob matcher supporting `*`, `?`, `{a,b}`,
/// and path separators.
fn editorconfig_glob_matches(pattern: &str, file_name: &str, full_path: &str) -> bool {
	// Expand a single `{a,b,c}` brace group if present.
	if let (Some(open), Some(close)) = (pattern.find('{'), pattern.find('}'))
		&& open < close
	{
		let prefix = &pattern[..open];
		let suffix = &pattern[close + 1..];
		return pattern[open + 1..close].split(',').any(|alt| {
			editorconfig_glob_matches(&format!("{prefix}{alt}{suffix}"), file_name, full_path)
		});
	}
	if pattern.contains('/') {
		let pat = pattern.trim_start_matches('/');
		glob_match(pat, full_path) || glob_match(&format!("*{pat}"), full_path)
	} else {
		glob_match(pattern, file_name)
	}
}

fn glob_match(pat: &str, text: &str) -> bool {
	let p = pat.as_bytes();
	let t = text.as_bytes();
	let (mut pi, mut ti) = (0usize, 0usize);
	let mut star_p = None;
	let mut star_t = 0usize;
	while ti < t.len() {
		if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
			pi += 1;
			ti += 1;
		} else if pi < p.len() && p[pi] == b'*' {
			star_p = Some(pi);
			pi += 1;
			star_t = ti;
		} else if let Some(sp) = star_p {
			pi = sp + 1;
			star_t += 1;
			ti = star_t;
		} else {
			return false;
		}
	}
	while pi < p.len() && p[pi] == b'*' {
		pi += 1;
	}
	pi == p.len()
}

/// Effective editor settings resolved for a specific file with precedence:
/// `.editorconfig` > per-language override (`files.languages`) > global
/// `files.*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFileSettings {
	/// Effective tab width (1..=16).
	pub tab_width:         u8,
	/// Explicit indentation override (from `.editorconfig` or language override;
	/// `None` lets file content detection stand).
	pub indent:            Option<Indent>,
	/// Effective soft wrap flag.
	pub wrap:              bool,
	/// Effective column rulers (display columns).
	pub rulers:            Vec<u32>,
	/// Effective font ligatures flag.
	pub font_ligatures:    bool,
	/// Effective whitespace rendering mode.
	pub render_whitespace: WhitespaceMode,
	/// Effective line number display mode.
	pub line_numbers:      LineNumberMode,
}

impl FileSettings {
	/// Automatic math delimiter conversion while typing in Markdown.
	#[must_use]
	pub const fn math_input(&self) -> stencil_markdown::edit::rules::MathInput {
		stencil_markdown::edit::rules::MathInput {
			enabled:            self.math_input,
			single_dollar:      self.math_single_dollar,
			double_dollar:      self.math_double_dollar,
			backslash_parens:   self.math_backslash_parens,
			backslash_brackets: self.math_backslash_brackets,
			standalone_display: self.math_standalone_display,
		}
	}

	/// Looks up a per-language override matching `language` or `extension`
	/// (ASCII case-insensitively).
	#[must_use]
	pub fn language_override(
		&self,
		language: Option<&str>,
		extension: Option<&str>,
	) -> Option<&LanguageSettings> {
		if self.languages.is_empty() {
			return None;
		}
		if let Some(lang) = language
			&& let Some(found) = self
				.languages
				.iter()
				.find(|(k, _)| k.eq_ignore_ascii_case(lang))
				.map(|(_, v)| v)
		{
			return Some(found);
		}
		if let Some(ext) = extension
			&& let Some(found) = self
				.languages
				.iter()
				.find(|(k, _)| k.eq_ignore_ascii_case(ext))
				.map(|(_, v)| v)
		{
			return Some(found);
		}
		None
	}

	/// Effective global line-number mode, honoring the legacy `line_numbers:
	/// false` boolean if `line_number_mode` was left at its default.
	#[must_use]
	pub const fn effective_line_number_mode(&self) -> LineNumberSetting {
		if !self.line_numbers && matches!(self.line_number_mode, LineNumberSetting::Absolute) {
			LineNumberSetting::Off
		} else {
			self.line_number_mode
		}
	}

	/// Shows git changes as `next`, remembering the quieter view last used
	/// for [`Self::toggle_git_changes`].
	pub fn set_git_changes(&mut self, next: GitChangesSetting) {
		// The view left may have come from `settings.json` or a plugin.
		for view in [self.git_changes, next] {
			if view != GitChangesSetting::Full {
				self.git_changes_toggle_off = view == GitChangesSetting::Off;
			}
		}
		self.git_changes = next;
	}

	/// Switches git changes between full and the quieter view last used
	/// (gutter only until one was).
	pub fn toggle_git_changes(&mut self) {
		self.set_git_changes(match self.git_changes {
			GitChangesSetting::Full if self.git_changes_toggle_off => GitChangesSetting::Off,
			GitChangesSetting::Full => GitChangesSetting::Gutter,
			GitChangesSetting::Gutter | GitChangesSetting::Off => GitChangesSetting::Full,
		});
	}

	/// Resolves effective editor settings for a file.
	///
	/// Precedence (highest to lowest):
	/// 1. `.editorconfig` (`tab_width`, `indent`, `max_line_length` ruler)
	/// 2. Per-language override in `files.languages`
	/// 3. Global `files.*` defaults
	#[must_use]
	pub fn resolve_for(
		&self,
		language: Option<&str>,
		extension: Option<&str>,
		is_prose: bool,
		editorconfig: Option<&EditorConfigOverrides>,
	) -> ResolvedFileSettings {
		let lang = self.language_override(language, extension);
		let global_wrap = if is_prose {
			self.wrap_prose
		} else {
			self.wrap_code
		};
		let global_ln = self.effective_line_number_mode();

		let tab_width = editorconfig
			.and_then(|e| e.tab_width)
			.or_else(|| lang.and_then(|l| l.tab_width))
			.unwrap_or(self.tab_width)
			.clamp(1, 16);

		let indent = editorconfig
			.and_then(|e| e.indent)
			.or_else(|| lang.and_then(|l| l.indent))
			.map(Indent::from);

		let wrap = lang.and_then(|l| l.wrap).unwrap_or(global_wrap);

		let mut rulers = lang
			.and_then(|l| l.rulers.clone())
			.unwrap_or_else(|| self.rulers.clone());
		if let Some(max_len) = editorconfig.and_then(|e| e.max_line_length)
			&& !rulers.contains(&max_len)
		{
			rulers.push(max_len);
			rulers.sort_unstable();
		}

		let font_ligatures = lang
			.and_then(|l| l.font_ligatures)
			.unwrap_or(self.font_ligatures);

		let render_whitespace = lang
			.and_then(|l| l.render_whitespace)
			.unwrap_or(self.render_whitespace)
			.into();

		let line_numbers = lang
			.and_then(|l| l.line_numbers)
			.unwrap_or(global_ln)
			.into();

		ResolvedFileSettings {
			tab_width,
			indent,
			wrap,
			rulers,
			font_ligatures,
			render_whitespace,
			line_numbers,
		}
	}
}

/// Parses a comma- or space-separated list of column ruler positions
/// (e.g. `"80, 100"` -> `[80, 100]`).
#[must_use]
pub fn parse_rulers(text: &str) -> Vec<u32> {
	let mut out: Vec<u32> = text
		.split([',', ' ', ';'])
		.filter_map(|s| s.trim().parse::<u32>().ok())
		.filter(|&c| (1..=1000).contains(&c))
		.collect();
	out.sort_unstable();
	out.dedup();
	out
}

/// Formats column ruler positions for the Settings › Files text input.
#[must_use]
pub fn format_rulers(rulers: &[u32]) -> String {
	rulers
		.iter()
		.map(u32::to_string)
		.collect::<Vec<_>>()
		.join(", ")
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;

	use super::*;

	#[test]
	fn resolution_precedence_editorconfig_beats_language_beats_global() {
		let mut languages = BTreeMap::new();
		languages.insert(String::from("Rust"), LanguageSettings {
			tab_width:         Some(3),
			indent:            Some(IndentSetting::Tabs),
			wrap:              Some(true),
			rulers:            Some(vec![100]),
			font_ligatures:    Some(false),
			render_whitespace: Some(WhitespaceSetting::Boundary),
			line_numbers:      Some(LineNumberSetting::Hybrid),
		});
		let files = FileSettings {
			tab_width: 4,
			wrap_code: false,
			rulers: vec![80],
			font_ligatures: true,
			render_whitespace: WhitespaceSetting::Selection,
			line_number_mode: LineNumberSetting::Absolute,
			languages,
			..FileSettings::default()
		};

		// Global fallback (unconfigured language, no editorconfig).
		let py = files.resolve_for(Some("Python"), Some("py"), false, None);
		assert_eq!(py.tab_width, 4);
		assert_eq!(py.indent, None);
		assert!(!py.wrap);
		assert_eq!(py.rulers, vec![80]);
		assert!(py.font_ligatures);
		assert_eq!(py.render_whitespace, WhitespaceMode::Selection);
		assert_eq!(py.line_numbers, LineNumberMode::Absolute);

		// Per-language override (case-insensitive "rust" matches "Rust").
		let rs = files.resolve_for(Some("rust"), Some("rs"), false, None);
		assert_eq!(rs.tab_width, 3);
		assert_eq!(rs.indent, Some(Indent::Tabs));
		assert!(rs.wrap);
		assert_eq!(rs.rulers, vec![100]);
		assert!(!rs.font_ligatures);
		assert_eq!(rs.render_whitespace, WhitespaceMode::Boundary);
		assert_eq!(rs.line_numbers, LineNumberMode::Hybrid);

		// `.editorconfig` beats per-language tab_width, indent, and adds
		// max_line_length ruler.
		let ec = EditorConfigOverrides {
			tab_width:       Some(2),
			indent:          Some(IndentSetting::Spaces(2)),
			max_line_length: Some(120),
		};
		let rs_ec = files.resolve_for(Some("Rust"), Some("rs"), false, Some(&ec));
		assert_eq!(rs_ec.tab_width, 2);
		assert_eq!(rs_ec.indent, Some(Indent::Spaces(2)));
		assert_eq!(rs_ec.rulers, vec![100, 120]);
		// Non-editorconfig fields still come from language override.
		assert!(!rs_ec.font_ligatures);
		assert_eq!(rs_ec.line_numbers, LineNumberMode::Hybrid);
	}

	#[test]
	fn parses_editorconfig_sections_and_brace_globs() {
		let ec = "\
root = true

[*]
indent_style = space
indent_size = 4

[*.{rs,toml}]
indent_style = tab
tab_width = 3
max_line_length = 100
";
		let (root, rs) = parse_editorconfig(Path::new("/work/src/main.rs"), ec);
		assert!(root);
		assert_eq!(rs.tab_width, Some(3));
		assert_eq!(rs.indent, Some(IndentSetting::Tabs));
		assert_eq!(rs.max_line_length, Some(100));

		let (_, py) = parse_editorconfig(Path::new("/work/app.py"), ec);
		assert_eq!(py.tab_width, Some(4));
		assert_eq!(py.indent, Some(IndentSetting::Spaces(4)));
		assert_eq!(py.max_line_length, None);
	}

	#[test]
	fn rulers_parsing_and_formatting() {
		assert_eq!(parse_rulers("100, 80, 80, abc, 0"), vec![80, 100]);
		assert_eq!(format_rulers(&[80, 100]), "80, 100");
		assert_eq!(parse_rulers(""), Vec::<u32>::new());
	}
}
