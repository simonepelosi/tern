//! What a host's plugins provide.
//!
//! Every replica of the host's panes shares the catalog (sent in
//! `Welcome.plugins`), so windows, iOS and the web tab claim the same
//! commands and list the same block types without running Lua.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use stencil_i18n::{Locale, active_locale};
use tern_lens::command::Command;

use crate::glob;

/// The built-in canvas block's kind, which no plugin defines: hosts with
/// [`Catalog::canvas`] run it natively.
pub const CANVAS: &str = "tern.canvas";

/// Every plugin a host found, with the problems that kept others out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
	/// Installed plugins, sorted by id.
	pub plugins:  Vec<Entry>,
	/// Directories that are not plugins, and why.
	pub problems: Vec<Problem>,
	/// Whether the host runs Luau with native code generation.
	pub jit:      bool,
	/// Whether this host supports the built-in [`CANVAS`] block.
	/// Missing on older hosts, which windows must not send canvas launches to.
	#[serde(default)]
	pub canvas:   bool,
}

/// The UI entry a block type renders with when it names none.
pub const MAIN_UI: &str = "main";
/// Most images one UI entry carries.
pub const IMAGE_COUNT: usize = 32;
/// Largest image, in bytes.
pub const IMAGE_MAX: usize = 256 << 10;
/// Largest total of one entry's images, in bytes.
pub const IMAGES_MAX: usize = 1 << 20;
/// Most icons one package ships (`[icons]`).
pub const ICON_COUNT: usize = 8;
/// Largest icon file, in bytes.
pub const ICON_MAX: usize = 32 << 10;

/// Whether `id` matches `^[a-z][a-z0-9-]{0,31}$`: a plugin's id, a widget's
/// within its plugin, or an icon's name.
pub fn valid_id(id: &str) -> bool {
	let mut bytes = id.bytes();
	bytes.next().is_some_and(|b| b.is_ascii_lowercase())
		&& id.len() <= 32
		&& bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Largest total of a package's style sheets: its top-level `styles` and
/// every entry's confined `[ui.<name>] styles` share it.
pub const STYLES_MAX: usize = 256 << 10;

/// Most modules one UI entry may package.
pub const MODULE_LIMIT: usize = 32;

/// Whether `name` may name a UI module (`require(name)`).
#[must_use]
pub fn module_name_ok(name: &str) -> bool {
	!name.is_empty()
		&& name.len() <= 64
		&& name
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

/// Bytes a UI entry's Luau takes against [`crate::replica::SOURCE_LIMIT`]:
/// the entry, its modules (name and text) and its messages (key and text).
/// The package check, the catalog decoder and the replica all count with
/// this, so an entry that links also publishes and runs. Styles count
/// against [`STYLES_MAX`], images against [`IMAGES_MAX`].
#[must_use]
pub fn source_size(
	entry: &str,
	modules: &BTreeMap<String, String>,
	messages: &UiMessages,
) -> usize {
	entry.len()
		+ modules
			.iter()
			.map(|(k, v)| k.len() + v.len())
			.sum::<usize>()
		+ messages
			.values()
			.flat_map(|m| m.iter())
			.map(|(k, v)| k.len() + v.len())
			.sum::<usize>()
}

impl UiBundle {
	/// Whether its images keep to [`IMAGE_COUNT`], [`IMAGE_MAX`] and
	/// [`IMAGES_MAX`] (measured in their base64 form, the transport's).
	pub fn images_fit(&self) -> bool {
		let encoded = |n: usize| n.div_ceil(3) * 4;
		self.images.len() <= IMAGE_COUNT
			&& self.images.values().all(|b| b.len() <= encoded(IMAGE_MAX))
			&& self.images.values().map(String::len).sum::<usize>() <= encoded(IMAGES_MAX)
	}
}

/// One named UI entry of a package (`[ui.<name>]`), delivered with the
/// catalog and identified by the SHA-256 of everything it runs, shows and
/// may reach: source, modules, messages, styles, slot and scope.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiBundle {
	/// Content identity checked before a replica runs the bundle.
	pub hash:             String,
	/// The entry's name within its package (`[ui.<name>]`; empty for
	/// Tern's built-in bundles).
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub name:             String,
	/// Restricted Luau entry source.
	pub source:           String,
	/// Modules the entry may `require` by name, packaged with it.
	#[serde(default)]
	pub modules:          std::collections::BTreeMap<String, String>,
	/// The package's `ui.*` messages by locale tag, for `tern.i18n.t`.
	#[serde(default)]
	pub messages:         UiMessages,
	/// Where an instance of this bundle mounts relative to its owner.
	#[serde(default)]
	pub slot:             crate::replica::slots::Slot,
	/// Whether Tern may offer a host-owned source picker for each resource.
	/// A declaration is never authorization to open a pane or URL.
	#[serde(default)]
	pub native_resources: NativeResources,
	/// The entry's declared capabilities: the most its instances may reach,
	/// once the user approved them ([`crate::replica::cap::authorize`]).
	#[serde(default)]
	pub capabilities:     Vec<String>,
	/// The entry's style sheets, confined to its mounts
	/// (`.plugin-mount[data-plugin=…][data-ui=…]`).
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub styles:           String,
	/// The entry's PNG images by file stem, base64 (standard alphabet): the
	/// only pictures its instances draw, granted to each mount by name.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub images:           BTreeMap<String, String>,
}

/// Which resource requests a pure UI may present for explicit host
/// authorization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeResources {
	/// Request a read-only mirror of an existing terminal viewport.
	pub terminal: bool,
	/// Request a private view of a page already open on this connection.
	pub web:      bool,
}

