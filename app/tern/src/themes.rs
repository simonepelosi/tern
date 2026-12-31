//! Tern's themes are omp's, and the user's own CSS ones.
//!
//! The built-in ones are vendored in `themes/omp.json` (`just
//! tern-omp-themes` re-syncs them from the pi checkout), the user's omp
//! themes are the JSON files of omp's `themes/` directory, and Tern's own
//! are the CSS files of Tern's theme folder ([`folder`]), each laid over a
//! base theme ([`css`]). A built-in's name stays the built-in's, and Tern's
//! folder beats omp's. Tern's folder also takes omp-format `*.json` themes:
//! the ones `tern themes import` and Settings › Appearance › Import theme
//! write from terminal color schemes (`import`).
//!
//! omp names each appearance's look of a theme apart (`dark-nord`,
//! `light-nord`); Tern lists them as one theme, Nord, with a look per
//! appearance ([`Theme`], [`id_of`]). Each appearance keeps its own theme,
//! always one of its looks: Tern's own choice when the user made one in
//! Tern, else the one omp shows, else omp's defaults ([`DEFAULT_DARK`],
//! [`DEFAULT_LIGHT`]; [`Themes::chosen`]).
//!
//! omp's directory is the folder Settings › Advanced › omp folder names,
//! else the one omp itself would use ([`Source::find`]: its profile and
//! agent directory environment). The catalog and what omp shows
//! follow both folders live: a worker watches Tern's `themes/*.css` and
//! `themes/*.json`, and
//! `config.yml` and `themes/*.json` in omp's directory ([`Themes::watch`],
//! [`Themes::poll`]).
//!
//! An omp theme names text tokens (`accent`, `border*`, `success`, `error`,
//! `warning`, `muted`, `dim`, `syntax*`, `thinking*`, …) and export surfaces
//! (`pageBg`, `cardBg`) but no terminal palette, so [`derive`] grows a
//! [`Variant`] from them: the export page is the terminal background, the
//! semantic tokens become the chrome (accent, `--ok`/`--bad`/`--warn`,
//! `--t3`/`--t4` from `muted`/`dim`, `--live` from its orange, or its blue or
//! cyan where that is taken) and the ANSI colors (red, green and
//! yellow from `error`, `success` and `warning`; blue, magenta and cyan the
//! theme's colors nearest those hues), every text color relit until it
//! reads on the background.
//!
//! A theme may name the terminal it was made for in its `terminal` section
//! (background, text, cursor, ANSI table: omp's ports of known schemes do);
//! what it names wins over what [`derive`] would grow. The surfaces around
//! the terminal are never named: they step off its background in CIE L*
//! ([`LADDER`]), so every theme's page, cards and popovers keep one rhythm.
//!
//! The view applies a variant as custom properties on the root element
//! ([`Variant::tokens`]); `styles/themes.css` turns the `--tn-*` channels
//! into the kit tokens (glass-aware). The theme's own colors for omp's text
//! tokens go on the root too, as the `--omp-<token>` properties surfaces
//! read ([`Variant::omp_tokens`]): an omp chat's headings, code and diffs
//! keep their theme's colors. A pane running omp with a profile of its own
//! ([`profile_of`]) gets that profile's theme's `--omp-<token>` properties
//! on its body instead ([`Themes::shown_by`]). Programs see the same colors
//! through `crate::profile::theme` (OSC 4/10/11/12 answers).

use std::{
	collections::BTreeMap,
	ffi::OsString,
	path::{Path, PathBuf},
	sync::{
		Arc, LazyLock,
		atomic::{AtomicBool, Ordering},
	},
	thread::JoinHandle,
	time::{Duration, Instant, SystemTime},
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::Value;
use stencil_color::{ColorSpace, Lab, Oklab, Oklch, Rgb8, Rgba8};
use stencil_thread::Wake;
use tern_surface::tokens::{OMP_TOKENS, is_fill};

mod css;
#[cfg(desktop)]
pub mod import;

/// omp's default dark theme (its `theme.dark` setting's default).
pub const DEFAULT_DARK: &str = "titanium";

/// omp's default light theme (its `theme.light` setting's default).
pub const DEFAULT_LIGHT: &str = "light";

/// omp's built-in themes, vendored by `tools/tern/omp-themes.ts`.
const BUNDLE: &str = include_str!("../themes/omp.json");

/// Names a bundle in `themes/omp.json`'s format that replaces the vendored
/// built-ins.
///
/// The theme gallery (`tools/tern/theme-gallery.py`) previews
/// edited themes without a rebuild. A file that does not read or parse
/// leaves the vendored ones.
pub const BUNDLE_ENV: &str = "TERN_THEMES";

/// omp's settings files in its agent directory, the first present one read
/// (`MAIN_CONFIG_FILENAMES`).
const CONFIGS: [&str; 2] = ["config.yml", "config.yaml"];

/// How long theme files must stay still before the catalog reads them.
const WATCH: Duration = if cfg!(test) {
	Duration::from_millis(50)
} else {
	Duration::from_millis(400)
};

/// Rechecks watched directories when OS watches are active, keeping
/// mobile's polling-only cadence.
const SAFETY_POLL: Duration = if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
	Duration::from_secs(30)
} else {
	WATCH
};

/// Fallback poll interval on desktop when an OS watch is unavailable or not
/// live.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const FALLBACK_POLL: Duration = Duration::from_secs(5);

/// One theme, every color resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Variant {
	/// Terminal background, also the panel behind it.
	pub background:  Rgb8,
	/// Default text color.
	pub foreground:  Rgb8,
	/// Cursor block.
	pub cursor:      Rgb8,
	/// Text under the cursor block.
	pub cursor_text: Rgb8,
	/// Selection tint (drawn translucent over the cells).
	pub selection:   Rgb8,
	/// ANSI colors 0–15.
	pub ansi:        [Rgb8; 16],
	/// The window around the terminal.
	pub chrome:      Chrome,
	/// The theme's own colors for omp's text tokens, by [`OMP_TOKENS`]
	/// index, made to read on the surfaces they draw on ([`token_colors`]);
	/// `None` for fills and the tokens the theme leaves out.
	pub omp:         [Option<Rgb8>; OMP_TOKENS.len()],
}

/// The chrome tint of a [`Variant`]: what the kit tokens become.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chrome {
	/// `--bg-1` … `--bg-6`, the opaque surface ladder in the background's
	/// own hue ([`LADDER`]): sunken field, page (`--tn-bg-2`, behind the
	/// sidebar and tab bar), pane (the background), card, raised card and
	/// the popover face (the hue of the glass's `--glass-tint`).
	pub bg:             [Rgb8; 6],
	/// The selected row behind chrome text, independent of the focus accent.
	pub selection_face: Rgb8,
	/// `--t1`: primary chrome text; the `--l*` lines derive from it.
	pub ink:            Rgb8,
	/// `--t2`, `--t3`, `--t4`: secondary, meta (omp's `muted`) and dim
	/// (omp's `dim`) text.
	pub tones:          [Rgb8; 3],
	/// `--accent`: selection, focus, primary.
	pub accent:         Rgb8,
	/// `--accent-ink`: accent-colored text.
	pub accent_ink:     Rgb8,
	/// `--accent-fill`: the accent under white text and glyphs (badges,
	/// checked boxes, the current ref), darkened until white reads on it.
	pub accent_fill:    Rgb8,
	/// `--a1`, `--a2`: the brand gradient's two stops.
	pub grad:           [Rgb8; 2],
	/// The theme's two hues (accent, then its second): studio's tinted
	/// pills, the selection gradient and the screenshot backdrop.
	pub wash:           [Rgb8; 2],
	/// `--ok`, `--bad`, `--warn`: omp's `success`, `error` and `warning`.
	pub status:         [Rgb8; 3],
	/// `--live`: running work (live tab dots, a turn's composer ring, tool
	/// spinners), apart from the accent, which marks what needs the user
	/// ([`live`]).
	pub live:           Rgb8,
}

/// One look of a theme in the catalog: the theme for one appearance.
///
/// omp names each look apart (`dark-nord`, `light-nord`); Tern shows them
/// as one theme (Nord) with a look per appearance, the looks sharing an
/// [`id`](Self::id) ([`id_of`]) and a [`title`](Self::title).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
	/// The theme it is a look of (`nord`, `classic`, a custom file's stem):
	/// what Tern's settings keep for each appearance.
	pub id:      String,
	/// The theme's name as Tern shows it (Nord, Tokyo Night, GitHub).
	pub title:   String,
	/// omp's name for this look (`titanium`, `dark-nord`, a custom file's
	/// stem): what omp's `config.yml` and a CSS theme's `@import` name.
	pub name:    String,
	/// A dark look (its background is, or a CSS theme's `color-scheme`).
	pub dark:    bool,
	/// Its colors.
	pub variant: Variant,
	/// The file of a user theme; `None` for a built-in one.
	pub path:    Option<PathBuf>,
	/// A CSS theme's overlay over `variant`: the sheets of the CSS themes
	/// it builds on, then its own, every declaration `!important`
	/// ([`css`]); `None` for omp's themes.
	pub sheet:   Option<Arc<str>>,
}

impl Theme {
	/// omp's look `name` as a look of its theme ([`id_of`], [`title_of`]).
	fn new(
		name: String,
		dark: bool,
		variant: Variant,
		path: Option<PathBuf>,
		sheet: Option<Arc<str>>,
	) -> Self {
		let id = id_of(&name).to_owned();
		let title = title_of(&id);
		Self { id, title, name, dark, variant, path, sheet }
	}
}

/// The id of the theme omp's look `name` belongs to: the name without the
/// `dark-` or `light-` omp tells a theme's looks apart with (`dark-nord`
/// and `light-nord` are both `nord`), and for the built-in pairs named
/// otherwise their theme's (omp's plain `dark` and `light` are `classic`,
/// `light-aurora-day` is `aurora`). An id is its own id, so a setting
/// that holds either reads the same ([`crate::settings::Settings`]
/// migrates the names earlier versions kept).
pub fn id_of(name: &str) -> &str {
	if name.eq_ignore_ascii_case("dark") || name.eq_ignore_ascii_case("light") {
		return "classic";
	}
	if name.eq_ignore_ascii_case("light-aurora-day") {
		return "aurora";
	}
	["dark-", "light-"]
		.into_iter()
		.find_map(|prefix| {
			let (head, rest) = name.split_at_checked(prefix.len())?;
			(head.eq_ignore_ascii_case(prefix) && !rest.is_empty()).then_some(rest)
		})
		.unwrap_or(name)
}

/// The name Tern shows for theme `id`: its words capitalized (`tokyo-night`
/// reads Tokyo Night), the names whose owners spell them otherwise as they
/// do.
fn title_of(id: &str) -> String {
	match id {
		"github" => return String::from("GitHub"),
		"rose-pine" => return String::from("Rosé Pine"),
		_ => {},
	}
	let mut title = String::with_capacity(id.len());
	for word in id.split(['-', '_', ' ']).filter(|w| !w.is_empty()) {
		if !title.is_empty() {
			title.push(' ');
		}
		let mut chars = word.chars();
		title.extend(chars.next().map(|c| c.to_uppercase()).into_iter().flatten());
		title.push_str(chars.as_str());
	}
	title
}

/// Tern's own theme folder: `themes/` beside `settings.json`, on iOS and
/// Android `<home>/Documents/Themes` (the Files app's "On My iPhone › Tern ›
/// Themes", beside Plugins); `None` without either directory.
pub fn folder() -> Option<PathBuf> {
	if cfg!(not(hosts)) {
		return stencil_os::user::home().map(|home| home.join("Documents").join("Themes"));
	}
	crate::settings::config_dir().map(|dir| dir.join("themes"))
}

/// Where the user's themes and omp's choice are read from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dirs {
	/// Tern's own theme folder ([`folder`]): its `*.css` and `*.json`
	/// themes.
	pub tern: Option<PathBuf>,
	/// omp's configuration: its `config.yml` and `themes/*.json`.
	pub omp:  Option<Source>,
}

impl Dirs {
	/// The theme files under these folders: Tern's `*.css` and `*.json`,
	/// then omp's `*.json`.
	fn themes(&self) -> impl Iterator<Item = (String, PathBuf)> {
		let tern = self
			.tern
			.iter()
			.flat_map(|dir| files(dir, "css").into_iter().chain(files(dir, "json")));
		let omp = self
			.omp
			.iter()
			.flat_map(|s| files(&s.dir.join("themes"), "json"));
		tern.chain(omp)
	}
}

/// The `<name>.<ext>` files in `dir`, with their names.
fn files(dir: &Path, ext: &str) -> Vec<(String, PathBuf)> {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return Vec::new();
	};
	entries
		.flatten()
		.filter_map(|entry| {
			let name = entry.file_name();
			let name = Path::new(&name);
			if name.extension().is_none_or(|e| e != ext) {
				return None;
			}
			let stem = name.file_stem()?.to_str()?.to_owned();
			Some((stem, entry.path()))
		})
		.collect()
}

/// The dark and light theme names omp chooses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choice {
	/// `theme.dark`.
	pub dark:  Option<String>,
	/// `theme.light`.
	pub light: Option<String>,
}

impl Choice {
	/// The name for appearance `dark`.
	pub fn get(&self, dark: bool) -> Option<&str> {
		if dark {
			self.dark.as_deref()
		} else {
			self.light.as_deref()
		}
	}
}

/// Where omp's configuration lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
	/// omp's agent directory: `config.yml` and `themes/`.
	pub dir:     PathBuf,
	/// The named omp profile it belongs to; `None` for the default one.
	pub profile: Option<String>,
}

impl Source {
	/// omp's configuration in `folder` (the omp folder setting,
	/// [`crate::settings::Settings::omp_dir`]: `~` is the home directory,
	/// relative paths are under it), else, when that is blank, as Tern's
	/// environment selects it ([`Self::automatic`]).
	pub fn find(folder: &str) -> Option<Self> {
		if folder.trim().is_empty() {
			return Self::automatic();
		}
		let home = stencil_os::user::home();
		let dir = crate::view::git::pathpick::expand(folder, home.as_deref());
		Some(Self { dir, profile: None })
	}

	/// omp's configuration as Tern's environment selects it
	/// ([`Self::resolve`]); `None` without a home directory.
	pub fn automatic() -> Option<Self> {
		Self::resolve(|key| std::env::var_os(key))
	}

	/// omp's configuration for profile `profile` (a valid name:
	/// [`profile_of`]), the rest as Tern's environment selects it
	/// ([`Self::automatic`]); `None` without a home directory.
	pub fn named(profile: &str) -> Option<Self> {
		Self::resolve(|key| match key {
			"OMP_PROFILE" => Some(OsString::from(profile)),
			_ => std::env::var_os(key),
		})
	}

