//! Terminal color schemes imported as Tern themes (`tern themes import`,
//! Settings › Appearance › Import theme).
//!
//! A scheme comes from a terminalcolors.com theme page (its Ghostty
//! download), from the URL of a Ghostty or Alacritty scheme (a GitHub file
//! page reads its raw file), or from such a file. It becomes an omp-format
//! JSON theme in Tern's theme folder ([`super::folder`]): its `terminal`
//! section is the scheme's background, text, cursor and ANSI table, and
//! omp's text tokens take the ANSI color of their role (errors red, links
//! blue, …), so [`super::derive`] grows the window's chrome around the
//! scheme as it does for omp's ports of known schemes.

use std::{path::PathBuf, process::ExitCode, sync::LazyLock, time::Duration};

use serde_json::{Map, Value, json};
use stencil_color::{Rgb8, Rgba8};
use stencil_i18n::{Arg, tr};
use tern_surface::tokens::{OMP_TOKENS, is_fill};

/// How long a fetch may take, headers and body.
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// The most a fetched page or scheme may hold.
const MAX_BYTES: u64 = 2 << 20;

/// The eight ANSI colors' names: Alacritty's keys, and the theme's `vars`
/// for the normal ones.
const ANSI_NAMES: [&str; 8] =
	["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];

/// The theme's `vars` for the bright ANSI colors.
const BRIGHT_NAMES: [&str; 8] = [
	"brightBlack",
	"brightRed",
	"brightGreen",
	"brightYellow",
	"brightBlue",
	"brightMagenta",
	"brightCyan",
	"brightWhite",
];

/// A terminalcolors.com page's link to its Ghostty download.
static GHOSTTY_LINK: LazyLock<regex::Regex> = LazyLock::new(|| {
	regex::Regex::new(
		r#"href="((?:https://(?:www\.)?terminalcolors\.com)?/downloads/ghostty/[^"]+)""#,
	)
	.expect("valid regex")
});

/// A terminal color scheme: the colors a theme's `terminal` section names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scheme {
	/// Terminal background.
	pub background: Rgb8,
	/// Default text color.
	pub foreground: Rgb8,
	/// The cursor block, when the scheme names one.
	pub cursor:     Option<Rgb8>,
	/// ANSI colors 0–15.
	pub ansi:       [Rgb8; 16],
}

/// A theme an import wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Imported {
	/// Its name in the catalog (the file's stem).
	pub name: String,
	/// Its file in Tern's theme folder.
	pub path: PathBuf,
}

/// Why an import failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
	/// `url` could not be fetched (`why`: the transport's error or the
	/// HTTP status).
	Fetch {
		/// The address asked for.
		url: String,
		/// The transport's error or the HTTP status.
		why: String,
	},
	/// A terminalcolors.com page that links no Ghostty download.
	NoDownload(String),
	/// The file `path` could not be read.
	Read {
		/// The file asked for.
		path: String,
		/// The read error.
		why:  String,
	},
	/// Neither a Ghostty nor an Alacritty color scheme.
	Format,
	/// The scheme leaves these colors out (`background`, `palette 3`, …).
	Missing(String),
	/// The name holds no letter or digit.
	Name,
	/// The name a built-in theme has.
	Taken(String),
	/// Tern has no theme folder (no config directory).
	NoFolder,
	/// The theme file `path` could not be written.
	Write {
		/// The theme file.
		path: String,
		/// The write error.
		why:  String,
	},
}

impl std::fmt::Display for Error {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let text = match self {
			Self::Fetch { url, why } => tr!("cli.themes_import.fetch", url = url, why = why),
			Self::NoDownload(url) => tr!("cli.themes_import.no_download", url = url),
			Self::Read { path, why } => tr!("cli.themes_import.read", path = path, why = why),
			Self::Format => tr!("cli.themes_import.format").into_owned(),
			Self::Missing(colors) => tr!("cli.themes_import.missing", colors = colors),
			Self::Name => tr!("cli.themes_import.name").into_owned(),
			Self::Taken(name) => tr!("cli.themes_import.taken", name = name),
			Self::NoFolder => tr!("cli.themes_import.no_folder").into_owned(),
			Self::Write { path, why } => tr!("cli.themes_import.write", path = path, why = why),
		};
		f.write_str(&text)
	}
}