/// Messages by locale tag, then key.
pub type UiMessages =
	std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;

impl UiBundle {
	/// Compute the lowercase SHA-256 identity of a lone entry (a built-in
	/// bundle, or a package without modules or messages).
	pub fn content_hash(source: &str) -> String {
		Self { source: source.to_owned(), ..Self::default() }.identity()
	}

	/// The identity of the entry: every byte a replica runs or shows, and
	/// where it mounts and what it may reach, so a changed scope or style is
	/// a new bundle whose instances lease anew. Parts left at their defaults
	/// add nothing, so a bare source hashes as [`Self::content_hash`].
	pub fn identity(&self) -> String {
		use sha2::Digest as _;
		let mut h = sha2::Sha256::new();
		h.update(self.source.as_bytes());
		for (name, text) in &self.modules {
			for part in ["\0module\0", name, "\0", text] {
				h.update(part.as_bytes());
			}
		}
		for (locale, entries) in &self.messages {
			for (key, text) in entries {
				for part in ["\0message\0", locale, "\0", key, "\0", text] {
					h.update(part.as_bytes());
				}
			}
		}
		if !self.name.is_empty() {
			h.update(["\0name\0", &self.name].concat().as_bytes());
		}
		if self.slot != crate::replica::slots::Slot::default() {
			h.update(["\0slot\0", self.slot.name()].concat().as_bytes());
		}
		let NativeResources { terminal, web } = self.native_resources;
		if terminal || web {
			h.update(format!("\0native\0{terminal}\0{web}").as_bytes());
		}
		for cap in &self.capabilities {
			h.update(["\0cap\0", cap].concat().as_bytes());
		}
		if !self.styles.is_empty() {
			h.update(["\0styles\0", &self.styles].concat().as_bytes());
		}
		for (name, png) in &self.images {
			for part in ["\0image\0", name, "\0", png] {
				h.update(part.as_bytes());
			}
		}
		stencil_encoding::hex::encode(&h.finalize())
	}

	/// The bundle with its [`Self::hash`] computed.
	#[must_use]
	pub fn sealed(mut self) -> Self {
		self.hash = self.identity();
		self
	}

	/// Its [`source_size`].
	#[must_use]
	pub fn source_size(&self) -> usize {
		source_size(&self.source, &self.modules, &self.messages)
	}