	/// omp's agent directory as omp's `dirs.ts` resolves it from the
	/// environment `var` reads. The profile is `OMP_PROFILE`'s when that is
	/// set (even empty), else `PI_PROFILE`'s; blank, `default` and invalid
	/// names mean the default profile. A named profile's directory is
	/// `~/.omp/profiles/<name>/agent`; the default profile's is
	/// `$PI_CODING_AGENT_DIR`, unless that is `PI_PROFILE`'s directory (left
	/// by a parent omp that switched profiles), else `~/.omp/agent`.
	/// `$PI_CONFIG_DIR` replaces `.omp`.
	fn resolve(var: impl Fn(&str) -> Option<OsString>) -> Option<Self> {
		let set = |key: &str| var(key).filter(|v| !v.is_empty());
		let home = PathBuf::from(set("HOME").or_else(|| set("USERPROFILE"))?);
		let name = PathBuf::from(set("PI_CONFIG_DIR").unwrap_or_else(|| OsString::from(".omp")));
		// omp's `path.join` keeps an absolute name under the home directory.
		let root = home.join(name.strip_prefix("/").unwrap_or(&name));
		let profile_dir = |profile: &str| root.join("profiles").join(profile).join("agent");
		let profile = var("OMP_PROFILE")
			.or_else(|| var("PI_PROFILE"))
			.and_then(|p| profile_name(&p));
		if let Some(profile) = profile {
			return Some(Self { dir: profile_dir(&profile), profile: Some(profile) });
		}
		let inherited = var("PI_PROFILE")
			.and_then(|p| profile_name(&p))
			.map(|p| profile_dir(&p));
		let dir = set("PI_CODING_AGENT_DIR")
			.map(PathBuf::from)
			.filter(|dir| Some(dir) != inherited.as_ref())
			.map_or_else(|| root.join("agent"), |dir| std::path::absolute(&dir).unwrap_or(dir));
		Some(Self { dir, profile: None })
	}
}

/// The omp profile command line `line` runs omp with.
///
/// Its `--profile <name>` (or `--profile=<name>`), else an `OMP_PROFILE=` or
/// `PI_PROFILE=` assignment before the program, ranked as
/// [`Source::resolve`] ranks them (`env` and other assignments skipped).
/// `None` when the line runs no `omp`, names no profile, or names the
/// default one.
pub fn profile_of(line: &str) -> Option<String> {
	let mut words = line.split_whitespace().map(|w| w.trim_matches(['"', '\'']));
	let (mut omp_env, mut pi_env) = (None, None);
	let program = loop {
		let word = words.next()?;
		if word == "env" {
			continue;
		}
		match word.split_once('=') {
			Some(("OMP_PROFILE", value)) => omp_env = Some(value),
			Some(("PI_PROFILE", value)) => pi_env = Some(value),
			Some((key, _))
				if !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') => {},
			_ => break word,
		}
	};
	if program.rsplit('/').next() != Some("omp") {
		return None;
	}
	let mut flag = None;
	while let Some(word) = words.next() {
		if word == "--" {
			break;
		}
		if let Some(value) = word.strip_prefix("--profile=") {
			flag = Some(value);
		} else if word == "--profile" {
			flag = words.next();
		}
	}
	profile_name(std::ffi::OsStr::new(flag.or(omp_env).or(pi_env)?))
}

/// A valid omp profile name, trimmed (`normalizeProfileName`: 1–64 of
/// `a-z 0-9 . _ -`, starting with a letter or digit, not ending with `.`,
/// no Windows device name); `None` for blank, `default` and invalid names.
fn profile_name(raw: &std::ffi::OsStr) -> Option<String> {
	let name = raw.to_str()?.trim();
	let device = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
	let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
		|| (device.len() == 4
			&& (device.starts_with("COM") || device.starts_with("LPT"))
			&& device.as_bytes()[3].is_ascii_digit());
	let lead = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
	let valid = name.len() <= 64
		&& name.bytes().next().is_some_and(lead)
		&& name
			.bytes()
			.all(|b| lead(b) || matches!(b, b'.' | b'_' | b'-'))
		&& !name.ends_with('.')
		&& !reserved;
	(valid && name != "default").then(|| name.to_owned())
}

/// Each watched file's path, modification time and length (missing: `None`
/// and 0).
type Stamp = Vec<(PathBuf, Option<SystemTime>, u64)>;

/// Every theme Tern offers, sorted by name, and omp's choice among them.
pub struct Themes {
	/// Built-in and user themes by name.
	list:       Vec<Theme>,
	/// What omp shows: `config.yml`'s choice when last read.
	omp:        Choice,
	/// Where user themes and omp's choice are read from; neither: built-ins
	/// only.
	dirs:       Dirs,
	/// The theme and settings files as last read, where the worker starts
	/// comparing.
	stamp:      Stamp,
	/// Watches for settled changes; dropping it stops the worker.
	watcher:    Option<Watcher>,
	/// Counts changes to the catalog or omp's choice while Tern runs.
	generation: u64,
	/// The catalogs of the omp profiles panes run ([`Self::shown_by`]), by
	/// agent directory.
	profiles:   BTreeMap<PathBuf, Self>,
	/// What the workers wake ([`Self::watch`]); `None` until then.
	wake:       Option<Wake>,
}

impl Themes {
	/// omp's built-in themes alone, following omp's defaults (headless
	/// sessions: nothing from the user's configuration).
	pub fn builtin() -> Self {
		Self {
			list:       BUILTIN.clone(),
			omp:        Choice::default(),
			dirs:       Dirs::default(),
			stamp:      Stamp::new(),
			watcher:    None,
			generation: 0,
			profiles:   BTreeMap::new(),
			wake:       None,
		}
	}

	/// The built-in themes, the user's from Tern's theme folder ([`folder`])
	/// and omp's `themes/` directory, and omp's choice from its `config.yml`
	/// (omp's folder: [`Source::find`] of `omp_dir`).
	pub fn load(omp_dir: &str) -> Self {
		Self::load_from(Dirs { tern: folder(), omp: Source::find(omp_dir) })
	}

	/// [`Self::load`] from `dirs`.
	pub fn load_from(dirs: Dirs) -> Self {
		let stamp = stamp(&dirs);
		let (list, config) = read(&dirs);
		Self {
			list,
			omp: config.unwrap_or_default(),
			dirs,
			stamp,
			watcher: None,
			generation: 0,
			profiles: BTreeMap::new(),
			wake: None,
		}
	}

	/// The theme omp's configuration in `source` (a pane's own profile:
	/// [`Source::named`]) shows for appearance `dark`, Tern's pins aside.
	/// Its catalog is read on first use, then kept and watched with this
	/// one ([`Self::poll`]). `None` when `source` is this catalog's own, or
	/// this catalog reads no omp configuration (built-ins only).
	pub fn shown_by(&mut self, source: Source, dark: bool) -> Option<&Theme> {
		let own = self.dirs.omp.as_ref()?;
		if own.dir == source.dir {
			return None;
		}
		let themes = match self.profiles.entry(source.dir.clone()) {
			std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
			std::collections::btree_map::Entry::Vacant(entry) => {
				let dirs = Dirs { tern: self.dirs.tern.clone(), omp: Some(source) };
				let themes = entry.insert(Self::load_from(dirs));
				if let Some(wake) = &self.wake {
					themes.watch(wake.clone());
				}
				themes
			},
		};
		themes.get(themes.chosen(dark, None))
	}

	/// Counts changes to the catalog (its indices may have moved) or
	/// omp's choice since launch ([`Self::poll`]).
	pub const fn generation(&self) -> u64 {
		self.generation
	}

	/// Where omp's configuration is read from (`None`: nowhere, built-ins
	/// only).
	pub const fn source(&self) -> Option<&Source> {
		self.dirs.omp.as_ref()
	}

	/// Reads omp's themes and choice from `omp` from now on (the omp folder
	/// setting changed): the catalog and omp's choice are read again, and
	/// the worker starts over watching the new folder, woken by `wake`
	/// (`None` before the window routes wakes: [`Self::watch`] starts it
	/// then). Nothing changes while the folder stays.
	pub fn set_source(&mut self, omp: Option<Source>, wake: Option<Wake>) {
		if self.dirs.omp == omp {
			return;
		}
		self.dirs.omp = omp;
		self.stamp = stamp(&self.dirs);
		let (list, config) = read(&self.dirs);
		self.list = list;
		self.omp = config.unwrap_or_default();
		self.generation += 1;
		self.watcher = None;
		if let Some(wake) = wake {
			self.watch(wake);
		}
	}

	/// Watches Tern's CSS themes and omp's themes and config for settled
	/// changes.
	///
	/// File-system events start a 400 ms settle, with a slow safety poll for
	/// volumes without events. `wake` wakes the window so [`Self::poll`] can
	/// read the files once they have been still for one look.
	pub fn watch(&mut self, wake: Wake) {
		self.wake = Some(wake.clone());
		if self.dirs == Dirs::default() || self.watcher.is_some() {
			return;
		}
		let (dirs, last) = (self.dirs.clone(), self.stamp.clone());
		let changed = Arc::new(AtomicBool::new(false));
		let flag = Arc::clone(&changed);
		let (stop, stopped) = flume::bounded(1);
		let spawned = stencil_thread::Builder::new("tern-themes", stencil_thread::Qos::Background)
			.spawn(move || Watcher::run(&dirs, last, &flag, &wake, &stopped));
		match spawned {
			Ok(thread) => {
				self.watcher = Some(Watcher { changed, stop, thread: Some(thread) });
			},
			Err(error) => tracing::error!(error = %error, "cannot start theme watcher"),
		}
	}

	/// Reads the theme and settings files again when the worker saw them
	/// change, the profiles' too ([`Self::shown_by`]); true when a catalog
	/// or an omp choice changed.
	pub fn poll(&mut self) -> bool {
		let profiles = self
			.profiles
			.values_mut()
			.fold(false, |changed, themes| themes.poll() | changed);
		let own = self
			.watcher
			.as_ref()
			.is_some_and(|watcher| watcher.changed.swap(false, Ordering::Relaxed))
			&& self.reload();
		own | profiles
	}

	/// Reads the catalog again and takes `config.yml`'s choice (an
	/// unparsable file chooses nothing new); true when either changed. A
	/// theme just written (an import) is listed at once, before the worker
	/// sees its file settle.
	pub fn reload(&mut self) -> bool {
		self.stamp = stamp(&self.dirs);
		let (list, config) = read(&self.dirs);
		let mut changed = list != self.list;
		self.list = list;
		if let Some(config) = config
			&& config != self.omp
		{
			self.omp = config;
			changed = true;
		}
		self.generation += u64::from(changed);
		changed
	}

	/// Theme `index`.
	pub fn get(&self, index: usize) -> Option<&Theme> {
		self.list.get(index)
	}

	/// Every theme, by name.
	pub fn iter(&self) -> std::slice::Iter<'_, Theme> {
		self.list.iter()
	}

	/// The looks of appearance `dark`, with their indices, in catalog order.
	pub fn looks(&self, dark: bool) -> impl Iterator<Item = (usize, &Theme)> {
		self
			.list
			.iter()
			.enumerate()
			.filter(move |(_, t)| t.dark == dark)
	}

	/// Every theme's id, once each, in catalog order: what the dark and light
	/// theme settings take.
	pub fn ids(&self) -> Vec<&str> {
		let mut ids: Vec<&str> = self.list.iter().map(|t| t.id.as_str()).collect();
		ids.dedup();
		ids
	}

	/// The index of the look for appearance `dark` of the theme `name` names
	/// (case-insensitively): its id, its title, or omp's name of one of its
	/// looks (`dark-nord` finds Nord's light look for the light appearance);
	/// `None` when no theme is called that or it has no look for `dark`.
	pub fn find(&self, name: &str, dark: bool) -> Option<usize> {
		found(&self.list, name.trim(), dark)
	}

	/// The index of the look `name` names, preferring appearance `dark`:
	/// the look omp calls `name` (`light-arctic` is that one, whatever
	/// `dark` is), else the theme's look for `dark`, else its other one
	/// ([`Self::find`]). For names typed to automation.
	pub fn look(&self, name: &str, dark: bool) -> Option<usize> {
		let name = name.trim();
		named(&self.list, name)
			.or_else(|| found(&self.list, name, dark))
			.or_else(|| found(&self.list, name, !dark))
	}

	/// What omp's configuration chooses.
	pub const fn omp(&self) -> &Choice {
		&self.omp
	}

	/// The index of the look for appearance `dark`: of `pinned` (Tern's own
	/// choice, a theme id), else of omp's choice, else of omp's default,
	/// else the first look of that appearance; a theme that no longer exists
	/// or has no look for `dark` falls through ([`Self::find`]).
	pub fn chosen(&self, dark: bool, pinned: Option<&str>) -> usize {
		let default = if dark { DEFAULT_DARK } else { DEFAULT_LIGHT };
		[pinned, self.omp.get(dark), Some(default)]
			.into_iter()
			.flatten()
			.find_map(|name| self.find(name, dark))
			.or_else(|| self.looks(dark).next().map(|(i, _)| i))
			.unwrap_or(0)
	}
}

impl std::fmt::Debug for Themes {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Themes")
			.field("list", &self.list)
			.field("omp", &self.omp)
			.field("dirs", &self.dirs)
			.field("generation", &self.generation)
			.field("profiles", &self.profiles)
			.finish_non_exhaustive()
	}
}

impl<'a> IntoIterator for &'a Themes {
	type IntoIter = std::slice::Iter<'a, Theme>;
	type Item = &'a Theme;

	fn into_iter(self) -> Self::IntoIter {
		self.iter()
	}
}

/// The built-in themes plus the user's from `dirs`, and the choice of omp's
/// settings file: `None` when that is present but unparsable, default when
/// absent. A user theme that shares a built-in's name is skipped, as omp
/// does, and so is one of omp's that shares a name with one of Tern's;
/// unreadable ones are left out. A user theme whose theme a built-in also
/// has a look of for its appearance (a light `paper.css` and the built-in
/// `light-paper`) takes that look's place ([`shadow`]).
fn read(dirs: &Dirs) -> (Vec<Theme>, Option<Choice>) {
	let _span = tracing::debug_span!("themes_load", dirs = ?dirs).entered();
	let mut list = BUILTIN.clone();
	let mut sheets: Vec<(String, PathBuf, css::Sheet)> = Vec::new();
	for (name, path) in dirs.themes() {
		let taken = |list: &[Theme]| list.iter().any(|t| t.name == name);
		if taken(&list) || sheets.iter().any(|(n, ..)| *n == name) {
			continue;
		}
		if path.extension().is_some_and(|e| e == "css") {
			sheets.extend(read_sheet(&path).map(|sheet| (name, path, sheet)));
			continue;
		}
		let Some(json) = std::fs::read(&path)
			.inspect_err(|error| {
				tracing::warn!(path = %path.display(), error = %error, "cannot read theme");
			})
			.ok()
			.and_then(|text| {
				serde_json::from_slice::<Json>(&text)
					.inspect_err(|error| {
						tracing::warn!(
							path = %path.display(),
							line = error.line(),
							column = error.column(),
							"cannot parse theme"
						);
					})
					.ok()
			})
		else {
			continue;
		};
		let (dark, variant) = derive(&json);
		list.push(Theme::new(name, dark, variant, Some(path), None));
	}
	layer(&mut list, sheets);
	shadow(&mut list);
	sort(&mut list);
	let config = dirs
		.omp
		.iter()
		.flat_map(|source| CONFIGS.iter().map(|name| source.dir.join(name)))
		.find_map(|path| std::fs::read_to_string(path).ok())
		.map_or_else(|| Some(Choice::default()), |text| choice(&text, &list));
	(list, config)
}

