//! `plugin.toml` (schema 1) and the plugins directory: subdirectories
//! holding a manifest (symlinks followed) and `<name>.path` files naming a
//! linked package directory (`tern plugin link`).

use std::{
	collections::{BTreeMap, HashSet},
	fs,
	path::{Component, Path, PathBuf},
};

use serde::Deserialize;
use stencil_i18n::{Locale, tr};

use crate::{
	catalog::{
		BlockType, Entry, EntryL10n, ICON_COUNT, ICON_MAX, LensRule, Problem, STYLES_MAX, Status,
		valid_id,
	},
	i18n::disk,
};

/// Largest `plugin.toml`.
const MANIFEST_MAX: u64 = 64 << 10;
/// Most plugins one host loads.
const PLUGINS_MAX: usize = 64;
/// The icon of plugins (and blocks) naming none or an unknown one.
const DEFAULT_ICON: &str = "puzzle";

/// A parsed `plugin.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
	/// Manifest schema (1).
	pub schema:         u32,
	/// Unique id, `^[a-z][a-z0-9-]{0,31}$`.
	pub id:             String,
	/// Display name, 1–64 characters.
	pub name:           String,
	/// Free-form version.
	pub version:        String,
	/// Minimum Tern release, checked and read by [`parse`].
	#[serde(skip)]
	pub min_tern:       Option<String>,
	/// One-line description.
	#[serde(default)]
	pub description:    String,
	/// Icon name: the package's own (`icons`) first, then Tern's.
	#[serde(default)]
	pub icon:           Option<String>,
	/// The package's own icons by name: SVG files relative to the package.
	#[serde(default)]
	pub icons:          BTreeMap<String, String>,
	/// Service entry, relative to the package (`host` in earlier manifests).
	#[serde(default, alias = "service")]
	pub host:           Option<String>,
	/// Restricted UI entries bundled for replicas, by name (`[ui.<name>]`).
	/// Block types mount theirs in their panes; the window entry mounts any
	/// in the window's slots with `tern.ui.mount`.
	#[serde(default)]
	pub ui:             BTreeMap<String, UiDecl>,
	/// Native capabilities the window entry asks for (`cx.cap`); reached
	/// only once the user approved them.
	#[serde(default)]
	pub capabilities:   Vec<String>,
	/// Window-context entry, relative to the package.
	#[serde(default)]
	pub window:         Option<String>,
	/// Global style sheets, relative to the package.
	#[serde(default)]
	pub styles:         Vec<String>,
	/// Style sheets confined to widgets rendered by this package.
	#[serde(default)]
	pub widget_styles:  Vec<String>,
	/// Syntax highlighting grammars, relative to the package: Sublime
	/// syntax files, or folders whose `*.sublime-syntax` files load.
	#[serde(default)]
	pub syntaxes:       Vec<String>,
	/// Block types (`tern.block.define` in the host entry).
	#[serde(default)]
	pub blocks:         Vec<BlockDecl>,
	/// Command lenses (`tern.lens.define` in the host entry).
	#[serde(default)]
	pub lenses:         Vec<LensDecl>,
	/// Translation catalog directory, relative to the package.
	#[serde(default)]
	pub locales:        Option<String>,
	/// Default language tag for plugin messages (English when omitted).
	#[serde(default)]
	pub default_locale: Option<String>,
	/// Localized display metadata by language tag.
	#[serde(default)]
	pub l10n:           BTreeMap<String, ManifestL10n>,
}

impl Manifest {
	/// Checks this package against the release loading it. Development builds
	/// have no release to compare, even when CI stamps the workspace version.
	///
	/// # Errors
	/// The plugin needs a newer Tern.
	pub fn check_version(&self, release: Option<&str>) -> Result<(), String> {
		if let Some(minimum) = &self.min_tern
			&& let Some(current) = release
			&& current != env!("CARGO_PKG_VERSION")
			&& crate::version::older(current, minimum)
		{
			return Err(tr!(
				"manifest.newer_tern",
				id = self.id.as_str(),
				minimum = minimum.as_str(),
				current = current,
			));
		}
		Ok(())
	}
}

/// A `[ui.<name>]` table: one restricted UI entry with its own modules,
/// messages, styles, slot and capability scope, identified on its own.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiDecl {
	/// The Luau entry, relative to the package.
	pub entry:        String,
	/// Where a block's pane mounts it (`pane.body` unless specified).
	#[serde(default)]
	pub slot:         crate::replica::slots::Slot,
	/// Sheets confined to this entry's mounts, relative to the package.
	#[serde(default)]
	pub styles:       Vec<String>,
	/// Luau modules this entry may `require` by file stem, relative to the
	/// package. Nothing else is loadable from it.
	#[serde(default)]
	pub modules:      Vec<String>,
	/// Its own translation catalog directory, relative to the package; the
	/// package's `ui.*` messages when absent.
	#[serde(default)]
	pub locales:      Option<String>,
	/// The capabilities its instances ask for (`git`, `board.write`,
	/// `terminal.embed`…); reached only once the user approved them.
	#[serde(default)]
	pub capabilities: Vec<String>,
	/// PNG images its instances may draw, relative to the package, named by
	/// file stem.
	#[serde(default)]
	pub images:       Vec<String>,
}

/// Native leaves an entry may ask the host to pick for it.
const EMBEDS: &[&str] = &["terminal.embed", "web.embed"];

/// A `[l10n.<locale>]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestL10n {
	/// Localized plugin name.
	#[serde(default)]
	pub name:        Option<String>,
	/// Localized plugin description.
	#[serde(default)]
	pub description: Option<String>,
	/// Localized block metadata, keyed by declared block id.
	#[serde(default)]
	pub blocks:      BTreeMap<String, BlockL10n>,
}

/// A `[l10n.<locale>.blocks.<id>]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockL10n {
	/// Localized block title.
	#[serde(default)]
	pub title: Option<String>,
}

/// A `[[blocks]]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockDecl {
	/// Id within the plugin (kind `<plugin>.<id>`).
	pub id:         String,
	/// Title ("New <title> block").
	pub title:      String,
	/// Icon name; the plugin's when absent.
	#[serde(default)]
	pub icon:       Option<String>,
	/// File-name globs ("Open with <title>").
	#[serde(default)]
	pub files:      Vec<String>,
	/// Whether the palette offers "New <title> block", and the chooser and the
	/// phone's New list it.
	#[serde(default = "yes")]
	pub palette:    bool,
	/// Whether the block has its tab to itself.
	#[serde(default)]
	pub fullscreen: bool,
	/// The `[ui.<name>]` its panes mount; when absent, `main` if the package
	/// has one, else its host entry draws it with `view`.
	#[serde(default)]
	pub ui:         Option<String>,
}

/// A `[[lenses]]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LensDecl {
	/// Id within the plugin (lens `<plugin>.<id>`).
	pub id:       String,
	/// Globs over `program args…`.
	#[serde(rename = "match")]
	pub patterns: Vec<String>,
}

const fn yes() -> bool {
	true
}

/// The `plugins` and `plugins_disabled` settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Switches {
	/// Whether plugins run at all.
	pub enabled:  bool,
	/// Ids of plugins turned off.
	pub disabled: Vec<String>,
}

impl Default for Switches {
	fn default() -> Self {
		Self { enabled: true, disabled: Vec::new() }
	}
}

impl Switches {
	/// Whether plugin `id` may run.
	#[must_use]
	pub fn allows(&self, id: &str) -> bool {
		self.enabled && !self.disabled.iter().any(|d| d == id)
	}
}