	/// Why a replica must not run it: over a budget, or not what its
	/// [`Self::hash`] seals.
	fn fault(&self) -> Option<String> {
		let limit = crate::replica::SOURCE_LIMIT;
		let size = self.source_size();
		if size > limit {
			Some(format!(
				"UI entry {} is {size} bytes, over the {limit}-byte UI source limit",
				self.name
			))
		} else if self.styles.len() > STYLES_MAX {
			Some(format!("UI entry {} styles exceed {STYLES_MAX} bytes", self.name))
		} else if !self.images_fit() {
			Some(format!("UI entry {} images exceed their limits", self.name))
		} else if self.hash != self.identity() {
			Some(format!("invalid UI source bundle {}", self.name))
		} else {
			None
		}
	}
}

/// One installed plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
	/// Unique id (`k8s`).
	pub id:                  String,
	/// Display name.
	pub name:                String,
	/// Free-form version.
	pub version:             String,
	/// One-line description (may be empty).
	pub description:         String,
	/// Icon name (`tern_surface::icons::resolve`): one of [`Self::icons`]'
	/// keys, or Tern's.
	pub icon:                String,
	/// The package's own icons (`[icons]`), SVG source by name; missing from
	/// older hosts.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub icons:               BTreeMap<String, String>,
	/// The manifest's `styles`, concatenated.
	pub css:                 String,
	/// The manifest's `widget_styles`, installed only for matching renderers.
	#[serde(default, skip_serializing_if = "String::is_empty")]
	pub widget_css:          String,
	/// Its named UI entries, by name. No file or machine access is provided
	/// to them beyond the capabilities the user approved.
	#[serde(default, rename = "ui_entries", skip_serializing_if = "Vec::is_empty")]
	pub ui:                  Vec<UiBundle>,
	/// Whether an older host sent the single `ui` bundle this catalog no
	/// longer carries ([`Catalog::from_json`] fails the entry for it).
	#[serde(default, rename = "ui", skip_serializing)]
	pub legacy_ui:           Legacy,
	/// Block types it defines.
	pub blocks:              Vec<BlockType>,
	/// Command lenses it claims.
	pub lenses:              Vec<LensRule>,
	/// Whether it has a host-context entry.
	pub host:                bool,
	/// Whether it has a window-context entry.
	pub window:              bool,
	/// The capabilities its window entry asks for (`capabilities`), for the
	/// user to approve.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub window_capabilities: Vec<String>,
	/// Whether it runs.
	pub status:              Status,
	/// Its hooks paused now for running over their budget (`timer`,
	/// `command <id>`, …); missing from older hosts.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub paused:              Vec<String>,
	/// Localized metadata by canonical language tag.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub l10n:                BTreeMap<String, EntryL10n>,
}

/// Present when a peer sent a field this side no longer reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Legacy(pub bool);
impl<'de> Deserialize<'de> for Legacy {
	fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		serde::de::IgnoredAny::deserialize(d)?;
		Ok(Self(true))
	}
}

/// Why a plugin's UI cannot run across a protocol change.
pub const OLDER_HOST_UI: &str = "this host's Tern is older: its plugin UI uses the single `ui` \
                                 entry newer windows no longer read; update Tern on the host";
/// Why an older window shows a plugin as failed ([`Catalog::before_named_ui`]).
pub const NEWER_HOST_UI: &str =
	"this plugin's UI uses named `[ui.<name>]` entries this window cannot read; update Tern here";
/// Why an older window shows a plugin as failed ([`Catalog::before_large_ui`]).
pub const LARGER_HOST_UI: &str =
	"this plugin's UI entry is larger than this window can run; update Tern here";
/// The largest UI entry a window from before [`crate::replica::SOURCE_LIMIT`]
/// grew decodes, counted as it counts: source, modules, messages and styles.
pub const OLD_ENTRY_LIMIT: usize = 256 << 10;

/// Localized display metadata for one plugin and language tag.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryL10n {
	/// Display name in this locale.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub name:        Option<String>,
	/// Description in this locale.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub description: Option<String>,
}

impl Entry {
	/// The UI entry named `name`.
	#[must_use]
	pub fn ui(&self, name: &str) -> Option<&UiBundle> {
		self.ui.iter().find(|b| b.name == name)
	}

	/// The UI entry block type `block` renders with; `None` for one its host
	/// half draws with `view`.
	#[must_use]
	pub fn block_ui(&self, block: &BlockType) -> Option<&UiBundle> {
		self.ui(block.ui.as_deref().unwrap_or(MAIN_UI))
	}