/// CSS theme file `path`, parsed; `None` (and a warning) when it cannot be
/// read or its `@import` is malformed. Its CSS errors are logged, the
/// declarations they name left out.
fn read_sheet(path: &Path) -> Option<css::Sheet> {
	let warn = |error: &dyn std::fmt::Display| {
		tracing::warn!(path = %path.display(), error = %error, "cannot read theme");
	};
	let text = std::fs::read_to_string(path)
		.inspect_err(|e| warn(e))
		.ok()?;
	let (sheet, errors) = css::Sheet::parse(&text, &path.display().to_string())
		.inspect_err(|e| warn(e))
		.ok()?;
	for error in errors {
		tracing::warn!(error = %error, "theme CSS left out");
	}
	Some(sheet)
}

/// Adds Tern's CSS themes `pending` (name, file, sheet) to `list`, each
/// over its base: the theme its `@import` names (one of `list`, another
/// CSS theme included), else omp's default for its appearance. A theme
/// whose base is missing, or leads back to itself, is left out.
fn layer(list: &mut Vec<Theme>, mut pending: Vec<(String, PathBuf, css::Sheet)>) {
	let mut layered: BTreeMap<String, css::Sheet> = BTreeMap::new();
	while let Some(at) = pending.iter().position(|(_, _, s)| {
		s.base
			.as_deref()
			.is_none_or(|base| named(&list[..], base).is_some())
	}) {
		let (name, path, mut sheet) = pending.swap_remove(at);
		let default = if sheet.dark.unwrap_or(true) {
			DEFAULT_DARK
		} else {
			DEFAULT_LIGHT
		};
		let Some(base) = named(list, sheet.base.as_deref().unwrap_or(default)).map(|i| &list[i])
		else {
			continue;
		};
		if let Some(below) = layered.get(&base.name) {
			sheet.over(below);
		}
		let dark = sheet.dark.unwrap_or(base.dark);
		let variant = sheet.apply(base.variant, dark);
		let overlay = match &base.sheet {
			Some(below) => format!("{below}\n{}", sheet.body),
			None => sheet.body.clone(),
		};
		list.push(Theme::new(name.clone(), dark, variant, Some(path), Some(overlay.into())));
		layered.insert(name, sheet);
	}
	for (_, path, sheet) in pending {
		tracing::warn!(
			path = %path.display(),
			base = sheet.base.as_deref().unwrap_or_default(),
			"theme left out: its @import names no theme, or leads back to it"
		);
	}
}

/// The index of the look of `list` omp calls `name` (case-insensitively).
fn named(list: &[Theme], name: &str) -> Option<usize> {
	list.iter().position(|t| t.name.eq_ignore_ascii_case(name))
}

/// The index of the look of `list` for appearance `dark` of the theme
/// `name` names ([`Themes::find`]).
fn found(list: &[Theme], name: &str, dark: bool) -> Option<usize> {
	let id = list
		.iter()
		.find(|t| t.name.eq_ignore_ascii_case(name) || t.title.eq_ignore_ascii_case(name))
		.map_or_else(|| id_of(name), |t| t.id.as_str());
	list
		.iter()
		.position(|t| t.dark == dark && t.id.eq_ignore_ascii_case(id))
}

/// Leaves one look per theme and appearance: a user's over a built-in's,
/// else the one read first (Tern's folder before omp's). Before [`sort`].
fn shadow(list: &mut Vec<Theme>) {
	list.sort_by_key(|t| t.path.is_none());
	let mut seen = stencil_hash::HashSet::default();
	for left in list.extract_if(.., |t| !seen.insert((t.id.to_ascii_lowercase(), t.dark))) {
		tracing::info!(name = %left.name, theme = %left.title, "look shadowed by a user theme");
	}
}

/// Orders the catalog by title (case-insensitively), a theme's dark look
/// before its light one, so a theme's looks sit together.
fn sort(list: &mut [Theme]) {
	fn fold(t: &Theme) -> impl Iterator<Item = char> + '_ {
		t.title.chars().flat_map(char::to_lowercase)
	}
	list.sort_by(|a, b| {
		fold(a)
			.cmp(fold(b))
			.then_with(|| a.id.cmp(&b.id))
			.then(b.dark.cmp(&a.dark))
	});
}

/// One catalog's event-driven worker, stopped and joined when the catalog goes.
struct Watcher {
	/// Files have settled and the UI can read them.
	changed: Arc<AtomicBool>,
	/// Wakes the worker immediately on drop.
	stop:    flume::Sender<()>,
	/// Joined before the catalog finishes dropping or switches its source.
	thread:  Option<JoinHandle<()>>,
}

/// Buffered events delivered by OS file/tree watches before the worker wakes.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Default)]
struct WatchPending {
	/// Needs a full directory rescan (a theme folder changed or appeared).
	rescan: bool,
	/// Specific tracked files whose content or metadata changed.
	files:  Vec<PathBuf>,
}

/// Per-folder watch state on desktop: uses `stencil_os::watch::tree` when
/// the folder exists (avoiding watching `folder.parent()` via `FileSet`) and
/// falls back to watching the missing path on `FileWatch` until created.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct FolderWatch {
	/// Normalized absolute path matching `TreeWatch` and `FileWatch` events.
	abs:            PathBuf,
	/// Active directory-granularity watch while `abs.is_dir()` holds.
	tree:           Option<stencil_os::watch::TreeWatch>,
	/// Whether `abs` is currently registered on `FileWatch` while absent.
	absent_watched: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl FolderWatch {
	/// Normalizes `path` the same way `stencil_os::watch::tree` normalizes its
	/// root.
	fn new(path: &Path) -> Self {
		let abs = std::path::absolute(path)
			.map_or_else(|_| path.to_path_buf(), |p| p.components().collect());
		Self { abs, tree: None, absent_watched: false }
	}
}

/// Reconciles `folders` with disk state, returning whether all OS watches are
/// live.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn sync_folders(
	folders: &mut [FolderWatch],
	watch: Option<&stencil_os::watch::FileWatch>,
	pending: &Arc<Mutex<WatchPending>>,
	signal: &flume::Sender<()>,
) -> bool {
	let mut all_live = watch.is_some();
	for folder in folders {
		if folder.abs.is_dir() {
			if folder.absent_watched {
				if let Some(watch) = watch {
					watch.remove(&folder.abs);
				}
				folder.absent_watched = false;
			}
			if folder.tree.is_none() {
				let abs = folder.abs.clone();
				let pending = Arc::clone(pending);
				let notify = signal.clone();
				let sink = move |events: Vec<stencil_os::watch::Event>| {
					let relevant = events.iter().any(|event| match event {
						stencil_os::watch::Event::Dir(p) => *p == abs,
						stencil_os::watch::Event::Rescan(_)
						| stencil_os::watch::Event::File(_)
						| stencil_os::watch::Event::Removed(_) => true,
					});
					if relevant {
						pending.lock().rescan = true;
						let _ = notify.try_send(());
					}
				};
				match stencil_os::watch::tree(&folder.abs, Duration::from_millis(50), sink) {
					Ok(tree) => folder.tree = Some(tree),
					Err(error) => tracing::debug!(
						dir = %folder.abs.display(),
						%error,
						"theme folder tree watch unavailable",
					),
				}
			}
			if let Some(tree) = &folder.tree {
				all_live &= tree.live();
			} else {
				all_live = false;
			}
		} else {
			folder.tree = None;
			if !folder.absent_watched
				&& let Some(watch) = watch
			{
				watch.add(&folder.abs);
				folder.absent_watched = true;
			}
		}
	}
	all_live
}

impl Watcher {
	/// Watches folders and their theme files, settling events before waking the
	/// UI.
	fn run(
		dirs: &Dirs,
		mut last: Stamp,
		changed: &AtomicBool,
		wake: &Wake,
		stop: &flume::Receiver<()>,
	) {
		let (signal, events) = flume::bounded::<()>(1);
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		let pending = Arc::new(Mutex::new(WatchPending::default()));
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		let mut folders: Vec<FolderWatch> = dirs
			.tern
			.iter()
			.cloned()
			.chain(dirs.omp.iter().map(|source| source.dir.join("themes")))
			.map(|path| FolderWatch::new(&path))
			.collect();
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		let watch = {
			let folder_paths: Vec<PathBuf> = folders.iter().map(|f| f.abs.clone()).collect();
			let pending = Arc::clone(&pending);
			let notify = signal.clone();
			stencil_os::watch::files(Duration::from_millis(50), move |batch| {
				let mut state = pending.lock();
				let mut woke = false;
				for event in batch {
					match event {
						stencil_os::watch::Event::File(path) => {
							if folder_paths.contains(&path) {
								state.rescan = true;
							} else if !state.files.contains(&path) {
								state.files.push(path);
							}
							woke = true;
						},
						stencil_os::watch::Event::Removed(path) => {
							state.rescan = true;
							if !folder_paths.contains(&path) && !state.files.contains(&path) {
								state.files.push(path);
							}
							woke = true;
						},
						stencil_os::watch::Event::Dir(_) | stencil_os::watch::Event::Rescan(_) => {
							state.rescan = true;
							woke = true;
						},
					}
				}
				drop(state);
				if woke {
					let _ = notify.try_send(());
				}
			})
			.map_err(|error| tracing::warn!(%error, "theme watch unavailable; polling"))
			.ok()
		};
		// Keep the event receiver connected even when only polling is available.
		let signal = signal;
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		let mut all_live = {
			if let Some(watch) = &watch {
				for (path, ..) in &last {
					watch.add(path);
				}
			}
			sync_folders(&mut folders, watch.as_ref(), &pending, &signal)
		};
		// Check once after arming, closing the gap between loading and watching.
		let mut safety = Instant::now();
		let mut settle = None;
		loop {
			let due = settle.map_or(safety, |due: Instant| due.min(safety));
			let event = match flume::Selector::new()
				.recv(stop, |_| false)
				.recv(&events, |_| true)
				.wait_timeout(due.saturating_duration_since(Instant::now()))
			{
				Ok(false) => break,
				Ok(true) => true,
				Err(_) => false,
			};
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			let (rescan, changed_files) = if event {
				let mut state = pending.lock();
				(std::mem::take(&mut state.rescan), std::mem::take(&mut state.files))
			} else {
				(true, Vec::new())
			};
			#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
			let _ = (event, &signal);
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			let now = if rescan {
				all_live = sync_folders(&mut folders, watch.as_ref(), &pending, &signal);
				stamp(dirs)
			} else {
				let mut updated = last.clone();
				for path in &changed_files {
					if let Ok(idx) = updated.binary_search_by(|entry| entry.0.cmp(path)) {
						let meta = std::fs::metadata(path).ok();
						let (modified, len) = meta_stamp(meta.as_ref());
						updated[idx].1 = modified;
						updated[idx].2 = len;
					} else {
						all_live = sync_folders(&mut folders, watch.as_ref(), &pending, &signal);
						updated = stamp(dirs);
						break;
					}
				}
				updated
			};
			#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
			let now = stamp(dirs);
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			if let Some(watch) = &watch {
				for (path, ..) in &now {
					if last.binary_search_by(|entry| entry.0.cmp(path)).is_err() {
						watch.add(path);
					}
				}
				for (path, ..) in &last {
					if now.binary_search_by(|entry| entry.0.cmp(path)).is_err() {
						watch.remove(path);
					}
				}
			}
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			let file_event = !changed_files.is_empty();
			#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
			let file_event = false;
			let at = Instant::now();
			if file_event || now != last {
				changed.store(false, Ordering::Relaxed);
				settle = Some(at + WATCH);
			} else if settle.is_some_and(|due| at >= due) {
				settle = None;
				changed.store(true, Ordering::Relaxed);
				wake.wake();
			}
			last = now;
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			let poll_interval = if all_live { SAFETY_POLL } else { FALLBACK_POLL };
			#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
			let poll_interval = SAFETY_POLL;
			if at >= safety {
				safety = at + poll_interval;
			} else {
				#[cfg(any(target_os = "macos", target_os = "linux", windows))]
				{
					safety = safety.min(at + poll_interval);
				}
			}
		}
	}
}