/// Imports the scheme `source` names (a URL or a file) into Tern's theme
/// folder as `name`, else as the name its URL or file gives it. A theme of
/// that name already there is replaced (importing again updates it).
///
/// # Errors
///
/// When the scheme cannot be fetched, read or parsed, or the theme cannot
/// be written ([`Error`]).
pub fn import(source: &str, name: Option<&str>) -> Result<Imported, Error> {
	let (text, derived) = load(source.trim())?;
	let scheme = parse(&text)?;
	let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
		Some(name) => {
			let name = slug(name).ok_or(Error::Name)?;
			if builtin(&name) {
				return Err(Error::Taken(name));
			}
			name
		},
		None => {
			let name = slug(&derived).ok_or(Error::Name)?;
			if builtin(&name) {
				format!("{name}-imported")
			} else {
				name
			}
		},
	};
	let folder = super::folder().ok_or(Error::NoFolder)?;
	let path = folder.join(format!("{name}.json"));
	let write = |why: std::io::Error| Error::Write {
		path: path.display().to_string(),
		why:  why.to_string(),
	};
	std::fs::create_dir_all(&folder).map_err(write)?;
	let mut body =
		serde_json::to_string_pretty(&theme(&name, &scheme)).expect("JSON values serialize");
	body.push('\n');
	std::fs::write(&path, body).map_err(write)?;
	tracing::info!(name, path = %path.display(), "imported a color scheme");
	Ok(Imported { name, path })
}

/// Whether `name` is a built-in look's, or names a built-in theme (an
/// import named `nord` would take the place of Nord's look,
/// [`super::Theme::id`]).
fn builtin(name: &str) -> bool {
	let id = super::id_of(name);
	super::BUILTIN
		.iter()
		.any(|t| t.name.eq_ignore_ascii_case(name) || t.id.eq_ignore_ascii_case(id))
}

/// The scheme's text and the name its source gives it: a fetched URL's
/// (a terminalcolors.com page's Ghostty download, a GitHub file page's raw
/// file) or a file's (`~` is the home folder).
fn load(source: &str) -> Result<(String, String), Error> {
	let bare = source
		.strip_prefix("www.")
		.unwrap_or(source)
		.starts_with("terminalcolors.com/");
	let owned;
	let source = if bare {
		owned = format!("https://{source}");
		owned.as_str()
	} else {
		source
	};
	if !(source.starts_with("https://") || source.starts_with("http://")) {
		let path = match source.strip_prefix('~') {
			Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
				crate::session::home_dir().join(rest.trim_start_matches(['/', '\\']))
			},
			_ => PathBuf::from(source),
		};
		let text = std::fs::read_to_string(&path)
			.map_err(|e| Error::Read { path: path.display().to_string(), why: e.to_string() })?;
		let name = path
			.file_stem()
			.map_or_default(|s| s.to_string_lossy().into_owned());
		return Ok((text, name));
	}
	let url = url::Url::parse(source)
		.map_err(|e| Error::Fetch { url: source.to_owned(), why: e.to_string() })?;
	let url = download(url)?;
	let text = fetch(url.as_str())?;
	Ok((text, url_name(&url)))
}

/// The URL that serves the scheme `url` shows: a terminalcolors.com theme
/// page's Ghostty download, a GitHub file page's raw file, else `url`.
fn download(url: url::Url) -> Result<url::Url, Error> {
	let host = url.host_str().unwrap_or_default();
	let host = host.strip_prefix("www.").unwrap_or(host);
	if host == "terminalcolors.com" && url.path().starts_with("/themes/") {
		let page = fetch(url.as_str())?;
		let link = GHOSTTY_LINK
			.captures(&page)
			.and_then(|c| url.join(&c[1]).ok())
			.ok_or_else(|| Error::NoDownload(url.to_string()))?;
		return Ok(link);
	}
	if host == "github.com"
		&& let Some(segments) = url.path_segments()
	{
		let segments: Vec<&str> = segments.collect();
		if let [owner, repo, "blob", rest @ ..] = segments.as_slice()
			&& !rest.is_empty()
			&& let Ok(raw) = url::Url::parse(&format!(
				"https://raw.githubusercontent.com/{owner}/{repo}/{}",
				rest.join("/")
			)) {
			return Ok(raw);
		}
	}
	Ok(url)
}

/// The name a scheme's URL gives it: its last path segment, unescaped,
/// without a scheme file's extension.
fn url_name(url: &url::Url) -> String {
	let last = url
		.path_segments()
		.and_then(|mut s| s.rfind(|s| !s.is_empty()))
		.unwrap_or_default();
	let last = unescape(last);
	match last.rsplit_once('.') {
		Some((stem, "toml" | "conf" | "config" | "txt")) => stem.to_owned(),
		_ => last,
	}
}