	/// The display name in the active locale, or the manifest name.
	#[must_use]
	pub fn localized_name(&self) -> &str {
		self.localized_name_for(&active_locale())
	}

	/// The display name for `locale`, or the manifest name.
	#[must_use]
	pub fn localized_name_for(&self, locale: &Locale) -> &str {
		self
			.localized(locale, |entry| entry.name.as_deref())
			.unwrap_or(&self.name)
	}

	/// The description in the active locale, or the manifest description.
	#[must_use]
	pub fn localized_description(&self) -> &str {
		self.localized_description_for(&active_locale())
	}

	/// The description for `locale`, or the manifest description.
	#[must_use]
	pub fn localized_description_for(&self, locale: &Locale) -> &str {
		self
			.localized(locale, |entry| entry.description.as_deref())
			.unwrap_or(&self.description)
	}

	fn localized(&self, locale: &Locale, field: fn(&EntryL10n) -> Option<&str>) -> Option<&str> {
		if self.l10n.is_empty() {
			return None;
		}
		locale
			.fallback_chain()
			.iter()
			.find_map(|locale| field(self.l10n.get(locale.tag())?))
	}
}

/// A plugin block type (kind `<plugin>.<id>`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockType {
	/// Id within the plugin.
	pub id:         String,
	/// Title ("New <title> block"; pane title fallback).
	pub title:      String,
	/// Icon name.
	pub icon:       String,
	/// File-name globs it opens ("Open with <title>").
	pub files:      Vec<String>,
	/// Whether the palette offers "New <title> block", and the chooser and the
	/// phone's New list it.
	pub palette:    bool,
	/// Whether the block has its tab to itself: it opens in a tab of its
	/// own and never splits, floats or shares that tab (older catalogs
	/// have none).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub fullscreen: bool,
	/// The UI entry its panes mount (when `None`, [`MAIN_UI`] if the plugin
	/// has one; see [`Entry::block_ui`]).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ui:         Option<String>,
	/// Localized titles by canonical language tag.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub titles:     BTreeMap<String, String>,
}

impl BlockType {
	/// The title in the active locale, or the manifest title.
	#[must_use]
	pub fn localized_title(&self) -> &str {
		self.localized_title_for(&active_locale())
	}

	/// The title for `locale`, or the manifest title.
	#[must_use]
	pub fn localized_title_for(&self, locale: &Locale) -> &str {
		if self.titles.is_empty() {
			return &self.title;
		}
		locale
			.fallback_chain()
			.iter()
			.find_map(|locale| self.titles.get(locale.tag()))
			.unwrap_or(&self.title)
	}
}

/// A lens and the command globs it claims.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LensRule {
	/// Id within the plugin.
	pub id:       String,
	/// Globs over `program args…`.
	pub patterns: Vec<String>,
}

/// Whether a plugin runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
	/// Loaded and running.
	#[default]
	Ready,
	/// Turned off in settings.
	Disabled,
	/// Its entry failed to load.
	Failed(String),
}

/// A plugins-directory entry that isn't a usable plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
	/// The directory (or `.path` link) concerned.
	pub dir:   String,
	/// What is wrong with it.
	pub error: String,
}

impl Catalog {
	/// The catalog as JSON.
	#[must_use]
	pub fn to_json(&self) -> String {
		serde_json::to_string(self).unwrap_or_default()
	}