impl Drop for Watcher {
	fn drop(&mut self) {
		let _ = self.stop.try_send(());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// Extracts `(modified, len)` from file metadata.
fn meta_stamp(meta: Option<&std::fs::Metadata>) -> (Option<SystemTime>, u64) {
	let modified = meta.and_then(|m| m.modified().ok());
	let len = meta.map_or(0, std::fs::Metadata::len);
	(modified, len)
}

/// Appends `(path, modified, len)` for each `<name>.<ext>` entry in `dir`,
/// reading `DirEntry::metadata()` directly unless the entry is a symlink.
fn scan_dir(dir: &Path, ext: &str, out: &mut Stamp) {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let name = entry.file_name();
		let name = Path::new(&name);
		if name.extension().is_none_or(|e| e != ext)
			|| name.file_stem().and_then(|s| s.to_str()).is_none()
		{
			continue;
		}
		let path = entry.path();
		let meta = match entry.file_type() {
			Ok(ft) if !ft.is_symlink() => entry.metadata().ok(),
			_ => std::fs::metadata(&path).ok(),
		};
		let (modified, len) = meta_stamp(meta.as_ref());
		out.push((path, modified, len));
	}
}

/// The files under `dirs` as they are now: omp's settings files and the
/// theme files ([`Dirs::themes`]).
fn stamp(dirs: &Dirs) -> Stamp {
	let mut files = Stamp::new();
	if let Some(source) = &dirs.omp {
		for name in CONFIGS {
			let path = source.dir.join(name);
			let meta = std::fs::metadata(&path).ok();
			let (modified, len) = meta_stamp(meta.as_ref());
			files.push((path, modified, len));
		}
		scan_dir(&source.dir.join("themes"), "json", &mut files);
	}
	if let Some(dir) = &dirs.tern {
		scan_dir(dir, "css", &mut files);
		scan_dir(dir, "json", &mut files);
	}
	files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
	files
}

/// `tern themes`: every built-in theme's resolved colors as one JSON array
/// on standard output.
///
/// Each look has `name` (omp's), `id` and `title` (its theme's), `dark`,
/// and `tokens` (the custom properties the view sets, `--omp-*`
/// included), for the theme gallery's contrast audit.
/// `tern themes import …` imports a terminal color scheme
/// (`import::main`, desktop only).
pub fn main() -> std::process::ExitCode {
	#[cfg(desktop)]
	if std::env::args().nth(2).as_deref() == Some("import") {
		return import::main();
	}
	let themes: Vec<Value> = BUILTIN
		.iter()
		.map(|t| {
			let tokens: serde_json::Map<String, Value> = t
				.variant
				.tokens()
				.chain(
					t.variant
						.omp_tokens()
						.filter_map(|(name, color)| Some((name, color?.opaque()))),
				)
				.map(|(name, color)| {
					// Export the resolved face image, as before, not its stylesheet
					// input.
					if name == GRAD_FACE_COLOR {
						let image = match color {
							Rgba8::TRANSPARENT => "linear-gradient(transparent, transparent)",
							c if c == Rgb8::WHITE.opaque() => "linear-gradient(#ffffff, #ffffff)",
							_ => "linear-gradient(#000000, #000000)",
						};
						("--tn-grad-face".to_owned(), Value::String(image.to_owned()))
					} else {
						(name.to_owned(), Value::String(color.rgb().to_string()))
					}
				})
				.collect();
			serde_json::json!({
				"name": t.name,
				"id": t.id,
				"title": t.title,
				"dark": t.dark,
				"tokens": tokens,
			})
		})
		.collect();
	stencil_trace::outln!("{}", Value::Array(themes));
	std::process::ExitCode::SUCCESS
}

/// The parsed built-in themes, in catalog order ([`sort`]).
static BUILTIN: LazyLock<Vec<Theme>> = LazyLock::new(|| {
	/// `themes/omp.json`.
	#[derive(Deserialize)]
	struct Bundle {
		/// Theme files by name.
		themes: BTreeMap<String, Json>,
	}
	let replaced = std::env::var_os(BUNDLE_ENV).and_then(|path| {
		std::fs::read_to_string(&path)
			.map_err(|e| e.to_string())
			.and_then(|text| serde_json::from_str::<Bundle>(&text).map_err(|e| e.to_string()))
			.inspect_err(|e| tracing::warn!(path = %path.display(), "{BUNDLE_ENV}: {e}"))
			.ok()
	});
	let bundle = replaced.unwrap_or_else(|| {
		serde_json::from_str(BUNDLE)
			.unwrap_or_else(|e| unreachable!("themes/omp.json is generated and parses: {e}"))
	});
	let mut list: Vec<Theme> = bundle
		.themes
		.into_iter()
		.map(|(name, json)| {
			let (dark, variant) = derive(&json);
			Theme::new(name, dark, variant, None, None)
		})
		.collect();
	sort(&mut list);
	list
});

/// omp's `theme` setting in `config.yml`: `theme: {dark: …, light: …}`,
/// or the older single name, which fills the slot of its own appearance;
/// `None` when the file is not a YAML document (say, half written).
fn choice(yaml: &str, themes: &[Theme]) -> Option<Choice> {
	let doc = yaml_rust::YamlLoader::load_from_str(yaml)
		.ok()
		.and_then(|docs| docs.into_iter().next())?;
	let theme = &doc["theme"];
	if let Some(name) = theme.as_str() {
		let dark = themes
			.iter()
			.find(|t| t.name == name)
			.is_none_or(|t| t.dark);
		let name = Some(name.to_owned());
		return Some(if dark {
			Choice { dark: name, light: None }
		} else {
			Choice { dark: None, light: name }
		});
	}
	let slot = |key: &str| theme[key].as_str().map(str::to_owned);
	Some(Choice { dark: slot("dark"), light: slot("light") })
}

/// An omp theme file (`packages/tui/src/theme/schema.ts`).
#[derive(Deserialize)]
struct Json {
	/// Named colors the tokens may refer to.
	#[serde(default)]
	vars:     BTreeMap<String, Value>,
	/// Text and fill tokens (omp requires them; Tern grows what is missing).
	#[serde(default)]
	colors:   BTreeMap<String, Value>,
	/// The HTML export's surfaces (`pageBg`, `cardBg`, `infoBg`).
	#[serde(default)]
	export:   BTreeMap<String, Value>,
	/// The terminal the theme was made for.
	#[serde(default)]
	terminal: Terminal,
}

/// A theme's `terminal` section: the terminal it was made for, every field
/// optional and resolved like a token.
///
/// omp's TUI draws on whatever background the terminal has, so most themes
/// leave this out and [`derive`] grows it; a theme ported from a known
/// scheme (GitHub, Nord, Celestial, …) names that scheme's own.
#[derive(Default, Deserialize)]
struct Terminal {
	/// Terminal background, also the panel behind it.
	background: Option<Value>,
	/// Default text color.
	foreground: Option<Value>,
	/// The cursor block (else the accent).
	cursor:     Option<Value>,
	/// ANSI colors 0–15.
	ansi:       Option<[Value; 16]>,
}

impl Json {
	/// Token `token`, resolved: `#hex`, a 256-color index, or a var name
	/// (optionally `$`-prefixed) followed through `vars`, then through the
	/// other tokens. `None` for `""` (the terminal default) and anything
	/// unresolvable.
	fn color(&self, token: &str) -> Option<Rgb8> {
		self.resolve(self.colors.get(token)?, 0)
	}

	/// Export surface `key`, resolved like [`Self::color`].
	fn export(&self, key: &str) -> Option<Rgb8> {
		self.resolve(self.export.get(key)?, 0)
	}

	/// A `terminal` field, resolved like [`Self::color`].
	fn terminal(&self, field: Option<&Value>) -> Option<Rgb8> {
		self.resolve(field?, 0)
	}

	/// The `terminal` section's ANSI table; `None` when absent or an entry
	/// does not resolve.
	fn ansi(&self) -> Option<[Rgb8; 16]> {
		let mut table = [Rgb8::BLACK; 16];
		for (color, value) in table.iter_mut().zip(self.terminal.ansi.as_ref()?) {
			*color = self.resolve(value, 0)?;
		}
		Some(table)
	}

	/// `value` resolved, following at most a few references.
	fn resolve(&self, value: &Value, depth: u8) -> Option<Rgb8> {
		if depth > 8 {
			return None;
		}
		match value {
			Value::Number(n) => n.as_u64().and_then(|i| u8::try_from(i).ok()).map(ansi256),
			Value::String(s) if s.starts_with('#') => Rgba8::parse_hex(s).map(Rgba8::rgb),
			Value::String(s) if !s.is_empty() => {
				let name = s.strip_prefix('$').unwrap_or(s);
				let next = self.vars.get(name).or_else(|| self.colors.get(name))?;
				self.resolve(next, depth + 1)
			},
			_ => None,
		}
	}