/// URL path segment `text` with its `%XX` escapes decoded.
fn unescape(text: &str) -> String {
	let bytes = text.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		let escaped = (bytes[i] == b'%')
			.then(|| text.get(i + 1..i + 3))
			.flatten()
			.and_then(|hex| u8::from_str_radix(hex, 16).ok());
		match escaped {
			Some(byte) => {
				out.push(byte);
				i += 3;
			},
			None => {
				out.push(bytes[i]);
				i += 1;
			},
		}
	}
	String::from_utf8_lossy(&out).into_owned()
}

/// GETs `url` as text, following redirects.
fn fetch(url: &str) -> Result<String, Error> {
	let _span = tracing::debug_span!("themes_import_fetch", url).entered();
	let fail = |why: String| Error::Fetch { url: url.to_owned(), why };
	let mut response = crate::service::http_agent(Some(FETCH_TIMEOUT))
		.get(url)
		.config()
		.max_redirects(5)
		.build()
		.call()
		.map_err(|e| fail(e.to_string()))?;
	let status = response.status();
	if !status.is_success() {
		return Err(fail(status.to_string()));
	}
	response
		.body_mut()
		.with_config()
		.limit(MAX_BYTES)
		.read_to_string()
		.map_err(|e| fail(e.to_string()))
}

/// `text` as a color scheme: an Alacritty TOML file, else a Ghostty theme.
///
/// # Errors
///
/// [`Error::Format`] for neither, [`Error::Missing`] for a scheme that
/// leaves out its background, text or one of the 16 ANSI colors.
pub fn parse(text: &str) -> Result<Scheme, Error> {
	let found = alacritty(text)
		.or_else(|| ghostty(text))
		.ok_or(Error::Format)?;
	found.complete()
}

/// The colors a scheme file names, as found.
#[derive(Default)]
struct Found {
	background: Option<Rgb8>,
	foreground: Option<Rgb8>,
	cursor:     Option<Rgb8>,
	ansi:       [Option<Rgb8>; 16],
}

impl Found {
	/// The scheme, when it names every color but the cursor.
	fn complete(self) -> Result<Scheme, Error> {
		let mut missing: Vec<String> = Vec::new();
		if self.background.is_none() {
			missing.push(String::from("background"));
		}
		if self.foreground.is_none() {
			missing.push(String::from("foreground"));
		}
		missing.extend(
			self
				.ansi
				.iter()
				.enumerate()
				.filter(|(_, c)| c.is_none())
				.map(|(i, _)| format!("palette {i}")),
		);
		let (Some(background), Some(foreground), Some(ansi)) =
			(self.background, self.foreground, self.ansi.iter().copied().collect::<Option<Vec<_>>>())
		else {
			return Err(Error::Missing(missing.join(", ")));
		};
		let ansi: [Rgb8; 16] = ansi.try_into().expect("16 colors");
		Ok(Scheme { background, foreground, cursor: self.cursor, ansi })
	}
}

/// An Alacritty scheme: a TOML file with a `colors` table (`primary`,
/// `cursor`, `normal`, `bright`). `None` for anything else.
fn alacritty(text: &str) -> Option<Found> {
	let table: toml::Table = toml::from_str(text).ok()?;
	let colors = table.get("colors")?.as_table()?;
	let get = |section: &str, key: &str| color(colors.get(section)?.as_table()?.get(key)?.as_str()?);
	let mut found = Found {
		background: get("primary", "background"),
		foreground: get("primary", "foreground"),
		cursor:     get("cursor", "cursor"),
		ansi:       [None; 16],
	};
	for (i, &name) in ANSI_NAMES.iter().enumerate() {
		found.ansi[i] = get("normal", name);
		found.ansi[i + 8] = get("bright", name);
	}
	Some(found)
}

/// A Ghostty theme: `key = value` lines (`background`, `foreground`,
/// `cursor-color`, `palette = N=COLOR`), `#` comments and blank lines.
/// `None` when a line is none of these or nothing names a color.
fn ghostty(text: &str) -> Option<Found> {
	let mut found = Found::default();
	let mut any = false;
	for line in text.lines() {
		let line = line.trim();
		if line.is_empty() || line.starts_with('#') {
			continue;
		}
		let (key, value) = line.split_once('=')?;
		let value = value.trim().trim_matches('"');
		match key.trim() {
			"background" => found.background = color(value),
			"foreground" => found.foreground = color(value),
			"cursor-color" => found.cursor = color(value),
			"palette" => {
				let (index, value) = value.split_once('=')?;
				if let Ok(index @ 0..16) = index.trim().parse::<usize>() {
					found.ansi[index] = color(value);
				}
			},
			_ => continue,
		}
		any = true;
	}
	any.then_some(found)
}