	/// A catalog from [`Catalog::to_json`] output.
	///
	/// # Errors
	/// When `text` is not a catalog.
	pub fn from_json(text: &str) -> Result<Self, String> {
		let mut catalog: Self = serde_json::from_str(text).map_err(|e| e.to_string())?;
		// An older host's single bundle is never silently dropped: its
		// plugin fails with the reason, so its blocks don't open empty.
		for entry in &mut catalog.plugins {
			if entry.legacy_ui.0 && entry.ui.is_empty() && entry.status == Status::Ready {
				entry.status = Status::Failed(OLDER_HOST_UI.to_owned());
			}
		}
		// A bundle no replica may run fails its own plugin, without its UI;
		// the rest of the catalog still arrives.
		for entry in &mut catalog.plugins {
			let mut names: Vec<&str> = entry.ui.iter().map(|b| b.name.as_str()).collect();
			names.sort_unstable();
			let fault = entry.ui.iter().find_map(UiBundle::fault).or_else(|| {
				names
					.windows(2)
					.any(|w| w[0] == w[1])
					.then(|| "two UI entries share a name".to_owned())
			});
			if let Some(fault) = fault {
				entry.ui.clear();
				entry.status = Status::Failed(fault);
			}
		}
		// A host's icons past the limits are dropped, not its plugin: they
		// draw as puzzles.
		for entry in &mut catalog.plugins {
			if entry.icons.len() > ICON_COUNT
				|| entry
					.icons
					.iter()
					.any(|(name, svg)| !valid_id(name) || svg.len() > ICON_MAX)
			{
				entry.icons.clear();
			}
		}
		for entry in &mut catalog.plugins {
			if !entry.widget_css.is_empty()
				&& (!valid_id(&entry.id)
					|| entry.widget_css.len() > STYLES_MAX
					|| crate::widget::check_styles(&entry.widget_css).is_err())
			{
				tracing::warn!(plugin = entry.id, "invalid widget stylesheet in plugin catalog");
				entry.widget_css.clear();
			}
		}
		Ok(catalog)
	}

	/// Every plugin's own icons, as `(plugin, name, svg)`
	/// (`tern_surface::icons::PackageIcons::set`).
	pub fn icons(&self) -> impl Iterator<Item = (&str, &str, &str)> {
		self.plugins.iter().flat_map(|entry| {
			entry
				.icons
				.iter()
				.map(|(name, svg)| (entry.id.as_str(), name.as_str(), svg.as_str()))
		})
	}

	/// The Ready plugin and block type of `kind` (`plugin.block`).
	#[must_use]
	pub fn block(&self, kind: &str) -> Option<(&Entry, &BlockType)> {
		let (plugin, block) = kind.split_once('.')?;
		let entry = self.ready().find(|e| e.id == plugin)?;
		let ty = entry.blocks.iter().find(|b| b.id == block)?;
		Some((entry, ty))
	}

	/// This catalog for a window from before [`crate::replica::SOURCE_LIMIT`]
	/// grew: each plugin with an entry over [`OLD_ENTRY_LIMIT`] fails with
	/// [`LARGER_HOST_UI`] instead of arriving with a bundle such a window
	/// refuses, which would make it drop the whole catalog.
	#[must_use]
	pub fn before_large_ui(&self) -> Self {
		let mut old = self.clone();
		for entry in &mut old.plugins {
			if entry
				.ui
				.iter()
				.any(|b| b.source_size() + b.styles.len() > OLD_ENTRY_LIMIT)
			{
				entry.ui.clear();
				if entry.status == Status::Ready {
					entry.status = Status::Failed(LARGER_HOST_UI.to_owned());
				}
			}
		}
		old
	}

	/// This catalog for a window older than named UI entries: each plugin
	/// with UI entries fails with [`NEWER_HOST_UI`] instead of arriving
	/// without them (such a window ignores `ui_entries`), so it says why.
	#[must_use]
	pub fn before_named_ui(&self) -> Self {
		let mut old = self.clone();
		for entry in &mut old.plugins {
			if !entry.ui.is_empty() {
				entry.ui.clear();
				if entry.status == Status::Ready {
					entry.status = Status::Failed(NEWER_HOST_UI.to_owned());
				}
			}
		}
		old
	}

	/// The Ready block types whose `files` globs match `file_name` (ASCII
	/// case-insensitive), in catalog order.
	#[must_use]
	pub fn openers(&self, file_name: &str) -> Vec<(&Entry, &BlockType)> {
		self
			.ready()
			.flat_map(|e| e.blocks.iter().map(move |b| (e, b)))
			.filter(|(_, b)| {
				b.files
					.iter()
					.any(|p| glob::matches_ignore_case(p, file_name))
			})
			.collect()
	}