/// Where a host keeps plugins and their data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Paths {
	/// `<config>/plugins`.
	pub plugins: PathBuf,
	/// `<state>/plugin-data`.
	pub data:    PathBuf,
}

/// A valid plugin found in the plugins directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Package {
	/// The package directory (a `.path` link's target for linked packages).
	pub dir:            PathBuf,
	/// Its manifest.
	pub manifest:       Manifest,
	/// Its `styles`, concatenated (≤ 256 KiB).
	pub css:            String,
	/// Its `widget_styles`, concatenated.
	pub widget_css:     String,
	/// Content-addressed UI entries read once during discovery, by name.
	pub ui:             Vec<crate::catalog::UiBundle>,
	/// Its `syntaxes`, absolute paths inside [`Self::dir`] in manifest order.
	pub syntaxes:       Vec<PathBuf>,
	/// Its `icons`' SVG source, by name.
	pub icons:          BTreeMap<String, String>,
	/// The translation catalog directory, relative to this package.
	pub locales_dir:    Option<PathBuf>,
	/// The default language tag for plugin messages.
	pub default_locale: Locale,
}

/// What the plugins directory holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Installed {
	/// Valid packages, sorted by id (at most 64).
	pub packages: Vec<Package>,
	/// Entries that are not usable plugins, and why.
	pub problems: Vec<Problem>,
}

impl Package {
	/// The plugin id.
	#[must_use]
	pub fn id(&self) -> &str {
		&self.manifest.id
	}

	/// The plugin's data directory, `<data>/<id>`.
	#[must_use]
	pub fn data_dir(&self, paths: &Paths) -> PathBuf {
		paths.data.join(self.id())
	}

	/// The absolute path of entry `rel` (`host`/`window`).
	#[must_use]
	pub fn path(&self, rel: &str) -> PathBuf {
		self.dir.join(rel)
	}

	/// The plugin's catalog entry with `status`.
	#[must_use]
	pub fn entry(&self, status: Status) -> Entry {
		let m = &self.manifest;
		let icon = self.icon(m.icon.as_deref());
		let mut entry = Entry {
			id: m.id.clone(),
			name: m.name.clone(),
			version: m.version.clone(),
			description: m.description.clone(),
			css: self.css.clone(),
			widget_css: self.widget_css.clone(),
			ui: self.ui.clone(),
			legacy_ui: Default::default(),
			blocks: m
				.blocks
				.iter()
				.map(|b| BlockType {
					id:         b.id.clone(),
					title:      b.title.clone(),
					icon:       b
						.icon
						.as_deref()
						.map_or_else(|| icon.clone(), |i| self.icon(Some(i))),
					files:      b.files.clone(),
					palette:    b.palette,
					fullscreen: b.fullscreen,
					ui:         b.ui.clone(),
					titles:     BTreeMap::new(),
				})
				.collect(),
			lenses: m
				.lenses
				.iter()
				.map(|l| LensRule { id: l.id.clone(), patterns: l.patterns.clone() })
				.collect(),
			host: m.host.is_some(),
			window: m.window.is_some(),
			window_capabilities: if m.window.is_some() {
				m.capabilities
					.iter()
					.filter(|c| crate::replica::cap::known(c))
					.cloned()
					.collect()
			} else {
				Vec::new()
			},
			status,
			icon,
			icons: self.icons.clone(),
			paused: Vec::new(),
			l10n: BTreeMap::new(),
		};
		if let Some(dir) = disk::discover(&self.dir, self.locales_dir.as_deref()) {
			match disk::load(&self.dir, dir) {
				Ok(locales) => {
					for (locale, mut catalog) in locales {
						let name = catalog.messages.remove("manifest.name");
						let description = catalog.messages.remove("manifest.description");
						if name.is_some() || description.is_some() {
							entry
								.l10n
								.insert(locale.tag().to_owned(), EntryL10n { name, description });
						}
						for block in &mut entry.blocks {
							let title = format!("manifest.blocks.{}.title", block.id);
							if let Some(title) = catalog.messages.remove(&title) {
								block.titles.insert(locale.tag().to_owned(), title);
							}
						}
					}
				},
				Err(error) => {
					tracing::warn!(plugin = self.id(), %error, "cannot load localized metadata");
				},
			}
		}
		for (tag, localized) in &m.l10n {
			let Ok(locale) = Locale::parse(tag) else {
				continue;
			};
			let tag = locale.tag();
			if localized.name.is_some() || localized.description.is_some() {
				let metadata = entry.l10n.entry(tag.to_owned()).or_default();
				if let Some(name) = &localized.name {
					metadata.name = Some(name.clone());
				}
				if let Some(description) = &localized.description {
					metadata.description = Some(description.clone());
				}
			}
			for block in &mut entry.blocks {
				if let Some(title) = localized
					.blocks
					.get(&block.id)
					.and_then(|block| block.title.as_ref())
				{
					block.titles.insert(tag.to_owned(), title.clone());
				}
			}
		}
		entry
	}

	/// The name icon `name` goes by ([`icon_name`]), or the default.
	fn icon(&self, name: Option<&str>) -> String {
		name
			.and_then(|name| icon_name(self.id(), &self.icons, name))
			.unwrap_or_else(|| DEFAULT_ICON.to_owned())
	}
}

/// The name plugin `plugin`'s icon `name` goes by: its package's own icon
/// (`icons`, SVG by name) first, then Tern's canonical name.
#[must_use]
pub fn icon_name(plugin: &str, icons: &BTreeMap<String, String>, name: &str) -> Option<String> {
	match icons.get(name) {
		Some(svg) => Some(tern_surface::icons::package_key(plugin, name, svg)),
		None => tern_surface::icons::named(name).map(|icon| icon.name().to_owned()),
	}
}

/// Checks that `path` is relative and stays inside the package.
fn relative(what: &str, path: &str) -> Result<(), String> {
	let p = Path::new(path);
	if path.is_empty()
		|| !p
			.components()
			.all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
	{
		return Err(tr!("manifest.relative_path", field = what, path = format!("{path:?}")));
	}
	Ok(())
}

/// Checks a context entry: relative, inside the package, `.luau` or `.lua`.
fn entry_path(what: &str, path: &str) -> Result<(), String> {
	relative(what, path)?;
	match Path::new(path).extension().and_then(|e| e.to_str()) {
		Some("luau" | "lua") => Ok(()),
		_ => Err(tr!("manifest.entry_extension", field = what, path = format!("{path:?}"))),
	}
}