/// A scheme's color: hex with `#`, `0x` or neither, or an X11 name.
fn color(text: &str) -> Option<Rgb8> {
	let text = text.trim();
	let hex = text
		.strip_prefix("0x")
		.or_else(|| text.strip_prefix("0X"))
		.unwrap_or(text);
	Rgba8::parse_hex(hex)
		.map(Rgba8::rgb)
		.or_else(|| stencil_color::kitty::parse(text))
}

/// The theme name `text` makes: lowercase letters and digits, every other
/// run a `-`; `None` without a letter or digit.
fn slug(text: &str) -> Option<String> {
	let mut out = String::new();
	for c in text.chars().flat_map(char::to_lowercase) {
		if c.is_alphanumeric() {
			out.push(c);
		} else if !out.is_empty() && !out.ends_with('-') {
			out.push('-');
		}
	}
	let out = out.trim_end_matches('-');
	(!out.is_empty()).then(|| out.to_owned())
}

/// The ANSI color the omp tokens of semantic role `role`
/// ([`OMP_TOKENS`]) take, as the theme's var name.
fn role_var(role: &str) -> &'static str {
	match role {
		"accent" | "link" | "path" => "blue",
		"error" => "red",
		"success" | "ins" => "green",
		"warning" => "yellow",
		"info" | "code" => "cyan",
		"num" => "magenta",
		"muted" => "subdued",
		"dim" => "faint",
		_ => "foreground",
	}
}

/// The omp-format theme `name` for `scheme`.
fn theme(name: &str, scheme: &Scheme) -> Value {
	let names: Vec<&str> = ANSI_NAMES.iter().chain(&BRIGHT_NAMES).copied().collect();
	let mut vars = Map::new();
	vars.insert("background".into(), scheme.background.to_string().into());
	vars.insert("foreground".into(), scheme.foreground.to_string().into());
	let (fg, bg) = (scheme.foreground, scheme.background);
	vars.insert("subdued".into(), super::mix(fg, bg, 0.45).to_string().into());
	vars.insert("faint".into(), super::mix(fg, bg, 0.65).to_string().into());
	for (&var, c) in names.iter().zip(scheme.ansi) {
		vars.insert(var.to_owned(), c.to_string().into());
	}
	let colors: Map<String, Value> = OMP_TOKENS
		.iter()
		// omp derives `mdExtensionLink` from `mdLink` and `text` where a theme leaves it out.
		.filter(|token| !is_fill(token.name) && token.name != "mdExtensionLink")
		.map(|token| (token.name.to_owned(), role_var(token.role).into()))
		.collect();
	let mut terminal = json!({
		"background": "background",
		"foreground": "foreground",
		"ansi": names,
	});
	if let Some(cursor) = scheme.cursor {
		terminal["cursor"] = cursor.to_string().into();
	}
	json!({ "name": name, "vars": vars, "colors": colors, "terminal": terminal })
}

/// `tern themes import SOURCE [--name NAME]`: imports a scheme into Tern's
/// theme folder and says where.
pub fn main() -> ExitCode {
	let mut source = None;
	let mut name = None;
	let mut args = std::env::args().skip(3);
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--help" | "-h" => {
				let usage = tr!("cli.themes_import.usage");
				stencil_trace::outln!(
					"{}",
					tr!("cli.themes_import.help", usage = Arg::display(&usage))
				);
				return ExitCode::SUCCESS;
			},
			"--name" => match args.next() {
				Some(value) => name = Some(value),
				None => return usage_error(&tr!("cli.themes_import.name_needs_a_value")),
			},
			_ if arg.starts_with("--name=") => name = Some(arg["--name=".len()..].to_owned()),
			_ if arg.starts_with('-') && arg.len() > 1 => {
				return usage_error(&tr!("cli.themes_import.unknown_flag", flag = Arg::display(&arg)));
			},
			_ if source.is_none() => source = Some(arg),
			_ => return usage_error(&tr!("cli.themes_import.one_source", arg = Arg::display(&arg))),
		}
	}
	let Some(source) = source else {
		return usage_error(&tr!("cli.themes_import.needs_a_source"));
	};
	match import(&source, name.as_deref()) {
		Ok(theme) => {
			stencil_trace::outln!(
				"{}",
				tr!(
					"cli.themes_import.imported",
					name = &theme.name,
					path = Arg::display(&theme.path.display())
				)
			);
			ExitCode::SUCCESS
		},
		Err(error) => {
			stencil_trace::errln!("{}", tr!("cli.themes_import.failed", error = Arg::display(&error)));
			ExitCode::FAILURE
		},
	}
}