	/// The lens (`plugin.lens`) claiming `cmd`: the first Ready plugin by id,
	/// then the first of its lenses in manifest order, with a pattern
	/// matching `program` and its arguments joined by single spaces.
	#[must_use]
	pub fn claim(&self, cmd: &Command<'_>) -> Option<String> {
		let has_lens = |e: &&Entry| !e.lenses.is_empty();
		if !self.ready().any(|e| has_lens(&e)) {
			return None;
		}
		let mut text = cmd.program.clone();
		for arg in &cmd.args {
			text.push(' ');
			text.push_str(arg);
		}
		let mut entries: Vec<&Entry> = self.ready().filter(has_lens).collect();
		entries.sort_by(|a, b| a.id.cmp(&b.id));
		entries.into_iter().find_map(|e| {
			e.lenses
				.iter()
				.find(|l| l.patterns.iter().any(|p| glob::matches(p, &text)))
				.map(|l| format!("{}.{}", e.id, l.id))
		})
	}

	/// The Ready plugins.
	pub fn ready(&self) -> impl Iterator<Item = &Entry> {
		self.plugins.iter().filter(|e| e.status == Status::Ready)
	}
}

#[cfg(test)]
mod tests {
	use tern_lens::Invocation;

	use super::*;

	fn entry(id: &str, status: Status, lenses: &[(&str, &[&str])]) -> Entry {
		Entry {
			id: id.into(),
			name: id.to_uppercase(),
			version: "1".into(),
			icon: "puzzle".into(),
			lenses: lenses
				.iter()
				.map(|(id, patterns)| LensRule {
					id:       (*id).into(),
					patterns: patterns.iter().map(|p| (*p).into()).collect(),
				})
				.collect(),
			host: true,
			status,
			..Entry::default()
		}
	}

	fn claim(catalog: &Catalog, line: &str) -> Option<String> {
		let run = Invocation { line, typed: line, cwd: None };
		Command::parse(&run).and_then(|cmd| catalog.claim(&cmd))
	}

	#[test]
	fn claim_order() {
		let catalog = Catalog {
			plugins: vec![
				entry("zeta", Status::Ready, &[("all", &["kubectl *"])]),
				entry("beta", Status::Ready, &[
					("get", &["kubectl get *", "k get *"]),
					("any", &["kubectl *"]),
				]),
				entry("alpha", Status::Disabled, &[("get", &["kubectl get *"])]),
				entry("aardvark", Status::Failed("boom".into()), &[("x", &["kubectl *"])]),
			],
			..Catalog::default()
		};
		assert_eq!(claim(&catalog, "kubectl get pods").as_deref(), Some("beta.get"));
		assert_eq!(claim(&catalog, "FOO=1 k get pods -A").as_deref(), Some("beta.get"));
		assert_eq!(claim(&catalog, "kubectl logs x").as_deref(), Some("beta.any"));
		assert_eq!(claim(&catalog, "kubectl get pods | grep x"), None);
		assert_eq!(claim(&catalog, "Kubectl get pods"), None);
		assert_eq!(claim(&catalog, "ls"), None);
	}

	#[test]
	fn blocks_and_openers() {
		let mut ready = entry("k8s", Status::Ready, &[]);
		ready.blocks = vec![BlockType {
			id: "pods".into(),
			title: "Pods".into(),
			icon: "boxes".into(),
			files: vec!["*.yaml".into()],
			palette: true,
			..BlockType::default()
		}];
		let mut off = ready.clone();
		off.id = "off".into();
		off.status = Status::Disabled;
		let catalog = Catalog { plugins: vec![ready, off], ..Catalog::default() };
		assert_eq!(catalog.block("k8s.pods").map(|(e, b)| (&*e.id, &*b.id)), Some(("k8s", "pods")));
		assert!(catalog.block("off.pods").is_none());
		assert!(catalog.block("k8s.nope").is_none());
		assert!(catalog.block("k8s").is_none());
		let openers = catalog.openers("Deploy.YAML");
		assert_eq!(openers.len(), 1);
		assert_eq!(openers[0].0.id, "k8s");
		assert!(catalog.openers("deploy.json").is_empty());
	}