/// A manifest from `plugin.toml` text, checked against every schema-1 rule
/// that doesn't need the package's files.
///
/// # Errors
/// The first rule `text` breaks.
pub fn parse(text: &str) -> Result<Manifest, String> {
	if text.len() as u64 > MANIFEST_MAX {
		return Err(tr!("manifest.manifest_size").into_owned());
	}
	let mut table: toml::Table = toml::from_str(text).map_err(|e| e.message().to_owned())?;
	match table.get("schema") {
		None => return Err(tr!("manifest.missing_schema").into_owned()),
		Some(toml::Value::Integer(1)) => {},
		Some(toml::Value::Integer(n)) => {
			return Err(tr!("manifest.unsupported_schema", schema = n.to_string()));
		},
		Some(_) => return Err(tr!("manifest.integer_schema").into_owned()),
	}
	// Keep the original parser (including its unknown-key diagnostics) for
	// manifests that don't opt in. The version is a load rule, not metadata.
	let m: Manifest = if let Some(value) = table.remove("min_tern_version") {
		let toml::Value::String(minimum) = value else {
			return Err(tr!("manifest.invalid_minimum").into_owned());
		};
		if !crate::version::is_release(&minimum) {
			return Err(tr!("manifest.invalid_minimum").into_owned());
		}
		let mut manifest = table
			.try_into::<Manifest>()
			.map_err(|e| e.message().to_owned())?;
		manifest.min_tern = Some(minimum);
		manifest
	} else {
		toml::from_str(text).map_err(|e| e.message().to_owned())?
	};
	if !valid_id(&m.id) {
		return Err(tr!("manifest.invalid_id", id = format!("{:?}", m.id)));
	}
	if m.id == "tern" {
		return Err(tr!("manifest.reserved_id").into_owned());
	}
	let name_len = m.name.chars().count();
	if !(1..=64).contains(&name_len) {
		return Err(tr!("manifest.name_length").into_owned());
	}
	if m.host.is_none() && m.window.is_none() && m.ui.is_empty() && m.syntaxes.is_empty() {
		return Err(tr!("manifest.needs_entry_or_syntaxes").into_owned());
	}
	if let Some(host) = &m.host {
		entry_path("host", host)?;
	}
	for cap in &m.capabilities {
		if !crate::replica::cap::known(cap) && !EMBEDS.contains(&cap.as_str()) {
			return Err(format!("unknown capability {cap:?}"));
		}
	}
	for (name, ui) in &m.ui {
		if !valid_id(name) {
			return Err(format!("invalid UI entry name {name:?}"));
		}
		entry_path("ui", &ui.entry)?;
		if !ui.slot.pane_scoped() {
			return Err(format!(
				"slot {:?} is not a pane's: a window entry mounts it with tern.ui.mount",
				ui.slot.name()
			));
		}
		for style in &ui.styles {
			relative("style", style)?;
		}
		for module in &ui.modules {
			relative("modules", module)?;
		}
		if ui.images.len() > crate::catalog::IMAGE_COUNT {
			return Err(format!("ui.{name}: more than {} images", crate::catalog::IMAGE_COUNT));
		}
		for image in &ui.images {
			relative("images", image)?;
		}
		if let Some(locales) = &ui.locales {
			relative("locales", locales)?;
		}
		for cap in &ui.capabilities {
			if crate::replica::cap::window_only(cap) {
				return Err(format!("ui.{name}: capability {cap:?} is window-only"));
			}
			if !crate::replica::cap::known(cap) && !EMBEDS.contains(&cap.as_str()) {
				return Err(format!("ui.{name}: unknown capability {cap:?}"));
			}
		}
	}
	if let Some(window) = &m.window {
		entry_path("window", window)?;
	}
	for style in m.styles.iter().chain(&m.widget_styles) {
		relative("style", style)?;
	}
	for syntax in &m.syntaxes {
		relative("syntax", syntax)?;
	}
	if m.icons.len() > ICON_COUNT {
		return Err(format!("more than {ICON_COUNT} icons"));
	}
	for (name, path) in &m.icons {
		if !valid_id(name) {
			return Err(format!("invalid icon name {name:?}"));
		}
		relative("icon", path)?;
		if Path::new(path).extension().and_then(|e| e.to_str()) != Some("svg") {
			return Err(format!("icon {name:?}: {path:?} is not an .svg file"));
		}
	}
	if let Some(locales) = &m.locales {
		relative("locales", locales)?;
	}
	if let Some(locale) = &m.default_locale {
		parse_locale("default_locale", locale)?;
	}
	for locale in m.l10n.keys() {
		parse_locale("l10n", locale)?;
	}
	if m.host.is_none() && m.ui.is_empty() && !m.blocks.is_empty() {
		return Err(tr!("manifest.blocks_need_entry").into_owned());
	}
	if !m.ui.is_empty() {
		for block in &m.blocks {
			let name = block.ui.as_deref().unwrap_or(crate::catalog::MAIN_UI);
			if m.ui.contains_key(name) {
				continue;
			}
			// Without an entry of its own, a block is its host entry's to draw.
			if block.ui.is_some() || m.host.is_none() {
				return Err(format!("block {:?} names no UI entry {name:?}", block.id));
			}
			// Unless the package meant to have one: a near `main` no block asks
			// for by name.
			let slip = m.ui.keys().find(|entry| {
				one_slip(entry, name) && !m.blocks.iter().any(|b| b.ui.as_ref() == Some(*entry))
			});
			if let Some(slip) = slip {
				return Err(format!(
					"block {:?} names no UI entry {name:?}: is [ui.{slip}] a misspelt [ui.{name}]?",
					block.id
				));
			}
		}
	} else if let Some(block) = m.blocks.iter().find(|b| b.ui.is_some()) {
		return Err(format!("block {:?} names a UI entry but the package has none", block.id));
	}
	if m.host.is_none() && !m.lenses.is_empty() {
		return Err(tr!("manifest.lenses_need_host").into_owned());
	}
	let mut seen = HashSet::new();
	for block in &m.blocks {
		if !valid_id(&block.id) {
			return Err(tr!("manifest.invalid_block_id", id = format!("{:?}", block.id)));
		}
		if !seen.insert(&block.id) {
			return Err(tr!("manifest.duplicate_block_id", id = format!("{:?}", block.id)));
		}
	}
	let mut seen = HashSet::new();
	for lens in &m.lenses {
		if !valid_id(&lens.id) {
			return Err(tr!("manifest.invalid_lens_id", id = format!("{:?}", lens.id)));
		}
		if !seen.insert(&lens.id) {
			return Err(tr!("manifest.duplicate_lens_id", id = format!("{:?}", lens.id)));
		}
		if lens.patterns.is_empty() {
			return Err(tr!("manifest.lens_missing_pattern", id = format!("{:?}", lens.id)));
		}
	}
	Ok(m)
}

/// Whether `name` is one typing slip from `word`: a letter changed, added or
/// left out, or two neighbors swapped.
fn one_slip(name: &str, word: &str) -> bool {
	let (a, b) = (name.as_bytes(), word.as_bytes());
	let same = a.iter().zip(b).take_while(|(x, y)| x == y).count();
	match (&a[same..], &b[same..]) {
		([_, a @ ..], [_, b @ ..]) if a == b => true,
		([_, a @ ..], b) if a == b => true,
		(a, [_, b @ ..]) if a == b => true,
		([x, y, a @ ..], [v, w, b @ ..]) => x == w && y == v && a == b,
		_ => false,
	}
}

fn parse_locale(field: &str, tag: &str) -> Result<Locale, String> {
	Locale::parse(tag)
		.map_err(|_| tr!("manifest.invalid_locale", field = field, tag = format!("{tag:?}")))
}