/// Says why the arguments are wrong, and the usage; exit status 2.
fn usage_error(why: &str) -> ExitCode {
	stencil_trace::errln!(
		"{}",
		tr!(
			"cli.themes_import.usage_error",
			why = Arg::display(&why),
			usage = Arg::display(&tr!("cli.themes_import.usage")),
		)
	);
	ExitCode::from(2)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// terminalcolors.com's Ghostty download of Tomorrow Night Eighties.
	const GHOSTTY: &str = "background = #2d2d2d
foreground = #cccccc
selection-background = #515151
cursor-color = #cccccc
palette = 0=#000000
palette = 1=#f2777a
palette = 2=#99cc99
palette = 3=#ffcc66
palette = 4=#6699cc
palette = 5=#cc99cc
palette = 6=#66cccc
palette = 7=#ffffff
palette = 8=#000000
palette = 9=#f2777a
palette = 10=#99cc99
palette = 11=#ffcc66
palette = 12=#6699cc
palette = 13=#cc99cc
palette = 14=#66cccc
palette = 15=#ffffff
";

	fn hex(text: &str) -> Rgb8 {
		color(text).expect("a color")
	}

	#[test]
	fn ghostty_and_alacritty_exports_of_one_scheme_agree() {
		let alacritty = r##"
[colors.primary]
foreground = "#cccccc"
background = "0x2d2d2d"

[colors.cursor]
text = "#2d2d2d"
cursor = "#cccccc"

[colors.normal]
black = "#000000"
red = "#f2777a"
green = "#99cc99"
yellow = "#ffcc66"
blue = "#6699cc"
magenta = "#cc99cc"
cyan = "#66cccc"
white = "#ffffff"

[colors.bright]
black = "#000000"
red = "#f2777a"
green = "#99cc99"
yellow = "#ffcc66"
blue = "#6699cc"
magenta = "#cc99cc"
cyan = "#66cccc"
white = "#ffffff"
"##;
		let ghostty = parse(GHOSTTY).expect("ghostty");
		assert_eq!(ghostty.background, hex("#2d2d2d"));
		assert_eq!(ghostty.cursor, Some(hex("#cccccc")));
		assert_eq!(ghostty.ansi[12], hex("#6699cc"));
		assert_eq!(parse(alacritty), Ok(ghostty));
	}

	#[test]
	fn a_scheme_missing_colors_says_which() {
		let text = GHOSTTY
			.replace("palette = 3=#ffcc66\n", "")
			.replace("foreground = #cccccc\n", "");
		assert_eq!(parse(&text), Err(Error::Missing(String::from("foreground, palette 3"))));
		assert_eq!(parse("<!DOCTYPE html>\n<html></html>"), Err(Error::Format));
	}

	#[test]
	fn an_imported_scheme_reads_as_a_theme_of_its_colors() {
		let scheme = parse(GHOSTTY).expect("scheme");
		let json: super::super::Json =
			serde_json::from_value(theme("tomorrow-night-eighties", &scheme)).expect("theme json");
		let (dark, variant) = super::super::derive(&json);
		assert!(dark);
		assert_eq!(variant.background, scheme.background);
		assert_eq!(variant.foreground, scheme.foreground);
		assert_eq!(variant.cursor, scheme.foreground);
		// Text colors keep the scheme's where they read, as its green does.
		assert_eq!(variant.ansi[2], scheme.ansi[2]);
	}

	#[test]
	fn source_urls_name_their_scheme() {
		let gh =
			url::Url::parse("https://github.com/o/r/blob/main/ghostty/Tomorrow%20Night").expect("url");
		let raw = download(gh).expect("raw");
		assert_eq!(
			raw.as_str(),
			"https://raw.githubusercontent.com/o/r/main/ghostty/Tomorrow%20Night"
		);
		assert_eq!(url_name(&raw), "Tomorrow Night");
		let toml = url::Url::parse("https://example.com/schemes/nord.toml").expect("url");
		assert_eq!(url_name(&toml), "nord");
		assert_eq!(slug("Tomorrow Night  Eighties!").as_deref(), Some("tomorrow-night-eighties"));
		assert_eq!(slug("--"), None);
	}
}