	/// Every chromatic color the theme's text tokens and vars name, the
	/// pool the hue-matched ANSI colors come from.
	fn palette(&self) -> Vec<Rgb8> {
		self
			.colors
			.iter()
			.filter(|(token, _)| !token.ends_with("Bg"))
			.map(|(_, v)| v)
			.chain(self.vars.values())
			.filter_map(|v| self.resolve(v, 0))
			.filter(|c| c.to_oklch().0[1] >= 0.05)
			.collect()
	}
}

/// omp's 256-color table (`paletteToRgb`): the 16 xterm defaults, the
/// 6×6×6 cube and the gray ramp.
fn ansi256(index: u8) -> Rgb8 {
	/// Indices 0–15.
	const BASE: [u32; 16] = [
		0x000000, 0x800000, 0x008000, 0x808000, 0x000080, 0x800080, 0x008080, 0xc0c0c0, 0x808080,
		0xff0000, 0x00ff00, 0xffff00, 0x0000ff, 0xff00ff, 0x00ffff, 0xffffff,
	];
	/// The cube's channel levels.
	const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
	match index {
		0..16 => Rgb8::from_u32(BASE[usize::from(index)]),
		16..232 => {
			let n = usize::from(index - 16);
			Rgb8::new(CUBE[n / 36], CUBE[n / 6 % 6], CUBE[n % 6])
		},
		_ => Rgb8([8 + (index - 232) * 10; 3]),
	}
}

/// The ANSI hues (Oklch) of red, green, yellow, blue, magenta and cyan.
const HUES: [f64; 6] = [27.0, 145.0, 92.0, 262.0, 330.0, 205.0];

/// How far (degrees) a theme color's hue may sit from an ANSI hue and
/// still stand for it.
const HUE_REACH: f64 = 40.0;

/// Orange's Oklch hue, between [`HUES`]' red and yellow.
const ORANGE: f64 = 55.0;

/// How far (degrees) a theme color may sit from [`ORANGE`] and still be its
/// orange: narrow enough that its red and yellow are not.
const ORANGE_REACH: f64 = 15.0;

/// Readable activity ink: the theme's orange when unoccupied, else a cool
/// information hue distinct from focus, failure, warning and success.
///
/// It keeps further from the warning than from focus and failure: work that
/// runs must not read as work that waits on you, and an orange beside an
/// amber does.
fn live(orange: Rgb8, blue: Rgb8, cyan: Rgb8, taken: [Rgb8; 4], bg: Rgb8) -> Rgb8 {
	let taken = taken.map(|c| c.to_oklch());
	let clearance = |h| {
		taken
			.iter()
			.zip([15.0, 15.0, 40.0, 40.0])
			.fold(180.0_f64, |gap, (t, min)| {
				if t.0[1] < 0.05 {
					gap
				} else {
					gap.min(hue_gap(h, t.0[2]) - min)
				}
			})
	};
	// A warm accent or warning can occupy the whole orange band. In that case
	// use the theme's cool information hue, never its magenta/error family.
	for c in [orange, blue, cyan] {
		let c = c.with_contrast(bg, 4.5);
		let lch = c.to_oklch();
		let hue = lch.0[2];
		if ((30.0..=85.0).contains(&hue) || (185.0..=280.0).contains(&hue))
			&& lch.0[1] >= 0.07
			&& clearance(hue) >= 0.0
		{
			return c;
		}
	}
	// Monochrome schemes and palettes whose blue is actually violet need a
	// separate activity color. Pick the cool hue furthest from the occupied
	// roles, then fit only its lightness to the surface.
	let h = (185..=275)
		.step_by(5)
		.map(f64::from)
		.max_by(|&a, &b| clearance(a).total_cmp(&clearance(b)))
		.expect("nonempty hue range");
	let l = if bg.relative_luminance() < 0.179 {
		0.76
	} else {
		0.52
	};
	lch(l, 0.13, h).with_contrast(bg, 4.5)
}

/// The stops of an agent's glow (`themes.css`) between `accent` and `live`,
/// 40%, 50% and 75% of the way round the hue circle on the arc that stays
/// clear of green, which would read as done. A gray end has no hue, so it
/// takes the other's; CSS counts a near-gray's faint hue and would mix
/// toward it across green, so no stop is left for it to mix.
fn glow(accent: Rgb8, live: Rgb8) -> [Rgb8; 3] {
	/// Between [`HUES`]' yellow and green; exactly one arc crosses it.
	const LIME: f64 = 118.0;
	let (Oklch([l1, c1, h1]), Oklch([l2, c2, h2])) = (accent.to_oklch(), live.to_oklch());
	let (h1, h2) = (if c1 < 0.01 { h2 } else { h1 }, if c2 < 0.01 { h1 } else { h2 });
	let up = (h2 - h1).rem_euclid(360.0);
	let arc = if (LIME - h1).rem_euclid(360.0) < up {
		up - 360.0
	} else {
		up
	};
	[0.4, 0.5, 0.75].map(|t: f64| {
		lch((l2 - l1).mul_add(t, l1), (c2 - c1).mul_add(t, c1), arc.mul_add(t, h1).rem_euclid(360.0))
	})
}

/// The theme's orange, the hue ANSI lacks: the palette color nearest it
/// (catppuccin's peach, nord's aurora orange), else the theme's own `red`
/// and `yellow` blended.
fn orange(pool: &[Rgb8], red: Rgb8, yellow: Rgb8) -> Rgb8 {
	pool
		.iter()
		.copied()
		.map(|c| (hue_gap(c.to_oklch().0[2], ORANGE), c))
		.filter(|&(gap, _)| gap <= ORANGE_REACH)
		.min_by(|a, b| a.0.total_cmp(&b.0))
		.map_or_else(|| mix(red, yellow, 0.5), |(_, c)| c)
}

/// `L C H` as sRGB bytes.
fn lch(l: f64, c: f64, h: f64) -> Rgb8 {
	Rgb8::from_oklch(Oklch([l, c, h]))
}

/// `a` moved towards `b` by `t` (0–1) in Oklab: perceptually even blends
/// of text into its background.
pub fn mix(a: Rgb8, b: Rgb8, t: f64) -> Rgb8 {
	let (Oklab(x), Oklab(y)) = (a.to_oklch().to::<Oklab>(), b.to_oklch().to::<Oklab>());
	let lerp = |i: usize| (y[i] - x[i]).mul_add(t, x[i]);
	Rgb8::from_oklch(Oklab([lerp(0), lerp(1), lerp(2)]).to())
}

/// The shorter angle between hues `a` and `b` (degrees).
fn hue_gap(a: f64, b: f64) -> f64 {
	((a - b + 540.0).rem_euclid(360.0) - 180.0).abs()
}

/// The least contrast of chrome text on what it sits on: primary, secondary
/// and meta (WCAG AA).
const TEXT_CONTRAST: f64 = 4.5;

/// The least contrast of the faint tier: disabled text and placeholders.
const FAINT_CONTRAST: f64 = 2.3;

/// The brightest a desktop gets behind a dark see-through page: a white
/// window through macOS's dark material. Pure white would leave no room to
/// rank the text over it.
const BRIGHT_DESKTOP: Rgb8 = Rgb8::new(167, 167, 167);

/// The least contrast each text tier ([`Variant::glass_inks`]) keeps on a
/// see-through page over the desktop that hides it best: falling, so the
/// tiers stay apart where the text has little room left.
const GLASS_CONTRAST: [f64; 4] = [TEXT_CONTRAST, 3.7, 3.1, 2.5];

/// The most chroma a chrome text tier keeps (Oklch): gruvbox's warm grays
/// pass, a saturated purple turns into a tinted gray.
const TIER_CHROMA: f64 = 0.03;

/// The theme's selected-row surface: always a neutral lift of the panel
/// toward its ink (chroma tamed, never the theme's authored, often
/// accent-colored, `selectedBg`), eased toward the panel only when ink
/// stops reading on it.
fn selection_face(bg: Rgb8, inks: [Rgb8; 4]) -> Rgb8 {
	let face = tame(mix(bg, inks[0], 0.14));
	let reads = |on| inks.iter().all(|&c| c.contrast(on) >= 4.5);
	if reads(face) {
		return face;
	}
	(1..16)
		.map(|i| mix(face, bg, f64::from(i) / 16.0))
		.find(|&c| reads(c))
		.unwrap_or(bg)
}

/// Graphics need 3:1, not the 4.5:1 required of text. On paper, reclaim
/// lightness and in-gamut chroma for small colored marks without changing
/// the theme's hue or making naturally soft palettes neon.
fn graphic_ink(color: Rgb8, on: Rgb8, dark: bool) -> Rgb8 {
	let candidate = if dark {
		color
	} else {
		let Oklch([l, c, h]) = color.to_oklch();
		lch((l + 0.13).min(0.83), (c * 1.25).min(0.21), h)
	};
	candidate.with_contrast(on, 3.0)
}

/// `c` with its chroma capped at [`TIER_CHROMA`].
fn tame(c: Rgb8) -> Rgb8 {
	let Oklch([l, ch, h]) = c.to_oklch();
	lch(l, ch.min(TIER_CHROMA), h)
}

/// `top` at alpha `a` over `bottom`, blended in sRGB as the window server
/// and the renderer do.
fn over(top: Rgb8, bottom: Rgb8, a: f32) -> Rgb8 {
	Rgb8(std::array::from_fn(|i| {
		let (t, b) = (f32::from(top.0[i]), f32::from(bottom.0[i]));
		(t - b).mul_add(a, b).round() as u8
	}))
}

/// Strengthens a chrome tier without weakening the tier below it. A theme
/// with no remaining contrast headroom may share an ink across tiers.
fn above(candidate: Rgb8, below: Rgb8, surfaces: &[Rgb8]) -> Rgb8 {
	let stronger = surfaces.iter().fold(candidate, |ink, &on| {
		let ceiling = Rgb8::BLACK.contrast(on).max(Rgb8::WHITE.contrast(on));
		ink.with_contrast(on, (below.contrast(on) + 0.35).min(ceiling))
	});
	if surfaces
		.iter()
		.all(|&on| stronger.contrast(on) >= below.contrast(on))
	{
		stronger
	} else {
		below
	}
}

/// Gradient foreground and, when no single ink reads across it, a neutral
/// control face. Component minima conservatively bound sRGB interpolation's
/// darkest interior; white's worst contrast is at the brighter endpoint.
fn gradient_label(stops: [Rgb8; 2]) -> (Rgb8, Option<Rgb8>) {
	let low = Rgb8(std::array::from_fn(|i| stops[0].0[i].min(stops[1].0[i])));
	let black = Rgb8::BLACK.contrast(low);
	let white = stops
		.iter()
		.map(|&c| Rgb8::WHITE.contrast(c))
		.fold(f64::MAX, f64::min);
	if black >= white {
		(Rgb8::BLACK, (black < 4.5).then_some(Rgb8::WHITE))
	} else {
		(Rgb8::WHITE, (white < 4.5).then_some(Rgb8::BLACK))
	}
}

/// Where a dark theme's chrome accent or status ink turns neon (Oklch): both
/// lighter than [`CALM_L`] and more chromatic than [`CALM_C`] (#00ff88 is
/// 0.88 / 0.23). Apple's dark system colors sit at the edge (green #30D158,
/// 0.76 / 0.21).
const CALM_L: f64 = 0.8;
/// See [`CALM_L`].
const CALM_C: f64 = 0.2;

/// `c` as a chrome accent or status ink: on a dark theme, a neon color is
/// brought down to [`CALM_L`] and [`CALM_C`] in its own hue; any other
/// color, and every light theme's, is the theme's own. Terminal colors keep
/// the theme's palette.
fn calm(c: Rgb8, dark: bool) -> Rgb8 {
	let Oklch([l, ch, h]) = c.to_oklch();
	if !dark || l <= CALM_L || ch <= CALM_C {
		return c;
	}
	lch(CALM_L, CALM_C, h)
}

/// The least Oklch chroma a chrome accent keeps: its 14% tints (constructive
/// chips, selections) must read as a hue beside the neutral `--l1` chips.
/// light's slate teal #436868 (0.042) tints to gray; raised it is #006f70.
const ACCENT_C: f64 = 0.1;

/// `c` as a chrome accent: a muted color raised to [`ACCENT_C`] in its own
/// hue and lightness (as far as sRGB reaches); a gray (no hue to raise) and
/// any more chromatic color stay the theme's own.
fn hued(c: Rgb8) -> Rgb8 {
	let Oklch([l, ch, h]) = c.to_oklch();
	if ch < 0.01 || ch >= ACCENT_C {
		return c;
	}
	lch(l, ACCENT_C, h)
}

/// `c` with its Oklch lightness moved by `dl`.
fn relit(c: Rgb8, dl: f64) -> Rgb8 {
	let Oklch([l, ch, h]) = c.to_oklch();
	lch((l + dl).clamp(0.0, 1.0), ch, h)
}

/// CIE L* steps of `--bg-1` … `--bg-6` from the background, dark looks then
/// light: sunken field, page, pane, card, raised card, popover face. Dark
/// surfaces lift toward the viewer about 3 L* a step (a popover reads as
/// floating from +8); light ones darken, so a card stays apart from a pure
/// white pane and still sits above the page.
const LADDER: [[f64; 6]; 2] =
	[[-2.5, -2.0, 0.0, 3.5, 6.5, 9.5], [-4.5, -3.5, 0.0, -1.8, -3.6, -2.0]];

/// CIE L* of `c` (0–100).
fn lightness(c: Rgb8) -> f64 {
	c.to_oklch().to::<Lab>().0[0]
}

/// `c` relit in its own Oklch hue and chroma until its CIE L* is `dl` from
/// `c`'s (below it for a negative `dl`, never past black or white).
fn stepped_lstar(c: Rgb8, dl: f64) -> Rgb8 {
	let target = (lightness(c) + dl).clamp(0.0, 100.0);
	let Oklch([l, ch, h]) = c.to_oklch();
	let (mut lo, mut hi) = if dl < 0.0 { (0.0, l) } else { (l, 1.0) };
	for _ in 0..32 {
		let mid = lo.midpoint(hi);
		if lightness(lch(mid, ch, h)) < target {
			lo = mid;
		} else {
			hi = mid;
		}
	}
	let (below, above) = (lch(lo, ch, h), lch(hi, ch, h));
	if target - lightness(below) <= lightness(above) - target {
		below
	} else {
		above
	}
}

/// A theme's [`Variant`] (and whether it is dark): its `terminal` section,
/// the rest grown from its omp tokens (see the module docs).
fn derive(json: &Json) -> (bool, Variant) {
	let token = |name: &str| json.color(name);
	let term = &json.terminal;
	let background = json
		.terminal(term.background.as_ref())
		.or_else(|| json.export("pageBg"))
		.or_else(|| token("statusLineBg"))
		.unwrap_or(Rgb8::from_u32(0x18_18_1e));
	let Oklch([bg_l, bg_c, bg_h]) = background.to_oklch();
	let dark = bg_l < 0.6;
	// Text left at the terminal default is a neutral of the background's
	// hue, as terminal schemes pair them.
	let text = json
		.terminal(term.foreground.as_ref())
		.or_else(|| token("text"))
		.unwrap_or_else(|| lch(if dark { 0.92 } else { 0.28 }, (bg_c * 0.5).min(0.012), bg_h));
	let foreground = text.with_contrast(background, 4.5);
	let mut bg = LADDER[usize::from(!dark)].map(|dl| stepped_lstar(background, dl));
	bg[2] = background;
	// What chrome text sits on: the page, the pane, a card and a popover.
	let surfaces = [bg[1], bg[2], bg[3], bg[5]];
	let ink = surfaces
		.into_iter()
		.fold(text, |c, on| c.with_contrast(on, 7.0));
	let readable = |c: Rgb8, min: f64| c.with_contrast(background, min);
	let accent_raw = token("accent")
		.or_else(|| token("borderAccent"))
		.unwrap_or(foreground);
	let accent = readable(hued(calm(accent_raw, dark)), 3.0);
	let second = token("borderAccent")
		.or_else(|| token("border"))
		.filter(|&c| c != accent_raw)
		.unwrap_or(accent_raw);
	let status = ["success", "error", "warning"]
		.map(|name| token(name).map_or(foreground, |c| readable(calm(c, dark), 3.0)));
	// The meta and faint tiers keep a hint of the theme's hue, never a
	// saturated color: synthwave's #5c2c6d `dim` as placeholder text is dark
	// purple on black. Secondary and meta text read (4.5:1) on every surface
	// they sit on: the page (sidebar, tab bar), the pane, cards and
	// popovers; the faint tier is for disabled text and placeholders.
	let legible = |c: Rgb8| {
		surfaces
			.into_iter()
			.fold(c, |c, on| c.with_contrast(on, TEXT_CONTRAST))
	};
	let muted = token("muted").map_or_else(|| mix(ink, background, 0.5), tame);
	let dim = token("dim").map_or_else(|| mix(ink, background, 0.7), tame);
	let meta = legible(muted);
	let secondary =
		above(legible(mix(ink, background, if dark { 0.25 } else { 0.32 })), meta, &surfaces);
	let tones = [secondary, meta, readable(dim, FAINT_CONTRAST)];
	// Only chrome changes: terminal text and ANSI keep their original
	// palette. Readable metadata never gets dimmed to rank it.
	let chrome_ink = above(ink, secondary, &surfaces);

	let mut ansi = json.ansi().unwrap_or_else(|| {
		grow_ansi(json, background, foreground, [status[1], status[0], status[2]], dim)
	});
	// Every color programs write text in reads as text must (4.5:1, Apple's
	// Sufficient Contrast); black on dark and white on light are the
	// background's own family, left for fills.
	for (i, c) in ansi.iter_mut().enumerate() {
		if matches!((dark, i), (true, 0) | (false, 7 | 15)) {
			continue;
		}
		*c = readable(*c, 4.5);
	}

	let accent_ink = legible(accent);
	let chrome = Chrome {
		bg,
		selection_face: selection_face(background, [chrome_ink, secondary, meta, accent_ink]),
		ink: chrome_ink,
		tones,
		accent,
		accent_ink,
		accent_fill: accent.with_contrast(Rgb8::WHITE, 4.5),
		grad: [readable(second, 3.0), accent],
		wash: [accent, second],
		status,
		live: live(
			orange(&json.palette(), ansi[1], ansi[3]),
			ansi[4],
			ansi[6],
			[accent, status[1], status[2], status[0]],
			background,
		),
	};
	let variant = Variant {
		background,
		foreground,
		cursor: readable(json.terminal(term.cursor.as_ref()).unwrap_or(accent), 4.5),
		cursor_text: background,
		selection: accent,
		ansi,
		omp: token_colors(json, &[background, chrome.bg[3], chrome.bg[5]]),
		chrome,
	};
	(dark, variant)
}

/// Whether omp token `token` draws hairlines and separators, not text: it
/// keeps 3:1 (a mark's minimum), where text keeps 4.5:1, quiet text
/// (`muted`, `dim`, comments) included.
fn hairline(token: &str) -> bool {
	token == "mdHr"
		|| token.starts_with("border")
		|| token.ends_with("Border")
		|| token.ends_with("Sep")
}

/// The theme's colors for omp's text tokens ([`Variant::omp`]), each
/// relit until it reads on every one of `grounds`.
fn token_colors(json: &Json, grounds: &[Rgb8]) -> [Option<Rgb8>; OMP_TOKENS.len()] {
	std::array::from_fn(|i| {
		let token = OMP_TOKENS[i].name;
		let color = json.color(token).filter(|_| !is_fill(token))?;
		let min = if hairline(token) { 3.0 } else { 4.5 };
		Some(
			grounds
				.iter()
				.fold(color, |c, &on| c.with_contrast(on, min)),
		)
	})
}

/// The ANSI table of a theme whose `terminal` section names none, before
/// contrast floors.
///
/// Red, green and yellow are the theme's `semantic` error, success and
/// warning colors when their hue fits, then its nearest color; blue,
/// magenta and cyan its nearest colors; every hue falls back to one grown
/// at the reds' lightness and chroma. The brights are the normals relit,
/// black, white and bright black the text's family (`dim` for bright black).
fn grow_ansi(
	json: &Json,
	background: Rgb8,
	foreground: Rgb8,
	semantic: [Rgb8; 3],
	dim: Rgb8,
) -> [Rgb8; 16] {
	let dark = background.to_oklch().0[0] < 0.6;
	let pool = json.palette();
	let (base_l, base_c) = {
		let Oklch([l, c, _]) = semantic[0].to_oklch();
		if c < 0.05 {
			if dark { (0.7, 0.13) } else { (0.52, 0.15) }
		} else {
			(l, c)
		}
	};
	let normal: [Rgb8; 6] = std::array::from_fn(|i| {
		let hue = HUES[i];
		let fits = |c: &Rgb8| hue_gap(c.to_oklch().0[2], hue) <= HUE_REACH;
		semantic
			.get(i)
			.copied()
			.filter(fits)
			.or_else(|| {
				pool.iter().copied().filter(fits).min_by(|a, b| {
					hue_gap(a.to_oklch().0[2], hue).total_cmp(&hue_gap(b.to_oklch().0[2], hue))
				})
			})
			.unwrap_or_else(|| lch(base_l, base_c, hue))
	})
	.map(|c| c.with_contrast(background, 3.0));
	let mut ansi = [Rgb8::BLACK; 16];
	for (i, &c) in normal.iter().enumerate() {
		ansi[i + 1] = c;
		ansi[i + 9] = brightened(c, if dark { 0.08 } else { 0.05 });
	}
	ansi[8] = dim;
	if dark {
		ansi[0] = mix(background, foreground, 0.2);
		ansi[7] = mix(foreground, background, 0.15);
		ansi[15] = mix(foreground, Rgb8::WHITE, 0.6);
	} else {
		ansi[0] = foreground;
		ansi[7] = mix(background, foreground, 0.25);
		ansi[15] = mix(background, foreground, 0.1);
	}
	ansi
}

/// `c` relit by up to `dl` for its bright twin, less where sRGB runs out of
/// room for its chroma: a bright yellow stays yellow instead of clipping to
/// white.
fn brightened(c: Rgb8, dl: f64) -> Rgb8 {
	let chroma = c.to_oklch().0[1];
	[1.0, 0.75, 0.5, 0.25]
		.into_iter()
		.map(|f| relit(c, dl * f))
		.find(|b| b.to_oklch().0[1] >= chroma * 0.8)
		.unwrap_or(c)
}

/// The color of the padding-box image in `themes.css`.
const GRAD_FACE_COLOR: &str = "--tn-grad-face-color";

/// `--ansi0` … `--ansi15`.
const ANSI_TOKENS: [&str; 16] = [
	"--ansi0", "--ansi1", "--ansi2", "--ansi3", "--ansi4", "--ansi5", "--ansi6", "--ansi7",
	"--ansi8", "--ansi9", "--ansi10", "--ansi11", "--ansi12", "--ansi13", "--ansi14", "--ansi15",
];

impl Variant {
	/// Whether the look is dark: light text on a dark background.
	fn is_dark(&self) -> bool {
		self.background.to_oklch().0[0] < 0.6
	}