/// The packages in `plugins_dir`: subdirectories with a `plugin.toml`
/// (symlinks followed) and `<name>.path` files whose trimmed content is an
/// absolute package directory. A missing directory holds none.
#[must_use]
pub fn load(plugins_dir: &Path) -> Installed {
	let mut installed = Installed::default();
	let Ok(read) = fs::read_dir(plugins_dir) else {
		return installed;
	};
	let mut names: Vec<_> = read.filter_map(Result::ok).map(|e| e.path()).collect();
	names.sort();
	let mut packages: Vec<Package> = Vec::new();
	for path in names {
		let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
			continue;
		};
		if name.starts_with('.') {
			continue;
		}
		let dir = if path.extension().is_some_and(|e| e == "path") && path.is_file() {
			match link(&path) {
				Ok(dir) => dir,
				Err(error) => {
					installed.problems.push(problem(&path, error));
					continue;
				},
			}
		} else if path.is_dir() {
			path
		} else {
			continue;
		};
		let checked = package(&dir).and_then(|package| {
			let release = option_env!("TERN_BUILD_COMMIT")
				.filter(|commit| !commit.is_empty())
				.and(option_env!("TERN_VERSION"));
			package.manifest.check_version(release)?;
			Ok(package)
		});
		match checked {
			Ok(package) if packages.iter().any(|p| p.id() == package.id()) => {
				installed
					.problems
					.push(problem(&dir, tr!("manifest.duplicate_id", id = package.id())));
			},
			Ok(package) => packages.push(package),
			Err(error) => installed.problems.push(problem(&dir, error)),
		}
	}
	packages.sort_by(|a, b| a.id().cmp(b.id()));
	for extra in packages.drain(PLUGINS_MAX.min(packages.len())..) {
		installed
			.problems
			.push(problem(&extra.dir, tr!("manifest.too_many_plugins").into_owned()));
	}
	installed.packages = packages;
	installed
}

/// A problem with `dir`.
fn problem(dir: &Path, error: String) -> Problem {
	Problem { dir: dir.display().to_string(), error }
}

/// The package directory a `.path` file names.
fn link(file: &Path) -> Result<PathBuf, String> {
	let text =
		fs::read_to_string(file).map_err(|e| tr!("manifest.read_link", error = e.to_string()))?;
	let dir = PathBuf::from(text.trim());
	if !dir.is_absolute() {
		return Err(tr!("manifest.relative_link", target = format!("{:?}", text.trim())));
	}
	if !dir.is_dir() {
		return Err(tr!("manifest.link_not_dir", target = dir.to_string_lossy()));
	}
	Ok(dir)
}

/// [`ui_source`]'s rule for bytes: a bounded regular file beneath the
/// package.
fn package_bytes(dir: &Path, name: &str, limit: usize) -> Result<Vec<u8>, String> {
	use std::io::Read as _;
	let root = fs::canonicalize(dir).map_err(|e| e.to_string())?;
	let file = fs::canonicalize(dir.join(name)).map_err(|e| e.to_string())?;
	if !file.starts_with(&root) || !file.is_file() {
		return Err(format!("invalid package file: {name}"));
	}
	let mut bytes = Vec::new();
	fs::File::open(file)
		.map_err(|e| e.to_string())?
		.take(limit as u64 + 1)
		.read_to_end(&mut bytes)
		.map_err(|e| e.to_string())?;
	if bytes.len() > limit {
		return Err(format!("{name}: larger than {limit} bytes"));
	}
	Ok(bytes)
}

/// Reads only a bounded regular file beneath the package, including symlink
/// resolution; `over` says why a file larger than `limit` is refused.
fn ui_source(
	dir: &Path,
	name: &str,
	limit: usize,
	over: impl FnOnce() -> String,
) -> Result<String, String> {
	use std::io::Read as _;
	let root = fs::canonicalize(dir).map_err(|e| e.to_string())?;
	let file = fs::canonicalize(dir.join(name)).map_err(|e| e.to_string())?;
	if !file.starts_with(&root) || !file.is_file() {
		return Err(format!("invalid UI source: {name}"));
	}
	let mut source = String::new();
	fs::File::open(file)
		.map_err(|e| e.to_string())?
		.take(limit as u64 + 1)
		.read_to_string(&mut source)
		.map_err(|e| e.to_string())?;
	if source.len() > limit {
		return Err(over());
	}
	Ok(source)
}

/// Why UI entry `name` does not fit [`crate::replica::SOURCE_LIMIT`].
fn over_source_limit(name: &str) -> String {
	format!(
		"ui.{name}: its entry, modules and messages are over the {}-byte UI source limit (comments \
		 count)",
		crate::replica::SOURCE_LIMIT
	)
}

/// UI entry `name` of the package in `dir`: its source, modules, messages
/// and confined styles within the source and style budgets (`styled` counts
/// the package's style bytes so far), sealed under its identity.
fn ui_bundle(
	dir: &Path,
	manifest: &Manifest,
	name: &str,
	decl: &UiDecl,
	styled: &mut usize,
) -> Result<crate::catalog::UiBundle, String> {
	// Counted as `catalog::source_size` counts it, so what links publishes.
	let over = || over_source_limit(name);
	let source = ui_source(dir, &decl.entry, crate::replica::SOURCE_LIMIT, over)?;
	let mut left = crate::replica::SOURCE_LIMIT - source.len();
	if decl.modules.len() > crate::catalog::MODULE_LIMIT {
		return Err(format!("ui.{name}: more than {} modules", crate::catalog::MODULE_LIMIT));
	}
	let mut modules = BTreeMap::new();
	for file in &decl.modules {
		let stem = Path::new(file)
			.file_stem()
			.and_then(|s| s.to_str())
			.filter(|stem| crate::catalog::module_name_ok(stem))
			.ok_or_else(|| format!("invalid UI module: {file}"))?;
		let text = ui_source(dir, file, left.checked_sub(stem.len()).ok_or_else(over)?, over)?;
		left -= stem.len() + text.len();
		if modules.insert(stem.to_owned(), text).is_some() {
			return Err(format!("{file}: two UI modules named {stem}"));
		}
	}
	// An entry sees its own catalog, or the package's `ui.*` messages; never
	// the service's.
	let mut messages = crate::catalog::UiMessages::new();
	let (rel, own) = match &decl.locales {
		Some(rel) => (Some(Path::new(rel.as_str())), true),
		None => (disk::discover(dir, manifest.locales.as_deref().map(Path::new)), false),
	};
	if let Some(rel) = rel {
		for (locale, catalog) in disk::load(dir, rel)? {
			let ui: BTreeMap<_, _> = catalog
				.messages
				.into_iter()
				.filter(|(k, _)| own || k.starts_with("ui."))
				.collect();
			let size = ui.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>();
			if size > left {
				return Err(over());
			}
			left -= size;
			if !ui.is_empty() {
				messages.insert(locale.tag().to_owned(), ui);
			}
		}
	}
	let mut styles = String::new();
	let selector = format!(".plugin-mount[data-plugin=\"{}\"][data-ui=\"{name}\"]", manifest.id);
	let expected = stencil_ui::css::parse_selectors(&selector).map_err(|e| e.to_string())?;
	for style in &decl.styles {
		let text = ui_source(dir, style, STYLES_MAX.saturating_sub(*styled), || {
			tr!("manifest.styles_size").into_owned()
		})?;
		if *styled + text.len() + selector.len() + 16 > STYLES_MAX {
			return Err(tr!("manifest.styles_size").into_owned());
		}
		let mut external = false;
		let _ = stencil_ui::css::rewrite_urls(&text, &mut |url| {
			external |= !url.starts_with('#');
			None
		});
		if external {
			return Err(format!("{style}: pane styles cannot load external resources"));
		}
		let (_, errors) = stencil_ui::css::parse_stylesheet_deferred(&text, style);
		if let Some(error) = errors.first() {
			return Err(error.to_string());
		}
		let start = styles.len();
		styles.push_str(&format!("\n@scope ({selector}) {{\n"));
		styles.push_str(&text);
		styles.push_str("\n}\n");
		let (sheet, errors) = stencil_ui::css::parse_stylesheet_deferred(&styles[start..], style);
		if let Some(error) = errors.first() {
			return Err(error.to_string());
		}
		if !sheet.font_faces.is_empty()
			|| sheet.rules.iter().any(|r| {
				!matches!(r.conditions.first(), Some(stencil_ui::css::RuleCondition::Scope { roots, limits })
					if roots.as_slice() == expected.as_slice() && limits.is_empty())
			}) {
			return Err(format!("{style}: rule outside the UI subtree"));
		}
		*styled += styles.len() - start;
	}
	let mut images = BTreeMap::new();
	let mut pictured = 0usize;
	for file in &decl.images {
		use stencil_encoding::base64::Engine as _;
		let bytes = package_bytes(dir, file, crate::catalog::IMAGE_MAX)?;
		if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
			return Err(format!("{file}: UI images are PNG"));
		}
		pictured += bytes.len();
		if pictured > crate::catalog::IMAGES_MAX {
			return Err(format!("ui.{name}: images exceed {} bytes", crate::catalog::IMAGES_MAX));
		}
		let stem = Path::new(file)
			.file_stem()
			.and_then(|s| s.to_str())
			.ok_or_else(|| format!("invalid UI image: {file}"))?;
		let encoded = stencil_encoding::base64::STANDARD.encode(&bytes);
		if images.insert(stem.to_owned(), encoded).is_some() {
			return Err(format!("{file}: two UI images named {stem}"));
		}
	}
	let native_resources = crate::catalog::NativeResources {
		terminal: decl.capabilities.iter().any(|c| c == "terminal.embed"),
		web:      decl.capabilities.iter().any(|c| c == "web.embed"),
	};
	Ok(crate::catalog::UiBundle {
		hash: String::new(),
		name: name.to_owned(),
		source,
		modules,
		messages,
		slot: decl.slot,
		native_resources,
		capabilities: decl
			.capabilities
			.iter()
			.filter(|c| !EMBEDS.contains(&c.as_str()))
			.cloned()
			.collect(),
		styles,
		images,
	}
	.sealed())
}