	#[test]
	fn json_round_trip() {
		let mut a = entry("a", Status::Ready, &[("l", &["a *"])]);
		a.css = ".x{}".into();
		a.blocks = vec![BlockType { id: "b".into(), title: "B".into(), ..BlockType::default() }];
		let catalog = Catalog {
			plugins:  vec![
				a,
				entry("b", Status::Disabled, &[]),
				entry("c", Status::Failed("bad".into()), &[]),
			],
			problems: vec![Problem { dir: "/p/x".into(), error: "no plugin.toml".into() }],
			jit:      true,
			canvas:   true,
		};
		let json = catalog.to_json();
		assert!(json.contains(r#""status":"ready""#), "{json}");
		assert!(json.contains(r#""status":"disabled""#), "{json}");
		assert!(json.contains(r#""status":{"failed":"bad"}"#), "{json}");
		assert_eq!(Catalog::from_json(&json), Ok(catalog));
		assert!(Catalog::from_json("{").is_err());
		let old = r#"{"plugins":[],"problems":[],"jit":false}"#;
		assert!(!Catalog::from_json(old).unwrap().canvas);
	}

	fn bundle(name: &str, source: &str) -> UiBundle {
		UiBundle { name: name.into(), source: source.into(), ..UiBundle::default() }.sealed()
	}

	#[test]
	fn per_entry_identity_covers_scope_styles_and_name() {
		let main = bundle("main", "return {}");
		assert_eq!(bundle("", "return {}").hash, UiBundle::content_hash("return {}"));
		assert_ne!(main.hash, bundle("side", "return {}").hash, "the name is part of the identity");
		let widened = UiBundle { capabilities: vec!["git".into()], ..main.clone() }.sealed();
		assert_ne!(main.hash, widened.hash, "a widened scope is a new bundle");
		let styled = UiBundle { styles: "p{}".into(), ..main.clone() }.sealed();
		assert_ne!(main.hash, styled.hash);
		let pictured =
			UiBundle { images: [("logo".into(), "iVBORw0KGgo=".into())].into(), ..main.clone() }
				.sealed();
		assert_ne!(main.hash, pictured.hash, "images are part of what the entry shows");

		let mut a = entry("a", Status::Ready, &[]);
		a.ui = vec![main.clone(), bundle("side", "return {mount=function()end}")];
		a.blocks = vec![BlockType { id: "x".into(), ..BlockType::default() }, BlockType {
			id: "y".into(),
			ui: Some("side".into()),
			..BlockType::default()
		}];
		let catalog = Catalog { plugins: vec![a], ..Catalog::default() };
		let back = Catalog::from_json(&catalog.to_json()).unwrap();
		let (e, x) = back.block("a.x").unwrap();
		assert_eq!(e.block_ui(x).map(|b| &*b.name), Some("main"));
		let (e, y) = back.block("a.y").unwrap();
		assert_eq!(e.block_ui(y).map(|b| &*b.name), Some("side"));
		let mut mixed = catalog.clone();
		mixed.plugins[0].ui.remove(0);
		let back = Catalog::from_json(&mixed.to_json()).unwrap();
		let (e, x) = back.block("a.x").expect("a view block beside a UI entry");
		assert_eq!(e.block_ui(x), None);
		let (e, y) = back.block("a.y").unwrap();
		assert_eq!(e.block_ui(y).map(|b| &*b.name), Some("side"));

		let mut forged = catalog.clone();
		forged.plugins[0].ui[1]
			.capabilities
			.push("files.write".into());
		let failed = |c: &Catalog| {
			let back = Catalog::from_json(&c.to_json()).unwrap();
			assert!(back.plugins[0].ui.is_empty(), "a failed plugin carries no UI to run");
			matches!(back.plugins[0].status, Status::Failed(_))
		};
		assert!(failed(&forged), "a scope the hash doesn't cover");
		let mut twins = catalog.clone();
		twins.plugins[0].ui[1] = bundle("main", "return {mount=function()end}");
		assert!(failed(&twins));

		// Across the protocol change neither side drops the UI silently.
		let older = catalog.before_named_ui();
		assert_eq!(older.plugins[0].status, Status::Failed(NEWER_HOST_UI.into()));
		assert!(!older.to_json().contains("ui_entries"));
		let legacy = r#"{"plugins":[{"id":"a","name":"A","version":"1","description":"","icon":"puzzle","css":"",
			"ui":{"hash":"x","source":"return {}"},"blocks":[],"lenses":[],"host":true,"window":false,"status":"ready"}],
			"problems":[],"jit":false}"#;
		let heard = Catalog::from_json(legacy).unwrap();
		assert_eq!(heard.plugins[0].status, Status::Failed(OLDER_HOST_UI.into()));
	}

	#[test]
	fn an_oversized_entry_fails_only_its_plugin() {
		let limit = crate::replica::SOURCE_LIMIT;
		let mut big = entry("big", Status::Ready, &[]);
		big.ui = vec![
			UiBundle {
				name: MAIN_UI.into(),
				source: "return {}".into(),
				modules: [("m".into(), "-".repeat(limit))].into(),
				..UiBundle::default()
			}
			.sealed(),
		];
		let mut ok = entry("ok", Status::Ready, &[]);
		ok.ui = vec![bundle(MAIN_UI, "return {}")];
		ok.blocks = vec![BlockType { id: "b".into(), ..BlockType::default() }];
		let catalog = Catalog { plugins: vec![big, ok], ..Catalog::default() };

		let back = Catalog::from_json(&catalog.to_json()).expect("one bad plugin keeps the catalog");
		assert!(
			matches!(&back.plugins[0].status, Status::Failed(why) if why.contains(&limit.to_string()))
		);
		assert!(back.plugins[0].ui.is_empty());
		assert_eq!(back.plugins[1].status, Status::Ready);
		let (e, b) = back.block("ok.b").expect("the other plugin's block type");
		assert!(e.block_ui(b).is_some());
	}

	#[test]
	fn an_older_window_hears_a_large_entry_failed_and_the_rest_whole() {
		let mut large = entry("large", Status::Ready, &[]);
		large.ui = vec![
			UiBundle {
				name: MAIN_UI.into(),
				source: "-".repeat(OLD_ENTRY_LIMIT - 8),
				styles: "p{color:red}".into(),
				..UiBundle::default()
			}
			.sealed(),
		];
		let mut small = entry("small", Status::Ready, &[]);
		small.ui = vec![bundle(MAIN_UI, "return {}")];
		let catalog = Catalog { plugins: vec![large, small], ..Catalog::default() };
		assert_eq!(Catalog::from_json(&catalog.to_json()).unwrap().plugins[0].status, Status::Ready);

		let old = catalog.before_large_ui();
		assert_eq!(
			old.plugins[0].status,
			Status::Failed(LARGER_HOST_UI.into()),
			"styles count there"
		);
		assert!(old.plugins[0].ui.is_empty());
		assert_eq!(old.plugins[1], catalog.plugins[1]);
	}

	#[test]
	fn a_host_s_oversize_icons_are_dropped_not_its_plugin() {
		let mut many = entry("many", Status::Ready, &[]);
		many.icons = (0..=ICON_COUNT)
			.map(|i| (format!("i{i}"), String::from("<svg viewBox='0 0 1 1'/>")))
			.collect();
		let catalog = Catalog { plugins: vec![many], ..Catalog::default() };
		let back = Catalog::from_json(&catalog.to_json()).unwrap();
		assert!(back.plugins[0].icons.is_empty());
		assert_eq!(back.plugins[0].status, Status::Ready);
	}

	#[test]
	fn entry_styles_do_not_count_against_the_source_limit() {
		let limit = crate::replica::SOURCE_LIMIT;
		let mut styled = entry("styled", Status::Ready, &[]);
		styled.ui = vec![
			UiBundle {
				name: MAIN_UI.into(),
				source: "-".repeat(limit - 4),
				styles: format!("p{{}}{}", " ".repeat(64)),
				..UiBundle::default()
			}
			.sealed(),
		];
		let catalog = Catalog { plugins: vec![styled], ..Catalog::default() };
		let back = Catalog::from_json(&catalog.to_json()).unwrap();
		assert_eq!(back.plugins[0].status, Status::Ready);
	}
}