	/// What text sits on in a see-through window whose page has `alpha`: the
	/// page and the open tab's card (`--sel-bg`), over the desktop that hides
	/// the text best, a bright one behind a dark look and black behind a
	/// light one.
	fn glass_grounds(&self, alpha: f32) -> [Rgb8; 2] {
		let dark = self.is_dark();
		let desktop = if dark { BRIGHT_DESKTOP } else { Rgb8::BLACK };
		// The window clears to the page's color and the document paints its
		// canvas over that: the desktop shows through both.
		let page = over(desktop, self.chrome.bg[1], (1.0 - alpha) * (1.0 - alpha));
		let card = over(Rgb8::WHITE, page, if dark { 0.1 } else { 1.0 });
		[page, card]
	}

	/// The color text moves toward to stand out more on this look.
	fn extreme(&self) -> Rgb8 {
		if self.is_dark() {
			Rgb8::WHITE
		} else {
			Rgb8::BLACK
		}
	}

	/// The clearest page alpha of a see-through window at which text still
	/// reads: below it not even white (black) would.
	pub fn glass_floor(&self) -> f32 {
		(0..100u8)
			.map(|percent| f32::from(percent) / 100.0)
			.find(|&alpha| {
				self
					.glass_grounds(alpha)
					.into_iter()
					.all(|on| self.extreme().contrast(on) >= TEXT_CONTRAST)
			})
			.unwrap_or(1.0)
	}

	/// The text tiers (`--tn-page-t1` … `--tn-page-t4`) of what sits on a
	/// see-through window's page of `alpha` (the tab bar, the tab column, the
	/// widget bar). `home` is the page's alpha in the default look.
	///
	/// A page as opaque as `home` or more has the theme's own inks. On a
	/// clearer one each tier moves toward white (black) only as far as it must
	/// to keep its [`GLASS_CONTRAST`], or what it had at `home` where that was
	/// less.
	pub fn glass_inks(&self, alpha: f32, home: f32) -> [Rgb8; 4] {
		let [t2, t3, t4] = self.chrome.tones;
		let own = [self.chrome.ink, t2, t3, t4];
		if alpha >= home {
			return own;
		}
		let (on, at_home) = (self.glass_grounds(alpha), self.glass_grounds(home));
		std::array::from_fn(|tier| {
			let ink = own[tier];
			// Only the open tab's title, the first tier, sits on its card.
			let grounds = if tier == 0 { 2 } else { 1 };
			let least = |ink: Rgb8, on: &[Rgb8; 2]| {
				on[..grounds]
					.iter()
					.map(|&on| ink.contrast(on))
					.fold(f64::MAX, f64::min)
			};
			let min = least(ink, &at_home).min(GLASS_CONTRAST[tier]);
			if least(ink, &on) >= min {
				return ink;
			}
			(1..24u8)
				.map(|step| mix(ink, self.extreme(), f64::from(step) / 24.0))
				.find(|&ink| least(ink, &on) >= min)
				.unwrap_or_else(|| self.extreme())
		})
	}

	/// The custom properties that apply this variant on the root element:
	/// kit tokens it sets outright, the grid's `--tv-*`/`--ansi*`, and the
	/// `--tn-*` colors `themes.css` turns into glass-aware surfaces (the
	/// page `--bg-2` is `--tn-bg-2`, the pane `--bg-3` is `--tv-bg`, each
	/// translucent on a glass window: `rgb(from var(--tn-bg-2) r g b/72%)`).
	pub fn tokens(&self) -> impl Iterator<Item = (&'static str, Rgba8)> {
		let c = &self.chrome;
		let [bg1, bg2, _, bg4, bg5, bg6] = c.bg;
		let [t2, t3, t4] = c.tones;
		let [ok, bad, warn] = c.status;
		let dark = self.is_dark();
		// The closest surface to the mark in luminance is its contrast limit.
		let (ground, _) = c
			.bg
			.map(|on| (on, on.relative_luminance()))
			.into_iter()
			.reduce(|a, b| if (a.1 < b.1) == dark { b } else { a })
			.expect("six surfaces");
		let (grad_ink, grad_face) = gradient_label(c.grad);
		let [glow_near, glow_mid, glow_far] = glow(c.accent, c.live);
		[
			("--live", c.live),
			("--live-fill", c.live.with_contrast(Rgb8::WHITE, 4.5)),
			("--tn-glow-near", glow_near),
			("--tn-glow-mid", glow_mid),
			("--tn-glow-far", glow_far),
			("--bg-1", bg1),
			("--tn-bg-2", bg2),
			("--bg-4", bg4),
			("--bg-5", bg5),
			("--bg-6", bg6),
			("--tn-sel", self.selection),
			("--tn-selection-face", c.selection_face),
			("--warn-mark", graphic_ink(warn, ground, dark)),
			("--tn-yellow-mark", graphic_ink(self.ansi[3], ground, dark)),
			("--tn-cyan-mark", graphic_ink(self.ansi[6], ground, dark)),
			("--t1", c.ink),
			("--t2", t2),
			("--t3", t3),
			("--t4", t4),
			("--accent", c.accent),
			("--accent-ink", c.accent_ink),
			("--accent-fill", c.accent_fill),
			("--a1", c.grad[0]),
			("--a2", c.grad[1]),
			("--grad-ink", grad_ink),
			("--ok", ok),
			("--bad", bad),
			("--ok-fill", ok.with_contrast(Rgb8::WHITE, 4.5)),
			("--bad-fill", bad.with_contrast(Rgb8::WHITE, 4.5)),
			("--warn", warn),
			("--warn-fill", warn.with_contrast(Rgb8::WHITE, 4.5)),
			("--tv-bg", self.background),
			("--tv-fg", self.foreground),
			("--tv-cur", self.cursor),
			("--tv-cur-ink", self.cursor_text),
			("--tv-sel-a", c.wash[0]),
			("--tv-sel-b", c.wash[1]),
		]
		.into_iter()
		.chain(ANSI_TOKENS.into_iter().zip(self.ansi))
		.map(|(name, color)| (name, color.opaque()))
		.chain([(GRAD_FACE_COLOR, grad_face.map_or(Rgba8::TRANSPARENT, Rgb8::opaque))])
	}

	/// The `--omp-<token>` properties of every omp text token
	/// ([`Self::omp`]), with `None` for the ones this theme leaves out: the
	/// view clears those, so a token the last theme set falls back to the
	/// surfaces' own colors.
	pub fn omp_tokens(&self) -> impl Iterator<Item = (&'static str, Option<Rgb8>)> + '_ {
		OMP_TOKENS
			.iter()
			.zip(self.omp.iter().copied())
			.filter(|(token, _)| !is_fill(token.name))
			.map(|(token, color)| (token.variable, color))
	}

	/// The picker's swatch strip: the six ANSI hues, then the accent.
	pub const fn swatch(&self) -> [Rgb8; 7] {
		let a = &self.ansi;
		[a[1], a[3], a[2], a[6], a[4], a[5], self.chrome.accent]
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A theme file from JSON text.
	fn json(text: &str) -> Json {
		serde_json::from_str(text).expect("theme json")
	}

	/// omp's default profile in `dir`, and no theme folder of Tern's.
	fn omp(dir: &Path) -> Dirs {
		Dirs { tern: None, omp: Some(Source { dir: dir.to_path_buf(), profile: None }) }
	}

	/// Waits until `themes` sees its files change.
	fn settle(themes: &mut Themes, what: &str) {
		let deadline = std::time::Instant::now() + Duration::from_secs(10);
		while !themes.poll() {
			assert!(std::time::Instant::now() < deadline, "{what} was never seen");
			std::thread::sleep(Duration::from_millis(20));
		}
	}

	/// The index of the look omp calls `name`, else of a look of the theme
	/// `name` names, the dark one first.
	fn look(themes: &Themes, name: &str) -> Option<usize> {
		themes.look(name, true)
	}

	/// The name of the theme chosen for appearance `dark` (nothing pinned).
	fn chosen(themes: &Themes, dark: bool) -> String {
		themes
			.get(themes.chosen(dark, None))
			.map(|t| t.name.clone())
			.expect("a theme")
	}

	/// [`Source::resolve`] over the environment `vars`.
	fn resolve(vars: &[(&str, &str)]) -> Option<Source> {
		Source::resolve(|key| {
			vars
				.iter()
				.find(|(k, _)| *k == key)
				.map(|(_, v)| OsString::from(v))
		})
	}

	#[test]
	fn omps_directory_resolves_as_omp_resolves_it() {
		let at = |dir: &str, profile: Option<&str>| {
			Some(Source { dir: PathBuf::from(dir), profile: profile.map(str::to_owned) })
		};
		let home = ("HOME", "/h");
		assert_eq!(resolve(&[]), None);
		assert_eq!(resolve(&[home]), at("/h/.omp/agent", None));
		assert_eq!(resolve(&[home, ("PI_CONFIG_DIR", ".pi")]), at("/h/.pi/agent", None));
		assert_eq!(resolve(&[home, ("PI_CODING_AGENT_DIR", "/x")]), at("/x", None));
		// A named profile has its own directory whatever the agent dir says;
		// OMP_PROFILE beats PI_PROFILE.
		let work = at("/h/.omp/profiles/work/agent", Some("work"));
		assert_eq!(resolve(&[home, ("OMP_PROFILE", " work "), ("PI_CODING_AGENT_DIR", "/x")]), work);
		assert_eq!(resolve(&[home, ("PI_PROFILE", "work")]), work);
		assert_eq!(resolve(&[home, ("OMP_PROFILE", "work"), ("PI_PROFILE", "home")]), work);
		// An empty OMP_PROFILE, `default` or an invalid name is the default
		// profile, not PI_PROFILE's.
		for omp in ["", "default", "Work", "a.", "con", "../x"] {
			let vars = [home, ("OMP_PROFILE", omp), ("PI_PROFILE", "work")];
			assert_eq!(resolve(&vars), at("/h/.omp/agent", None), "{omp:?}");
		}
		// ...and it ignores an agent dir a parent omp set for PI_PROFILE's
		// profile, but keeps any other.
		let inherited = [
			home,
			("OMP_PROFILE", ""),
			("PI_PROFILE", "work"),
			("PI_CODING_AGENT_DIR", "/h/.omp/profiles/work/agent"),
		];
		assert_eq!(resolve(&inherited), at("/h/.omp/agent", None));
		let own = [home, ("OMP_PROFILE", ""), ("PI_PROFILE", "work"), ("PI_CODING_AGENT_DIR", "/x")];
		assert_eq!(resolve(&own), at("/x", None));
	}

	#[test]
	fn the_omp_folder_setting_names_the_folder_and_switching_rereads_and_rewatches_it() {
		// A typed folder wins over the environment's; blank falls back to it.
		let typed = Source::find(" /srv/omp ").expect("a folder");
		assert_eq!(typed, Source { dir: PathBuf::from("/srv/omp"), profile: None });
		assert_eq!(Source::find("  "), Source::automatic());

		let (a, b) = (tempfile::tempdir().expect("tempdir"), tempfile::tempdir().expect("tempdir"));
		std::fs::write(a.path().join("config.yml"), "theme:\n  dark: dark-nord\n").expect("write");
		let config = b.path().join("config.yml");
		std::fs::write(&config, "theme:\n  dark: amethyst\n").expect("write");
		let mut themes = Themes::load_from(omp(a.path()));
		themes.watch(Wake::Noop);
		assert_eq!(chosen(&themes, true), "dark-nord");
		let generation = themes.generation();
		themes.set_source(omp(b.path()).omp, Some(Wake::Noop));
		assert_eq!(chosen(&themes, true), "amethyst");
		assert!(themes.generation() > generation);
		// The worker now watches the new folder.
		std::fs::write(&config, "theme:\n  dark: dark-nord\n").expect("write");
		settle(&mut themes, "the new folder's change");
		assert_eq!(chosen(&themes, true), "dark-nord");
		// A folder without a config.yml chooses nothing: omp's defaults.
		let empty = tempfile::tempdir().expect("tempdir");
		themes.set_source(omp(empty.path()).omp, None);
		assert_eq!(chosen(&themes, true), DEFAULT_DARK);
	}

	#[test]
	fn a_config_change_is_picked_up_by_the_watcher() {
		let dir = tempfile::tempdir().expect("tempdir");
		let config = dir.path().join("config.yml");
		std::fs::write(&config, "theme:\n  dark: dark-nord\n").expect("write");
		let mut themes = Themes::load_from(omp(dir.path()));
		assert_eq!(chosen(&themes, true), "dark-nord");
		themes.watch(Wake::Noop);
		std::fs::write(&config, "theme:\n  dark: amethyst\n").expect("write");
		settle(&mut themes, "the change");
		assert_eq!(chosen(&themes, true), "amethyst");
		// A new theme file joins the catalog the same way.
		std::fs::create_dir(dir.path().join("themes")).expect("themes dir");
		let theme = r##"{"colors":{"accent":"#ff8800"},"export":{"pageBg":"#101010"}}"##;
		std::fs::write(dir.path().join("themes/mine.json"), theme).expect("write");
		settle(&mut themes, "the new theme");
		assert!(look(&themes, "mine").is_some());
	}

	#[test]
	fn terns_theme_folder_is_watched_without_omp() {
		let dir = tempfile::tempdir().expect("tempdir");
		let folder = dir.path().join("themes");
		let mut themes = Themes::load_from(Dirs { tern: Some(folder.clone()), omp: None });
		themes.watch(Wake::Noop);
		// The folder may not exist until the user makes it.
		std::fs::create_dir(&folder).expect("themes dir");
		let theme = ":root { color-scheme: light; --tv-bg: #fdf6e3; }";
		std::fs::write(folder.join("parchment.css"), theme).expect("write");
		settle(&mut themes, "the new theme");
		let parchment = themes
			.get(look(&themes, "parchment").expect("parchment"))
			.expect("theme");
		assert!(!parchment.dark);
		assert_eq!(parchment.variant.background, Rgb8::from_u32(0xfd_f6_e3));
		// New entries must get their own watches, including after a rename.
		std::fs::rename(folder.join("parchment.css"), folder.join("renamed.css")).expect("rename");
		settle(&mut themes, "the rename");
		assert_eq!(look(&themes, "parchment"), None);
		assert!(look(&themes, "renamed").is_some());
		std::fs::write(folder.join("renamed.css"), ":root { color-scheme: dark; --tv-bg: #101010; }")
			.expect("write");
		settle(&mut themes, "the renamed theme's edit");
		let renamed = themes
			.get(look(&themes, "renamed").expect("renamed"))
			.expect("theme");
		assert!(renamed.dark);
		assert_eq!(renamed.variant.background, Rgb8::from_u32(0x10_10_10));
		std::fs::remove_file(folder.join("renamed.css")).expect("remove");
		settle(&mut themes, "the removal");
		assert_eq!(look(&themes, "renamed"), None);
	}

	#[test]
	fn css_themes_layer_over_their_base() {
		let dir = tempfile::tempdir().expect("tempdir");
		let write =
			|name: &str, css: &str| std::fs::write(dir.path().join(name), css).expect("write");
		write("ember.css", "@import \"dark-gruvbox\";\n:root { --hot: #ff4400; }\n.a { color: red }");
		write("coal.css", "@import \"Ember\";\n:root { --tv-bg: var(--hot); }\n.b { color: blue }");
		write("plain.css", ".c { color: green }");
		write("paper.css", ":root { color-scheme: light }");
		write("lost.css", "@import \"nowhere\";");
		write("loop-a.css", "@import \"loop-b\";");
		write("loop-b.css", "@import \"loop-a\";");
		write("old.json", r##"{"export":{"pageBg":"#fafafa"}}"##);
		let themes = Themes::load_from(Dirs { tern: Some(dir.path().to_path_buf()), omp: None });
		let theme = |name: &str| themes.get(look(&themes, name).expect(name)).expect(name);
		let gruvbox = theme("dark-gruvbox");
		let coal = theme("coal");
		// Built on ember, built on gruvbox: gruvbox's colors, ember's
		// variables, both sheets in order.
		assert!(coal.dark);
		assert_eq!(coal.variant.background, Rgb8::from_u32(0xff_44_00));
		assert_eq!(coal.variant.ansi, gruvbox.variant.ansi);
		let sheet = coal.sheet.as_deref().expect("a CSS theme");
		let (a, b) = (sheet.find(".a").expect("ember's"), sheet.find(".b").expect("its own"));
		assert!(a < b, "the base's sheet first");
		// No @import: omp's default for the appearance it names.
		assert_eq!(theme("plain").variant, theme(DEFAULT_DARK).variant);
		// A user's light paper takes the built-in light Paper's place.
		let paper = theme("paper");
		assert!(!paper.dark);
		assert_eq!(paper.path, Some(dir.path().join("paper.css")));
		assert_eq!(paper.variant, theme(DEFAULT_LIGHT).variant);
		assert_eq!(themes.looks(false).filter(|(_, t)| t.id == "paper").count(), 1);
		// A missing base and a loop are left out.
		for name in ["lost", "loop-a", "loop-b"] {
			assert_eq!(look(&themes, name), None, "{name}");
		}
		// JSON in Tern's folder is an omp theme (what an import writes).
		let old = theme("old");
		assert!(!old.dark);
		assert_eq!(old.sheet, None);
		assert_eq!(old.variant.background, Rgb8::from_u32(0xfa_fa_fa));
		assert_eq!(gruvbox.sheet, None);
	}

	#[test]
	fn omps_looks_of_a_theme_are_one_theme_with_its_own_name() {
		let themes = Themes::builtin();
		let look = |name: &str, dark: bool| {
			themes
				.get(themes.find(name, dark).expect(name))
				.map(|t| (t.name.as_str(), t.title.as_str()))
		};
		assert_eq!(look("nord", true), Some(("dark-nord", "Nord")));
		assert_eq!(look("classic", true), Some(("dark", "Classic")));
		assert_eq!(look("classic", false), Some(("light", "Classic")));
		assert_eq!(look("Aurora", false), Some(("light-aurora-day", "Aurora")));
		assert_eq!(look("rosé pine", true), Some(("dark-rose-pine", "Rosé Pine")));
		assert_eq!(look("dark-github", false), Some(("light-github", "GitHub")));
		assert_eq!(themes.find("nord", false), None, "Nord has no light look");
		// One look per theme and appearance, a theme's looks side by side,
		// and no name says its appearance.
		let ids = themes.ids();
		assert_eq!(
			ids.len(),
			themes
				.iter()
				.map(|t| t.id.as_str())
				.collect::<std::collections::BTreeSet<_>>()
				.len()
		);
		for t in &themes {
			assert_eq!(themes.looks(t.dark).filter(|(_, o)| o.id == t.id).count(), 1, "{}", t.name);
			let first = t.title.split(' ').next();
			assert!(!matches!(first, Some("Dark" | "Light")), "{}: {}", t.name, t.title);
		}
		// Ids are their own ids; only a whole `dark-`/`light-` word goes.
		for (name, id) in
			[("nord", "nord"), ("Dark-Foo", "Foo"), ("dark-", "dark-"), ("darkroom", "darkroom")]
		{
			assert_eq!(id_of(name), id);
		}
	}

	#[test]
	fn every_vendored_theme_parses_and_omp_defaults_exist() {
		let themes = Themes::builtin();
		assert!(themes.iter().count() > 90);
		assert!(themes.iter().any(|t| t.dark) && themes.iter().any(|t| !t.dark));
		let dark = themes.get(themes.chosen(true, None)).expect("dark");
		assert_eq!((dark.name.as_str(), dark.dark), (DEFAULT_DARK, true));
		let light = themes.get(themes.chosen(false, None)).expect("light");
		assert_eq!((light.name.as_str(), light.dark), (DEFAULT_LIGHT, false));
	}

	#[test]
	fn tokens_resolve_through_vars_colors_and_the_256_table() {
		let theme = json(
			r##"{"vars":{"a":"b","b":"#102030","c":244},
			"colors":{"accent":"a","muted":"c","dim":"$a","thinkingText":"muted","text":"","x":"nope"},
			"export":{"pageBg":"a"}}"##,
		);
		assert_eq!(theme.color("accent"), Some(Rgb8::from_u32(0x10_20_30)));
		assert_eq!(theme.color("muted"), Some(Rgb8([128; 3])));
		assert_eq!(theme.color("dim"), Some(Rgb8::from_u32(0x10_20_30)));
		// A reference to another token (omp rejects it; a user theme may have
		// it).
		assert_eq!(theme.color("thinkingText"), Some(Rgb8([128; 3])));
		assert_eq!(theme.color("text"), None);
		assert_eq!(theme.color("x"), None);
		assert_eq!(theme.export("pageBg"), Some(Rgb8::from_u32(0x10_20_30)));
		assert_eq!(ansi256(196), Rgb8::from_u32(0xff_00_00));
		assert_eq!(ansi256(9), Rgb8::from_u32(0xff_00_00));
	}

	#[test]
	fn the_theme_decides_its_colors() {
		let theme = json(
			r##"{"colors":{"accent":"#ff5fd7","borderAccent":"#00d7ff","error":"#ff5f5f",
			"success":"#5fd75f","warning":"#d7af5f","muted":"#808080","dim":"#585858","text":"",
			"mdLink":"#5f87ff","syntaxType":"#00d7d7","thinkingHigh":"#d75fd7"},
			"export":{"pageBg":"#101014","cardBg":"#16161c"}}"##,
		);
		let (dark, v) = derive(&theme);
		assert!(dark);
		assert_eq!(v.background, Rgb8::from_u32(0x10_10_14));
		assert_eq!(v.chrome.accent, Rgb8::from_u32(0xff_5f_d7));
		assert_eq!(v.chrome.status, [0x5f_d7_5f, 0xff_5f_5f, 0xd7_af_5f].map(Rgb8::from_u32));
		// Semantic reds, greens and yellows; the hue-nearest theme colors
		// for blue, magenta and cyan.
		assert_eq!(v.ansi[1], Rgb8::from_u32(0xff_5f_5f));
		assert_eq!(v.ansi[4], Rgb8::from_u32(0x5f_87_ff));
		assert_eq!(v.ansi[5], Rgb8::from_u32(0xd7_5f_d7));
		assert_eq!(v.ansi[6], Rgb8::from_u32(0x00_d7_d7));
		assert_eq!(v.chrome.grad, [Rgb8::from_u32(0x00_d7_ff), v.chrome.accent]);
	}