/// Icon file `path` of the package in `dir`: a bounded UTF-8 SVG that
/// draws.
fn icon_file(dir: &Path, path: &str) -> Result<String, String> {
	let bytes = package_bytes(dir, path, ICON_MAX)?;
	let svg = String::from_utf8(bytes).map_err(|_| format!("{path} is not UTF-8"))?;
	stencil_icons::check_svg(&svg).map_err(|e| format!("{path}: {e}"))?;
	Ok(svg)
}

/// The package in `dir`: its manifest, entries and styles, or the problem
/// that keeps it from loading.
///
/// # Errors
/// When `plugin.toml` is missing, too large or invalid, an entry or a
/// syntax is missing, or a style cannot be read or the styles are too large.
pub fn package(dir: &Path) -> Result<Package, String> {
	let file = dir.join("plugin.toml");
	let meta = fs::metadata(&file).map_err(|_| tr!("manifest.no_manifest").into_owned())?;
	if meta.len() > MANIFEST_MAX {
		return Err(tr!("manifest.manifest_size").into_owned());
	}
	let text = fs::read_to_string(&file)
		.map_err(|e| tr!("manifest.read_manifest", error = e.to_string()))?;
	let manifest = parse(&text)?;
	for entry in [&manifest.host, &manifest.window].into_iter().flatten() {
		if !dir.join(entry).is_file() {
			return Err(tr!("manifest.missing_entry", entry = entry.as_str()));
		}
	}
	let mut css = String::new();
	for style in &manifest.styles {
		let text = fs::read_to_string(dir.join(style))
			.map_err(|e| tr!("manifest.read_style", style = style.as_str(), error = e.to_string()))?;
		if css.len() + text.len() > STYLES_MAX {
			return Err(tr!("manifest.styles_size").into_owned());
		}
		if !css.is_empty() && !css.ends_with('\n') {
			css.push('\n');
		}
		css.push_str(&text);
	}
	let mut styled = css.len();
	let mut widget_css = String::new();
	let over = || tr!("manifest.styles_size").into_owned();
	for style in &manifest.widget_styles {
		if !widget_css.is_empty() && !widget_css.ends_with('\n') {
			widget_css.push('\n');
			styled += 1;
		}
		let text = ui_source(dir, style, STYLES_MAX.checked_sub(styled).ok_or_else(over)?, over)?;
		styled += text.len();
		widget_css.push_str(&text);
	}
	crate::widget::check_styles(&widget_css)?;
	let ui = manifest
		.ui
		.iter()
		.map(|(name, decl)| ui_bundle(dir, &manifest, name, decl, &mut styled))
		.collect::<Result<Vec<_>, _>>()?;
	let syntaxes = manifest
		.syntaxes
		.iter()
		.map(|syntax| {
			let path = dir.join(syntax);
			if path.exists() {
				Ok(path)
			} else {
				Err(tr!("manifest.missing_syntax", syntax = syntax.as_str()))
			}
		})
		.collect::<Result<_, _>>()?;
	// A broken icon file is named in the log and left out, so what names it
	// draws a puzzle; the rest of the plugin loads.
	let icons = manifest
		.icons
		.iter()
		.filter_map(|(name, path)| match icon_file(dir, path) {
			Ok(svg) => Some((name.clone(), svg)),
			Err(error) => {
				tracing::warn!(plugin = manifest.id, icon = name, %error, "unusable plugin icon");
				None
			},
		})
		.collect();
	let locales_dir =
		disk::discover(dir, manifest.locales.as_deref().map(Path::new)).map(Path::to_owned);
	let default_locale = manifest
		.default_locale
		.as_deref()
		.map_or(Ok(Locale::EN), |tag| parse_locale("default_locale", tag))?;
	Ok(Package {
		dir: dir.to_path_buf(),
		manifest,
		css,
		widget_css,
		ui,
		syntaxes,
		icons,
		locales_dir,
		default_locale,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	const FULL: &str = r#"
schema = 1
id = "k8s"
name = "Kubernetes"
version = "0.1.0"
description = "Pods and friends"
icon = "boxes"
host = "host.luau"
window = "window.luau"
styles = ["k8s.css"]

[[blocks]]
id = "pods"
title = "Pods"
files = ["*.yaml"]

[[blocks]]
id = "logs"
title = "Logs"
icon = "no-such-icon"
palette = false

[[lenses]]
id = "get"
match = ["kubectl get *", "k get *"]
"#;

	#[test]
	fn full_manifest() {
		let m = parse(FULL).expect("valid");
		assert_eq!(m.id, "k8s");
		assert_eq!(m.host.as_deref(), Some("host.luau"));
		assert_eq!(m.blocks.len(), 2);
		assert!(m.blocks[0].palette);
		assert!(!m.blocks[1].palette);
		assert_eq!(m.lenses[0].patterns, ["kubectl get *", "k get *"]);

		let package =
			Package { dir: "/p/k8s".into(), manifest: m, css: ".a{}".into(), ..Package::default() };
		let entry = package.entry(Status::Ready);
		assert_eq!(entry.blocks[1].icon, DEFAULT_ICON);
		assert_eq!(entry.blocks[0].icon, entry.icon);
		assert!(entry.host && entry.window);
		assert_eq!(entry.lenses[0].id, "get");
	}

	#[test]
	fn minimum_tern_version_is_optional_and_must_be_a_release() {
		let with = |value: &str| format!("min_tern_version = {value}\n{FULL}");
		let plugin = parse(FULL).unwrap();
		assert!(plugin.check_version(Some("0.0.1")).is_ok());
		assert!(
			parse(&with("'0.0.0'"))
				.unwrap()
				.check_version(Some("1.0.4"))
				.is_ok()
		);
		for value in ["'1.2'", "'1.2.3.4'", "'1.2.x'", "'>=1.0.0'", "'1.2.3-rc.1'", "42"] {
			rejects(&with(value), "min_tern_version must be");
		}
	}

	#[test]
	fn minimum_tern_version_compares_releases_numerically_but_not_development_builds() {
		let plugin = parse(&format!("min_tern_version = '1.0.10'\n{FULL}")).unwrap();
		let error = plugin.check_version(Some("1.0.9")).unwrap_err();
		for detail in ["k8s", "1.0.10", "1.0.9"] {
			assert!(error.contains(detail), "{error}");
		}
		for release in
			[Some("1.0.10"), Some("1.0.11"), Some("nightly"), Some(env!("CARGO_PKG_VERSION")), None]
		{
			plugin.check_version(release).unwrap();
		}
	}

	#[test]
	fn localized_metadata_merges_with_locale_fallback() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = tmp.path();
		write_package(
			dir,
			"k8s",
			r#"locales = "translations"
default_locale = "ja"
[[blocks]]
id = "pods"
title = "Pods"
[l10n.ja]
name = "クラスター"
[l10n.ja.blocks.pods]
title = "ポッド"
[l10n.fr]
description = "Une grappe"
"#,
		);
		fs::create_dir(dir.join("translations")).unwrap();
		fs::write(
			dir.join("translations/ja.toml"),
			"[manifest]\nname = 'Kubernetes 日本'\ndescription = '日本語'\n",
		)
		.unwrap();
		fs::write(
			dir.join("translations/fr.json"),
			r#"{"manifest":{"name":"Kubernetes FR","blocks":{"pods":{"title":"Pods FR"}}}}"#,
		)
		.unwrap();
		let loaded = package(dir).unwrap();
		assert_eq!(loaded.locales_dir.as_deref(), Some(Path::new("translations")));
		assert_eq!(loaded.default_locale.tag(), "ja");
		assert_eq!(loaded.manifest.l10n["ja"].name.as_deref(), Some("クラスター"));

		let entry = loaded.entry(Status::Ready);
		stencil_i18n::with_locale(Locale::parse("ja-JP").unwrap(), || {
			assert_eq!(entry.localized_name(), "クラスター");
			assert_eq!(entry.localized_description(), "日本語");
			assert_eq!(entry.blocks[0].localized_title(), "ポッド");
		});
		let fr = Locale::parse("fr-CA").unwrap();
		assert_eq!(entry.localized_name_for(&fr), "Kubernetes FR");
		assert_eq!(entry.localized_description_for(&fr), "Une grappe");
		assert_eq!(entry.blocks[0].localized_title_for(&fr), "Pods FR");
		assert_eq!(entry.localized_name_for(&Locale::EN), "k8s");
		assert_eq!(entry.localized_description_for(&Locale::EN), "");
		assert_eq!(entry.blocks[0].localized_title_for(&Locale::EN), "Pods");
		let catalog = crate::catalog::Catalog { plugins: vec![entry], ..Default::default() };
		let replica = crate::catalog::Catalog::from_json(&catalog.to_json()).unwrap();
		assert_eq!(replica, catalog);

		write_package(dir, "k8s", "");
		fs::rename(dir.join("translations"), dir.join("locales")).unwrap();
		let auto = package(dir).unwrap();
		assert_eq!(auto.locales_dir.as_deref(), Some(Path::new("locales")));
		assert_eq!(auto.default_locale, Locale::EN);
		assert_eq!(auto.entry(Status::Ready).localized_name_for(&fr), "Kubernetes FR");
	}

	fn rejects(text: &str, needle: &str) {
		let error = parse(text).expect_err(text);
		assert!(error.contains(needle), "{error:?} lacks {needle:?}");
	}

	#[test]
	fn rejections() {
		let base = "schema = 1\nid = \"x\"\nname = \"X\"\nversion = \"1\"\nhost = \"h.luau\"\n";
		rejects(&base.replace("\"x\"", "\"X-bad\""), "invalid id");
		rejects(&base.replace("\"x\"", "\"1x\""), "invalid id");
		rejects(&base.replace("\"x\"", "\"tern\""), "reserved");
		rejects(&base.replace("\"x\"", &format!("\"{}\"", "a".repeat(33))), "invalid id");
		rejects(&base.replace("schema = 1", "schema = 2"), "unsupported schema 2");
		rejects(&base.replace("schema = 1\n", ""), "missing schema");
		rejects(&base.replace("h.luau", "../h.luau"), "relative path");
		rejects(&base.replace("h.luau", "/abs/h.luau"), "relative path");
		rejects(&base.replace("h.luau", "h.js"), ".luau or .lua");
		rejects(&base.replace("\"X\"", "\"\""), "name");
		rejects(&base.replace("host = \"h.luau\"\n", ""), "host, window, ui");
		rejects(
			&base.replace(
				"host = \"h.luau\"",
				"window = \"w.luau\"\n[[blocks]]\nid = \"b\"\ntitle = \"B\"",
			),
			"blocks need a host",
		);
		rejects(
			&base.replace(
				"host = \"h.luau\"",
				"window = \"w.luau\"\n[[lenses]]\nid = \"l\"\nmatch = [\"a *\"]",
			),
			"lenses need a host",
		);
		rejects(&format!("{base}locales = \"../locales\"\n"), "relative path");
		rejects(&format!("{base}syntaxes = [\"../zed.sublime-syntax\"]\n"), "relative path");
		rejects(&format!("{base}syntaxes = [\"/abs/zed.sublime-syntax\"]\n"), "relative path");
		rejects(&format!("{base}syntaxes = [\"\"]\n"), "relative path");
		rejects(&format!("{base}[icons]\nMark = \"m.svg\"\n"), "invalid icon name");
		rejects(&format!("{base}[icons]\nmark = \"../m.svg\"\n"), "relative path");
		rejects(&format!("{base}[icons]\nmark = \"m.png\"\n"), "not an .svg");
		let nine = (0..9)
			.map(|i| format!("i{i} = \"i{i}.svg\"\n"))
			.collect::<Vec<_>>()
			.concat();
		rejects(&format!("{base}[icons]\n{nine}"), "more than 8 icons");
		rejects(&format!("{base}default_locale = \"!\"\n"), "valid language tag");
		rejects(&format!("{base}[l10n.\"!\"]\nname = \"X\"\n"), "valid language tag");
		rejects(&format!("{base}color = \"red\"\n"), "unknown field");
		rejects(
			&format!("{base}[[blocks]]\nid = \"b\"\ntitle = \"B\"\nshape = 1\n"),
			"unknown field",
		);
		rejects(
			&format!(
				"{base}[[blocks]]\nid = \"b\"\ntitle = \"B\"\n[[blocks]]\nid = \"b\"\ntitle = \"C\"\n"
			),
			"duplicate block id",
		);
		rejects(&format!("{base}[[lenses]]\nid = \"l\"\nmatch = []\n"), "at least one");
		rejects(&format!("{base}capabilities = [\"shell\"]\n"), "unknown capability");
		rejects(
			&format!("{base}[ui.main]\nentry = \"u.luau\"\ncapabilities = [\"fs.root\"]\n"),
			"unknown capability",
		);
		rejects(
			&format!("{base}[ui.main]\nentry = \"u.luau\"\ncapabilities = [\"tools\"]\n"),
			"window-only",
		);
		rejects(
			&format!("{base}[ui.main]\nentry = \"u.luau\"\nslot = \"overlay.panel\"\n"),
			"not a pane's",
		);
		rejects(&format!("{base}[ui.Main]\nentry = \"u.luau\"\n"), "invalid UI entry name");
		rejects(&format!("{base}[ui.main]\nentry = \"../u.luau\"\n"), "relative path");
		rejects(
			&format!("{base}[ui.side]\nentry = \"u.luau\"\nslot = \"sidebar.panel\"\n"),
			"not a pane's",
		);
		let side = "[ui.side]\nentry = \"u.luau\"\n[[blocks]]\nid = \"b\"\ntitle = \"B\"\n";
		rejects(&format!("{base}{side}ui = \"x\"\n"), "block \"b\" names no UI entry \"x\"");
		rejects(
			&format!("{}{side}", base.replace("host = \"h.luau\"\n", "")),
			"block \"b\" names no UI entry \"main\"",
		);
		let beside = parse(&format!("{base}{side}")).expect("the host entry draws the block");
		assert_eq!(beside.blocks[0].ui, None);
		for slip in ["mian", "man", "mainn", "nain"] {
			let entry = format!("{base}[ui.{slip}]\nentry = \"u.luau\"\n");
			let block = "[[blocks]]\nid = \"b\"\ntitle = \"B\"\n";
			rejects(&format!("{entry}{block}"), &format!("is [ui.{slip}] a misspelt [ui.main]?"));
			let named =
				format!("{entry}{block}[[blocks]]\nid = \"c\"\ntitle = \"C\"\nui = \"{slip}\"\n");
			parse(&named).expect("a block asks for the entry by that name");
		}
		rejects(
			&format!("{base}[[blocks]]\nid = \"b\"\ntitle = \"B\"\nui = \"side\"\n"),
			"the package has none",
		);
		rejects(&format!("{base}ui = \"u.luau\"\n"), "invalid type");
		rejects(&format!("{base}# {}\n", "x".repeat(65 << 10)), "64 KiB");
	}

	#[test]
	fn syntaxes() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = tmp.path();
		write_package(dir, "zed", "syntaxes = [\"syntaxes/zed.sublime-syntax\", \"./grammars\"]\n");
		assert_eq!(
			package(dir).expect_err("missing file"),
			"missing syntax syntaxes/zed.sublime-syntax"
		);
		fs::create_dir(dir.join("syntaxes")).unwrap();
		fs::write(dir.join("syntaxes/zed.sublime-syntax"), "").unwrap();
		assert_eq!(package(dir).expect_err("missing folder"), "missing syntax ./grammars");
		fs::create_dir(dir.join("grammars")).unwrap();
		let loaded = package(dir).unwrap();
		assert_eq!(
			loaded.syntaxes,
			[dir.join("syntaxes/zed.sublime-syntax"), dir.join("./grammars")],
			"absolute, in manifest order",
		);

		// Grammars alone make a plugin, with no entry.
		let only = parse(
			"schema = 1\nid = \"x\"\nname = \"X\"\nversion = \"1\"\nsyntaxes = \
			 [\"x.sublime-syntax\"]\n",
		)
		.expect("a grammar pack");
		assert_eq!(only.syntaxes, ["x.sublime-syntax"]);
	}

	#[test]
	fn sdk_syntax_example_loads() {
		let example = stencil_checkout::crate_dir!().join("../../sdk/plugins/examples/zed-syntax");
		let loaded = package(&example).expect("the example is a valid package");
		assert_eq!(loaded.syntaxes, [example.join("syntaxes/zed.sublime-syntax")]);
	}

	#[test]
	fn named_ui_entries_carry_their_own_identity_scope_styles_and_messages() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = tmp.path();
		write_package(
			dir,
			"multi",
			"[ui.main]\nentry = \"pane.luau\"\nmodules = [\"rows.luau\"]\nstyles = \
			 [\"pane.css\"]\ncapabilities = [\"git\", \"terminal.embed\"]\n[ui.side]\nentry = \
			 \"side.luau\"\nlocales = \"side\"\ncapabilities = [\"board\", \
			 \"board.write\"]\n[[blocks]]\nid = \"a\"\ntitle = \"A\"\n[[blocks]]\nid = \"b\"\ntitle \
			 = \"B\"\nui = \"side\"\n",
		);
		fs::write(dir.join("pane.luau"), "return {}").unwrap();
		fs::write(dir.join("rows.luau"), "return {}").unwrap();
		fs::write(dir.join("side.luau"), "return {}").unwrap();
		fs::write(dir.join("pane.css"), "p{color:red}").unwrap();
		fs::create_dir_all(dir.join("side")).unwrap();
		fs::write(dir.join("side/en.json"), r#"{"title":"Side"}"#).unwrap();
		let loaded = package(dir).unwrap();
		let [main, side] = &loaded.ui[..] else {
			panic!("two entries: {:?}", loaded.ui)
		};
		assert_eq!((&*main.name, &*side.name), ("main", "side"));
		assert!(
			main.modules.contains_key("rows") && side.modules.is_empty(),
			"modules are per entry"
		);
		assert!(main.styles.contains("[data-ui=\"main\"]") && side.styles.is_empty());
		assert!(loaded.css.is_empty(), "entry styles stay with their entry");
		assert_eq!(main.capabilities, ["git"], "embeds are native resources, not providers");
		assert!(main.native_resources.terminal && !side.native_resources.terminal);
		assert_eq!(side.capabilities, ["board", "board.write"]);
		assert_ne!(main.hash, side.hash);
		assert_eq!(main.hash, main.identity());
		assert_eq!(side.hash, side.identity());
		assert_eq!(loaded.manifest.blocks[1].ui.as_deref(), Some("side"));
	}

	#[test]
	fn widget_styles_share_the_package_budget_and_reject_global_rules() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = tmp.path();
		write_package(dir, "widget", "styles = [\"global.css\"]\nwidget_styles = [\"widget.css\"]\n");
		fs::write(dir.join("global.css"), " ".repeat(STYLES_MAX - 32)).unwrap();
		fs::write(dir.join("widget.css"), format!("{:32}", ".wg-v { color: red }")).unwrap();
		package(dir).expect("the exact shared budget fits");
		fs::write(dir.join("widget.css"), format!("{:33}", ".wg-v { color: red }")).unwrap();
		assert!(package(dir).unwrap_err().contains("larger than 256 KiB"));

		fs::write(dir.join("global.css"), "").unwrap();
		fs::write(dir.join("widget.css"), "@keyframes shared { from { opacity: 0 } }").unwrap();
		assert!(package(dir).is_err(), "a widget sheet cannot change global animations");
	}

	/// The package check counts an entry as the catalog decoder does: an
	/// entry at the limit links and decodes; one byte over (a module's name
	/// counts) refuses to link instead of breaking the catalog.
	#[test]
	fn an_entry_that_links_decodes() {
		let limit = crate::replica::SOURCE_LIMIT;
		let build = |body: usize, css: usize| {
			let tmp = tempfile::tempdir().unwrap();
			let dir = tmp.path().to_path_buf();
			write_package(
				&dir,
				"big",
				"[ui.main]\nentry = \"ui.luau\"\nmodules = [\"big.luau\"]\nstyles = [\"e.css\"]\n",
			);
			let entry = "return require(\"big\")";
			fs::write(dir.join("ui.luau"), entry).unwrap();
			fs::write(dir.join("big.luau"), "-".repeat(body - entry.len() - "big".len())).unwrap();
			fs::write(dir.join("e.css"), format!("p{{}}{}", " ".repeat(css))).unwrap();
			(tmp, package(&dir))
		};
		let (_tmp, at) = build(limit, 120 << 10);
		let at = at.expect("an entry at the limit links, its styles beside it");
		let catalog = crate::catalog::Catalog {
			plugins: vec![Entry { id: "big".into(), ui: at.ui, ..Entry::default() }],
			..crate::catalog::Catalog::default()
		};
		let back = crate::catalog::Catalog::from_json(&catalog.to_json()).unwrap();
		assert_eq!(back.plugins[0].status, Status::Ready);
		let (_tmp, over) = build(limit + 1, 0);
		assert!(over.unwrap_err().contains(&limit.to_string()), "the error names the limit");
	}

	const MARK: &str = "<svg viewBox='0 0 16 16' stroke='currentColor'><path d='M2 8h12'/></svg>";

	#[test]
	fn package_icons_come_before_tern_s_and_stay_in_their_package() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = tmp.path().join("k8s");
		write_package(
			&dir,
			"k8s",
			"icon = \"mark\"\n[icons]\nmark = \"icons/mark.svg\"\nfolder = \
			 \"icons/folder.svg\"\n[[blocks]]\nid = \"a\"\ntitle = \"A\"\n[[blocks]]\nid = \
			 \"b\"\ntitle = \"B\"\nicon = \"folder\"\n[[blocks]]\nid = \"c\"\ntitle = \"C\"\nicon = \
			 \"terminal\"\n",
		);
		fs::create_dir(dir.join("icons")).unwrap();
		let folder = MARK.replace("M2 8h12", "M2 4h12v8H2z");
		fs::write(dir.join("icons/mark.svg"), MARK).unwrap();
		fs::write(dir.join("icons/folder.svg"), &folder).unwrap();
		let entry = package(&dir).unwrap().entry(Status::Ready);
		let mark = tern_surface::icons::package_key("k8s", "mark", MARK);
		assert_eq!(entry.icon, mark);
		assert_eq!(entry.blocks[0].icon, mark, "a block without an icon wears the plugin's");
		assert_eq!(
			entry.blocks[1].icon,
			tern_surface::icons::package_key("k8s", "folder", &folder),
			"the package's own icon wins over Tern's of the same name"
		);
		assert_eq!(entry.blocks[2].icon, "terminal");
		assert_eq!(entry.icons.len(), 2);
		let catalog = crate::catalog::Catalog { plugins: vec![entry], ..Default::default() };
		assert_eq!(crate::catalog::Catalog::from_json(&catalog.to_json()).unwrap(), catalog);

		let other = tmp.path().join("other");
		write_package(&other, "other", "icon = \"mark\"\n");
		assert_eq!(package(&other).unwrap().entry(Status::Ready).icon, DEFAULT_ICON);
	}

	#[test]
	fn a_broken_icon_file_draws_a_puzzle_and_the_plugin_still_loads() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = tmp.path();
		write_package(dir, "x", "icon = \"mark\"\n[icons]\nmark = \"mark.svg\"\n");
		let broken = [
			None,
			Some("<svg><path/></svg>".to_owned()),
			Some(" ".repeat(ICON_MAX + 1)),
			Some("<svg viewBox='0 0 16 16'><path d=".to_owned()),
		];
		for file in broken {
			if let Some(file) = &file {
				fs::write(dir.join("mark.svg"), file).unwrap();
			}
			let loaded = package(dir).expect("the plugin loads");
			assert!(loaded.icons.is_empty(), "{file:?}");
			assert_eq!(loaded.entry(Status::Ready).icon, DEFAULT_ICON);
		}
		assert!(
			icon_file(dir, "mark.svg")
				.unwrap_err()
				.starts_with("mark.svg: not XML")
		);
		fs::write(dir.join("mark.svg"), MARK).unwrap();
		assert_eq!(package(dir).unwrap().icons.len(), 1);
	}

	fn write_package(dir: &Path, id: &str, extra: &str) {
		fs::create_dir_all(dir).unwrap();
		fs::write(
			dir.join("plugin.toml"),
			format!(
				"schema = 1\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1\"\nhost = \
				 \"host.luau\"\n{extra}"
			),
		)
		.unwrap();
		fs::write(dir.join("host.luau"), "").unwrap();
	}

	#[test]
	fn load_directory() {
		let tmp = tempfile::tempdir().unwrap();
		let plugins = tmp.path().join("plugins");
		assert_eq!(load(&plugins), Installed::default());

		write_package(&plugins.join("b-dir"), "beta", "styles = [\"a.css\", \"b.css\"]\n");
		fs::write(plugins.join("b-dir/a.css"), ".a{}").unwrap();
		fs::write(plugins.join("b-dir/b.css"), ".b{}\n").unwrap();
		write_package(&plugins.join("a-dir"), "zeta", "");
		write_package(&plugins.join("c-dir"), "zeta", "");
		write_package(&plugins.join("d-dir"), "nohost", "");
		fs::remove_file(plugins.join("d-dir/host.luau")).unwrap();
		fs::create_dir_all(plugins.join("e-empty")).unwrap();
		let linked = tmp.path().join("linked");
		write_package(&linked, "alpha", "");
		fs::write(plugins.join("alpha.path"), format!("{}\n", linked.display())).unwrap();
		fs::write(plugins.join("bad.path"), "relative/dir").unwrap();
		#[cfg(unix)]
		std::os::unix::fs::symlink(tmp.path().join("linked"), plugins.join("f-symlink")).unwrap();

		let installed = load(&plugins);
		let ids: Vec<&str> = installed.packages.iter().map(Package::id).collect();
		assert_eq!(ids, ["alpha", "beta", "zeta"]);
		assert_eq!(installed.packages[1].css, ".a{}\n.b{}\n");
		assert_eq!(installed.packages[2].dir, plugins.join("a-dir"));
		assert_eq!(installed.packages[0].dir, linked);
		let errors: Vec<(&str, &str)> = installed
			.problems
			.iter()
			.map(|p| (Path::new(&p.dir).file_name().unwrap().to_str().unwrap(), &*p.error))
			.collect();
		assert!(errors.contains(&("c-dir", "duplicate id zeta")), "{errors:?}");
		assert!(errors.contains(&("d-dir", "missing entry host.luau")), "{errors:?}");
		assert!(errors.contains(&("e-empty", "no plugin.toml")), "{errors:?}");
		assert!(
			errors
				.iter()
				.any(|(d, e)| *d == "bad.path" && e.contains("absolute")),
			"{errors:?}"
		);
		#[cfg(unix)]
		assert!(errors.contains(&("f-symlink", "duplicate id alpha")), "{errors:?}");
	}

	#[test]
	fn too_many() {
		let tmp = tempfile::tempdir().unwrap();
		for i in 0..PLUGINS_MAX + 2 {
			write_package(&tmp.path().join(format!("p{i:03}")), &format!("p{i:03}"), "");
		}
		let installed = load(tmp.path());
		assert_eq!(installed.packages.len(), PLUGINS_MAX);
		assert_eq!(installed.problems.len(), 2);
		assert!(
			installed
				.problems
				.iter()
				.all(|p| p.error == "too many plugins")
		);
	}
}