	#[test]
	fn a_terminal_section_beats_the_grown_colors() {
		let theme = json(
			r##"{"vars":{"bg":"#0d1117","ink":"#c9d1d9"},"colors":{"accent":"#58a6ff","text":""},
			"export":{"pageBg":"#010409"},
			"terminal":{"background":"bg","foreground":"$ink"}}"##,
		);
		let (dark, v) = derive(&theme);
		assert!(dark);
		assert_eq!(v.background, Rgb8::from_u32(0x0d_11_17));
		assert_eq!(v.foreground, Rgb8::from_u32(0xc9_d1_d9));
		// No ANSI table named: grown as for any theme.
		assert!(v.ansi[1].contrast(v.background) >= 3.0);
		// One unresolvable entry drops the whole named table.
		let mut ansi = vec![Value::from("#ff0000"); 16];
		ansi[3] = Value::from("nope");
		let mut broken = theme;
		broken.terminal.ansi = Some(ansi.try_into().expect("16"));
		assert_ne!(derive(&broken).1.ansi[1], Rgb8::from_u32(0xff_00_00));
	}

	#[test]
	fn token_colors_come_from_the_theme_and_read_where_they_draw() {
		let theme = json(
			r##"{"vars":{"h":"#ff8800"},
			"colors":{"mdHeading":"h","mdExtensionLink":"#ffaa00","syntaxComment":"#202024","userMessageBg":"#333333","text":""},
			"export":{"pageBg":"#101014"}}"##,
		);
		let (_, v) = derive(&theme);
		let vars: BTreeMap<_, _> = v.omp_tokens().collect();
		let color = |name: &str| vars[name].expect(name);
		// A color that reads already is the theme's own.
		assert_eq!(color("--omp-mdHeading"), Rgb8::from_u32(0xff_88_00));
		// A theme's own claimed-link color reaches the surfaces that draw one.
		assert_eq!(color("--omp-mdExtensionLink"), Rgb8::from_u32(0xff_aa_00));
		// A comment as dark as the page is relit until it reads, quietly, on
		// every surface it lands on.
		for on in [v.background, v.chrome.bg[3], v.chrome.bg[5]] {
			let ratio = color("--omp-syntaxComment").contrast(on);
			assert!(ratio >= 3.0, "comment {ratio:.2} on {on}");
		}
		// Left out, or left to the terminal: cleared, so surfaces fall back.
		assert_eq!(vars["--omp-mdQuote"], None);
		assert_eq!(vars["--omp-text"], None);
		assert!(!vars.contains_key("--omp-userMessageBg"), "fills are not text colors");
	}

	#[test]
	fn a_ported_scheme_keeps_its_own_colors() {
		let themes = Themes::builtin();
		let github = themes
			.get(look(&themes, "dark-github").expect("github"))
			.expect("theme");
		let v = github.variant;
		// GitHub's canvas, not omp's darker export page.
		assert_eq!(v.background, Rgb8::from_u32(0x0d_11_17));
		assert_eq!(v.foreground, Rgb8::from_u32(0xc9_d1_d9));
		assert_eq!(v.ansi[6], Rgb8::from_u32(0x39_c5_cf));
		// Solarized's text is its terminal section's own.
		let solarized = themes
			.get(look(&themes, "dark-solarized").expect("solarized"))
			.expect("theme");
		let bundle: Value = serde_json::from_str(BUNDLE).expect("bundle");
		let file: Json =
			serde_json::from_value(bundle["themes"]["dark-solarized"].clone()).expect("theme json");
		let own = file
			.terminal(file.terminal.foreground.as_ref())
			.expect("foreground");
		assert_eq!(solarized.variant.foreground, own);
	}

	#[test]
	fn a_pinned_name_beats_omps_choice_which_beats_the_default() {
		let mut themes = Themes::builtin();
		themes.omp =
			choice("theme:\n  dark: dark-nord\n  light: light-arctic\n", &themes.list).expect("yaml");
		let name = |i: usize| themes.get(i).map(|t| t.name.clone());
		assert_eq!(name(themes.chosen(true, None)).as_deref(), Some("dark-nord"));
		assert_eq!(name(themes.chosen(false, None)).as_deref(), Some("light-arctic"));
		assert_eq!(name(themes.chosen(true, Some("Amethyst"))).as_deref(), Some("amethyst"));
		// A pin names a theme: each appearance wears that theme's own look.
		assert_eq!(name(themes.chosen(true, Some("github"))).as_deref(), Some("dark-github"));
		assert_eq!(name(themes.chosen(false, Some("dark-github"))).as_deref(), Some("light-github"));
		assert_eq!(
			name(themes.chosen(false, Some("Tokyo Night"))).as_deref(),
			Some("light-tokyo-night")
		);
		// A theme without a look for the appearance falls through, as does
		// one that no longer exists.
		assert_eq!(name(themes.chosen(false, Some("titanium"))).as_deref(), Some("light-arctic"));
		assert_eq!(name(themes.chosen(true, Some("gone"))).as_deref(), Some("dark-nord"));
		// The old flat setting fills its own appearance's slot.
		let flat = choice("theme: light-arctic\n", &themes.list);
		assert_eq!(flat, Some(Choice { dark: None, light: Some(String::from("light-arctic")) }));
	}

	#[test]
	fn user_themes_join_the_catalog_without_shadowing_built_ins() {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::create_dir(dir.path().join("themes")).expect("themes dir");
		let theme =
			r##"{"name":"mine","colors":{"accent":"#ff8800"},"export":{"pageBg":"#fafafa"}}"##;
		std::fs::write(dir.path().join("themes/mine.json"), theme).expect("write");
		std::fs::write(dir.path().join("themes/titanium.json"), theme).expect("write");
		std::fs::write(dir.path().join("config.yml"), "theme:\n  light: mine\n").expect("write");
		// Tern's folder: a theme of its own and one omp also has.
		let tern = dir.path().join("tern");
		std::fs::create_dir(&tern).expect("tern dir");
		std::fs::write(tern.join("titanium.css"), ".x { color: red }").expect("write");
		std::fs::write(tern.join("mine.css"), ":root { color-scheme: light }").expect("write");
		std::fs::write(tern.join("night.css"), "@import \"mine\";").expect("write");
		let themes = Themes::load_from(Dirs { tern: Some(tern.clone()), ..omp(dir.path()) });
		let path = |name: &str| {
			let theme = themes.get(look(&themes, name).expect(name)).expect(name);
			theme.path.clone()
		};
		assert_eq!(path("titanium"), None);
		assert_eq!(path("night"), Some(tern.join("night.css")));
		// Tern's own `mine` beats omp's, and config.yml's choice names it.
		assert_eq!(path("mine"), Some(tern.join("mine.css")));
		assert_eq!(themes.iter().filter(|t| t.name == "mine").count(), 1);
		assert_eq!(chosen(&themes, false), "mine");
	}

	/// The default look and anything more opaque wear the theme's own inks;
	/// a clearer page relights only the tiers that would wash out, and never
	/// so far that two tiers the theme ranks turn alike.
	#[test]
	fn a_clear_page_relights_its_text_and_keeps_the_tiers_apart() {
		for t in &Themes::builtin() {
			let (label, v) = (&t.name, &t.variant);
			let home = if v.is_dark() { 0.38 } else { 0.62 };
			let Chrome { ink, tones: [t2, t3, t4], .. } = v.chrome;
			let own = [ink, t2, t3, t4];
			for alpha in [home, 0.8, 1.0] {
				assert_eq!(v.glass_inks(alpha, home), own, "{label} at {alpha}");
			}

			let floor = v.glass_floor();
			assert!((0.2..home).contains(&floor), "{label}: {floor}");
			let solid = v.chrome.bg[1];
			let [page_home, _] = v.glass_grounds(home);
			for step in 0..8u8 {
				let alpha = (home - floor).mul_add(f32::from(step) / 8.0, floor);
				let inks = v.glass_inks(alpha, home);
				let [page, _] = v.glass_grounds(alpha);
				for (tier, (own, relit)) in own.into_iter().zip(inks).enumerate() {
					let min = own.contrast(page_home).min(GLASS_CONTRAST[tier]);
					let got = relit.contrast(page);
					assert!(got >= min, "{label} tier {tier} at {alpha}: {got:.2} of {min:.2}");
				}
				for tier in 1..4 {
					if own[tier - 1].contrast(solid) > own[tier].contrast(solid) * 1.15 {
						let (above, below) = (inks[tier - 1], inks[tier]);
						assert!(
							above.contrast(page) > below.contrast(page) * 1.05,
							"{label} at {alpha}: tier {tier} {below:?} is as strong as {above:?}"
						);
					}
				}
			}
		}
	}

	#[test]
	fn text_reads_on_every_background() {
		for t in &Themes::builtin() {
			let (label, v) = (&t.name, t.variant);
			let bg = v.background;
			let fg = v.foreground.contrast(bg);
			assert!(fg >= 4.5, "{label}: foreground {fg:.2}");
			let ink = v.chrome.ink.contrast(bg);
			assert!(ink >= 7.0, "{label}: chrome ink {ink:.2}");
			let accent_ink = v.chrome.accent_ink.contrast(bg);
			assert!(accent_ink >= 4.5, "{label}: accent ink {accent_ink:.2}");
			let accent = v.chrome.accent.contrast(bg);
			assert!(accent >= 3.0, "{label}: accent {accent:.2}");
			let activity = v.chrome.live;
			assert!(activity.contrast(bg) >= 4.5, "{label}: activity text {activity}");
			assert!(
				!(285.0..350.0).contains(&activity.to_oklch().0[2]),
				"{label}: activity fell back to magenta"
			);
			let cursor = v.cursor.contrast(v.cursor_text);
			assert!(cursor >= 4.5, "{label}: text under the cursor {cursor:.2}");
			let fill = v.chrome.accent_fill.contrast(Rgb8::WHITE);
			assert!(fill >= 4.5, "{label}: white on the accent fill {fill:.2}");
			let [_, page, pane, card, _, pop] = v.chrome.bg;
			for (surface, on) in [
				("page", page),
				("pane", pane),
				("card", card),
				("popover", pop),
				("selected row", v.chrome.selection_face),
			] {
				for (tier, tone) in [
					("primary", v.chrome.ink),
					("secondary", v.chrome.tones[0]),
					("meta", v.chrome.tones[1]),
					("accent", v.chrome.accent_ink),
				] {
					let ratio = tone.contrast(on);
					assert!(ratio >= 4.5, "{label}: {tier} text on the {surface} {ratio:.2}");
				}
			}
		}
	}

	#[test]
	fn exported_chrome_tiers_keep_their_hierarchy() {
		for theme in &Themes::builtin() {
			let v = theme.variant;
			let tokens: BTreeMap<_, _> = v.tokens().collect();
			for (token, color) in
				[("--t1", v.chrome.ink), ("--t2", v.chrome.tones[0]), ("--t3", v.chrome.tones[1])]
			{
				assert_eq!(tokens[token], color.opaque());
			}
			let [_, page, pane, card, _, pop] = v.chrome.bg;
			for on in [page, pane, card, pop] {
				let [secondary, meta, _] = v.chrome.tones;
				assert!(
					secondary.contrast(on) >= meta.contrast(on),
					"{}: secondary below meta on {on}",
					theme.name,
				);
				assert!(
					v.chrome.ink.contrast(on) >= secondary.contrast(on),
					"{}: primary below secondary on {on}",
					theme.name,
				);
			}
			for (token, tone) in [
				("--ok-fill", v.chrome.status[0]),
				("--bad-fill", v.chrome.status[1]),
				("--warn-fill", v.chrome.status[2]),
				("--live-fill", v.chrome.live),
			] {
				let fill = tone.with_contrast(Rgb8::WHITE, 4.5);
				assert_eq!(tokens[token], fill.opaque());
				assert!(fill.contrast(Rgb8::WHITE) >= 4.5, "{}: {token}", theme.name);
			}
		}
	}

	#[test]
	fn gradient_labels_read_without_changing_the_theme_stops() {
		for theme in &Themes::builtin() {
			let stops = theme.variant.chrome.grad;
			let (ink, face) = gradient_label(stops);
			let tokens: BTreeMap<_, _> = theme.variant.tokens().collect();
			assert_eq!(tokens["--grad-ink"], ink.opaque());
			assert_eq!(tokens[GRAD_FACE_COLOR], face.map_or(Rgba8::TRANSPARENT, Rgb8::opaque));
			for step in 0..=100 {
				let t = f64::from(step) / 100.0;
				let sample = face.unwrap_or_else(|| {
					Rgb8(std::array::from_fn(|i| {
						(f64::from(stops[0].0[i]) * (1.0 - t) + f64::from(stops[1].0[i]) * t).round()
							as u8
					}))
				});
				assert!(ink.contrast(sample) >= 4.5, "{}: gradient at {step}", theme.name);
			}
		}
		assert!(gradient_label([Rgb8::BLACK, Rgb8::WHITE]).1.is_some());
		assert_eq!(
			gradient_label([Rgb8::from_u32(0x44cfff), Rgb8::from_u32(0x3b6cff)]),
			(Rgb8::BLACK, None),
		);
	}

	#[test]
	fn exhausted_chrome_tiers_can_tie_without_dimming_metadata() {
		let dark = [Rgb8::BLACK, Rgb8::from_u32(0x181820)];
		assert_eq!(above(Rgb8::from_u32(0x888888), Rgb8::WHITE, &dark), Rgb8::WHITE);
		let light = [Rgb8::WHITE, Rgb8::from_u32(0xeeeeee)];
		assert_eq!(above(Rgb8::from_u32(0x888888), Rgb8::BLACK, &light), Rgb8::BLACK);
	}

	#[test]
	fn surfaces_step_apart_in_every_theme() {
		let themes = Themes::builtin();
		assert_eq!(themes.iter().count(), 102, "every built-in look is checked");
		for t in &themes {
			let v = t.variant;
			assert_eq!(v.chrome.bg[2], v.background, "{}: the pane is the background", t.name);
			let [well, page, pane, card, raised, pop] = v.chrome.bg.map(lightness);
			let name = &t.name;
			if t.dark {
				// Sunken surfaces may meet at black; lifted ones climb ~3 L* a
				// step.
				assert!(well <= page && page <= pane, "{name}: well {well:.1} page {page:.1}");
				for (step, low, high) in
					[("card", pane, card), ("raised", card, raised), ("popover", raised, pop)]
				{
					let lift = high - low;
					assert!((2.5..=4.5).contains(&lift), "{name}: {step} lifts {lift:.2} L*");
				}
			} else {
				// No two light surfaces collapse, a pure white pane included; the
				// field sits a step under the page.
				assert!(well < page && page < pane, "{name}: well {well:.1} page {page:.1}");
				assert!(page - well >= 0.6, "{name}: field {:.2} L* under the page", page - well);
				assert!(raised < card && card < pane && pop < pane, "{name}: cards over the pane");
				for (step, low, high) in [
					("page under the pane", page, pane),
					("raised under the card", raised, card),
					("card under the pane", card, pane),
					("popover under the pane", pop, pane),
				] {
					assert!(high - low >= 1.2, "{name}: {step} {:.2} L*", high - low);
				}
			}
		}
	}

	#[test]
	fn running_work_takes_the_themes_orange_apart_from_the_accent_and_the_warning() {
		let derived = |warning: &str, colors: &str| {
			let theme = json(&format!(
				r##"{{"colors":{{"error":"#ff5f5f","success":"#5fd75f","warning":"{warning}",
				"thinkingHigh":"#d75fd7","text":"",{colors}}},
				"export":{{"pageBg":"#101014"}}}}"##
			));
			derive(&theme).1.chrome
		};
		let hue = |c: Rgb8| c.to_oklch().0[2];
		// A warning well clear of orange, which leaves it to running work.
		let lemon = "#d7d75f";
		// The palette's own orange, not the red or yellow beside it.
		let own = derived(lemon, r##""accent":"#00d7ff","mdHeading":"#fe8019""##);
		assert_eq!(own.live, Rgb8::from_u32(0xfe_80_19));
		// None: the theme's red and yellow blended.
		let blend = derived(lemon, r##""accent":"#00d7ff""##).live;
		assert!((40.0..70.0).contains(&hue(blend)), "{blend}");
		// When the accent occupies orange, the running dot reads cool even in
		// a scheme whose other accent is magenta or green.
		for second in ["#d75fd7", "#8ec07c"] {
			let run =
				derived(lemon, &format!(r##""accent":"#fe8019","borderAccent":"{second}""##)).live;
			assert!((185.0..=280.0).contains(&hue(run)), "{run}");
		}
		// An orange or amber warning turns it cool too, though the palette has
		// an orange: running work never looks like work that waits on you.
		for warning in ["#fe8019", "#d7af5f"] {
			let warned = derived(
				warning,
				r##""accent":"#00d7ff","borderAccent":"#5f87ff","mdHeading":"#fe8019""##,
			);
			let run = warned.live;
			assert!((185.0..=280.0).contains(&hue(run)), "{warning}: {run}");
			assert!(hue_gap(hue(run), hue(warned.status[2])) >= 40.0, "{warning}: {run}");
		}
	}

	#[test]
	fn an_agents_glow_goes_round_green() {
		let stops = |accent: u32, live: u32| {
			glow(Rgb8::from_u32(accent), Rgb8::from_u32(live)).map(|c| c.to_oklch().0[2])
		};
		let mid = |accent: u32, live: u32| stops(accent, live)[1];
		// Teal to orange through violet, pink to cyan through violet, purple
		// to blue the short way.
		assert!((290.0..340.0).contains(&mid(0x00_b4_c8, 0xfb_91_57)));
		assert!((270.0..330.0).contains(&mid(0xe9_53_78, 0x26_bb_d9)));
		assert!((260.0..310.0).contains(&mid(0xcb_a6_f7, 0x89_b4_fa)));
		// A gray accent keeps to the running color's hue, and the other way
		// round.
		for (accent, live) in [(0xc8_c8_c8, 0xfb_91_57), (0xfb_91_57, 0xc8_c8_c8)] {
			assert!((35.0..65.0).contains(&mid(accent, live)));
		}
		// No stop is green, beside a warm near-gray either.
		for (accent, live) in [
			(0x00_b4_c8, 0xfb_91_57),
			(0xe9_53_78, 0x26_bb_d9),
			(0xc8_c8_c8, 0xfb_91_57),
			(0x5a_b8_e6, 0xb2_b0_ad),
			(0xb2_b0_ad, 0x5a_b8_e6),
		] {
			for hue in stops(accent, live) {
				assert!(hue_gap(hue, 145.0) >= 40.0, "{accent:06x} to {live:06x}: {hue}");
			}
		}
	}

	#[test]
	fn a_command_line_names_its_omp_profile() {
		let of = |line: &str| profile_of(line);
		assert_eq!(of("omp --profile work").as_deref(), Some("work"));
		assert_eq!(of("/usr/local/bin/omp --profile=work -c").as_deref(), Some("work"));
		assert_eq!(of("OMP_PROFILE=play omp").as_deref(), Some("play"));
		assert_eq!(of("env FOO=1 PI_PROFILE=play omp").as_deref(), Some("play"));
		// The flag beats the environment, `OMP_PROFILE` beats `PI_PROFILE`.
		assert_eq!(of("OMP_PROFILE=play omp --profile work").as_deref(), Some("work"));
		assert_eq!(of("PI_PROFILE=a OMP_PROFILE=b omp").as_deref(), Some("b"));
		assert_eq!(of("omp"), None);
		assert_eq!(of("omp --profile default"), None);
		assert_eq!(of("omp -- --profile work"), None);
		assert_eq!(of("codex --profile work"), None);
	}

	#[test]
	fn panes_of_different_profiles_get_their_profiles_tokens() {
		let root = tempfile::tempdir().expect("tempdir");
		let agent = |profile: &str| {
			let dir = root.path().join("profiles").join(profile).join("agent");
			std::fs::create_dir_all(&dir).expect("profile dir");
			dir
		};
		let (work, play) = (agent("work"), agent("play"));
		std::fs::write(work.join("config.yml"), "theme:\n  dark: dark-nord\n").expect("write");
		std::fs::write(play.join("config.yml"), "theme:\n  dark: amethyst\n").expect("write");
		let mut themes = Themes::load_from(omp(&root.path().join("agent")));
		let mut shown = |dir: &Path, profile: &str| {
			let source = Source { dir: dir.to_path_buf(), profile: Some(profile.to_owned()) };
			themes
				.shown_by(source, true)
				.map(|t| (t.name.clone(), t.variant.omp_tokens().collect::<Vec<_>>()))
				.expect("a profile theme")
		};
		let (work, play) = (shown(&work, "work"), shown(&play, "play"));
		assert_eq!(work.0, "dark-nord");
		assert_eq!(play.0, "amethyst");
		assert_ne!(work.1, play.1, "each profile's tokens are its theme's");
		// The window's own configuration wears the window's theme.
		let own = Source { dir: root.path().join("agent"), profile: None };
		assert!(themes.shown_by(own, true).is_none());
		// Without omp's configuration (built-ins only) no pane has its own.
		let source =
			Source { dir: root.path().to_path_buf(), profile: Some(String::from("work")) };
		assert!(Themes::builtin().shown_by(source, true).is_none());
	}

	#[test]
	fn ansi_colors_read_on_their_background() {
		for t in &Themes::builtin() {
			let v = t.variant;
			for (i, &color) in v.ansi.iter().enumerate() {
				// Black on dark and white on light are the background's own
				// family: programs use them for fills, not text.
				if matches!((t.dark, i), (true, 0) | (false, 7 | 15)) {
					continue;
				}
				let ratio = color.contrast(v.background);
				assert!(ratio >= 4.5, "{}: ansi {i} {color} {ratio:.2}", t.name);
			}
		}
	}
}
