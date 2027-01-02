//! What Tern remembers on its own rather than what the user chose: pane
//! and column widths, the parked pile's place, last-used folders and view
//! toggles. It lives in `state.json` in the platform's
//! state directory ([`crate::daemon::state_dir`]: `$XDG_STATE_HOME/tern`,
//! `~/Library/Application Support/Tern`, `%LOCALAPPDATA%\Tern`) under the
//! same keys `settings.json` used, so `settings.json` changes only when a
//! preference does and can live in a dotfiles repository.
//!
//! Loading moves these keys out of an older `settings.json` (state first,
//! so an interrupted move loses nothing), and only the keys listed here are
//! read back from `state.json`: it can't override a preference.

use std::{
	borrow::Cow,
	collections::BTreeMap,
	fs, io,
	path::{Path, PathBuf},
};

use serde_json::{Map, Value};

use super::{FILE, Settings};

type Object = Map<String, Value>;

/// The state file's name.
const STATE: &str = "state.json";

/// Top-level settings that are state.
const ROOT: &[&str] = &[
	"tabs_width",
	"tab_statuses_folded",
	"widgets_hidden",
	"prefs_width",
	"inspector_width",
	"park_pile",
	"park_pile_size",
	"quick_summon_width",
	"quick_summon_height",
];

/// Fields of settings sections that are state.
const SECTIONS: &[(&str, &[&str])] = &[
	("file_tree", &["open", "width", "sort", "descending"]),
	("files", &["git_changes_toggle_off"]),
	("git", &[
		"sidebar_folded",
		"graph_columns_order",
		"refs_collapsed_folders",
		"refs_hidden_sections",
		"refs_shown_sections",
		"refs_hide_empty_sections",
		"ref_column_width",
		"graph_column_width",
		"message_column_width",
		"author_column_width",
		"changes_column_width",
		"date_column_width",
		"sha_column_width",
		"inspector_width",
		"diff_wrap",
		"diff_full_context",
		"diff_syntax_highlight",
		"phone_diff_wrap",
		"phone_diff_split",
		"diff_image_split",
		"diff_markdown_rendered",
		"diff_blame",
		"diff_whitespace",
	]),
	("sqlite", &[
		"last_dir",
		"recent",
		"editor_split",
		"results_split",
		"plot_line_type",
		"plot_point_shape",
		"dialogs",
	]),
];

/// `state.json` for the settings in `dir`: in the state directory for the
/// user's own settings, beside them for any other folder (tests, a
/// `$TERN_CONFIG_DIR` profile, where [`crate::daemon::state_dir`] is that
/// folder too).
fn path(dir: &Path) -> PathBuf {
	let state = (super::config_dir().as_deref() == Some(dir))
		.then(crate::daemon::state_dir)
		.flatten();
	state.as_deref().unwrap_or(dir).join(STATE)
}

/// Takes the state's entries out of `values`, dropping sections the move
/// empties; key order of what stays is kept.
fn take(values: &mut Object) -> Object {
	fn fields(values: &mut Object, names: &[&str]) -> Object {
		names
			.iter()
			.filter_map(|&k| values.shift_remove_entry(k))
			.collect()
	}
	let mut state = fields(values, ROOT);
	for &(section, names) in SECTIONS {
		let Some(Value::Object(group)) = values.get_mut(section) else {
			continue;
		};
		let local = fields(group, names);
		if local.is_empty() {
			continue;
		}
		if group.is_empty() {
			values.shift_remove(section);
		}
		state.insert(section.to_owned(), Value::Object(local));
	}
	state
}

/// Puts `state`'s entries into `values`, field by field into sections.
fn overlay(values: &mut Object, state: Object) {
	for (key, value) in state {
		let section = SECTIONS.iter().any(|&(s, _)| s == key);
		match (values.get_mut(&key), value) {
			(Some(Value::Object(group)), Value::Object(fields)) if section => group.extend(fields),
			(_, value) => {
				values.insert(key, value);
			},
		}
	}
}

/// Lock a stable sibling, not the inode replaced by the atomic save. The
/// window writer, tray and daemon all hold it from read through rename.
fn lock(dir: &Path) -> io::Result<fs::File> {
	let file = path(dir).with_file_name("settings.lock");
	if let Some(parent) = file.parent() {
		fs::create_dir_all(parent)?;
	}
	let guard = fs::File::options()
		.create(true)
		.truncate(false)
		.write(true)
		.open(file)?;
	guard.lock()?;
	Ok(guard)
}

/// A new file may still be empty. Never replace a nonempty preference
/// file we cannot merge, for example while an editor is writing it.
fn read(path: &Path) -> io::Result<Object> {
	match fs::read(path) {
		Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Ok(Object::new()),
		Ok(bytes) => match serde_json::from_slice(&bytes) {
			Err(error) if path.ends_with(STATE) => {
				tracing::warn!(path = %path.display(), %error, "cannot parse; rewriting it");
				Ok(Object::new())
			},
			result => result.map_err(io::Error::other),
		},
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Object::new()),
		Err(e) => Err(e),
	}
}

/// Writes `values` to `path` atomically, through a symlink to the file it
/// names (a dotfiles manager's link stays a link).
fn replace(path: &Path, values: &Object) -> io::Result<()> {
	let bytes = serde_json::to_vec_pretty(values).map_err(io::Error::other)?;
	if let Some(dir) = path.parent() {
		fs::create_dir_all(dir)?;
	}
	crate::files::disk::save(path, [Cow::Owned(bytes)])?;
	Ok(())
}

/// Adds the saved state to `values` (the settings in `dir`), first moving
/// the state an older Tern kept in `settings.json` to `state.json`. When the
/// move fails, `values` still gets that state, so this run keeps it.
pub(super) fn restore(dir: &Path, values: &mut Object) -> io::Result<()> {
	let state_path = path(dir);
	let legacy = take(values);
	if legacy.is_empty() {
		overlay(values, take(&mut read(&state_path)?));
		return Ok(());
	}
	let moved = (|| -> io::Result<()> {
		// Another process may already have migrated the file. Re-read both
		// under the same lock as an ordinary save before replacing either.
		let _guard = lock(dir)?;
		let mut prefs = read(&dir.join(FILE))?;
		let mut state = read(&state_path)?;
		let newer = take(&mut prefs);
		if !newer.is_empty() {
			overlay(&mut state, newer);
			replace(&state_path, &state)?;
			replace(&dir.join(FILE), &prefs)?;
		}
		*values = prefs;
		overlay(values, take(&mut state));
		Ok(())
	})();
	if moved.is_err() {
		if let Ok(mut state) = read(&state_path) {
			overlay(values, take(&mut state));
		}
		overlay(values, legacy);
	}
	moved
}

/// A writer's last view, not necessarily what another process has since
/// put on disk. Only differences from this baseline are local edits.
pub struct Preferences(Value);

impl From<&Settings> for Preferences {
	fn from(settings: &Settings) -> Self {
		Self(settings.changes().expect("settings serialize"))
	}
}

/// A missing value resets one preference, not the section containing it.
pub(super) type Edits = BTreeMap<String, Option<Value>>;

impl Preferences {
	pub(super) fn update(&mut self, next: Value) -> Edits {
		let mut edits = Edits::new();
		changes(self.0.as_object().unwrap(), next.as_object().unwrap(), "", &mut edits);
		self.0 = next;
		edits
	}

	/// Takes on the relay switch the file now has ([`Settings::relay`]), so
	/// that it is no edit of this writer's; whether it is another than before.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	pub(crate) fn follow_relay(&mut self, on: bool) -> bool {
		let values = self.0.as_object_mut().unwrap();
		let was = !values.contains_key(RELAY);
		if on {
			values.remove(RELAY);
		} else {
			values.insert(RELAY.to_owned(), Value::Bool(false));
		}
		was != on
	}
}

/// The key of [`Settings::relay`], saved only while it is off.
pub(super) const RELAY: &str = "relay";

fn changes(before: &Object, after: &Object, prefix: &str, edits: &mut Edits) {
	let removed = before.keys().filter(|key| !after.contains_key(*key));
	for key in after.keys().chain(removed) {
		let (old, new) = (before.get(key), after.get(key));
		if old == new {
			continue;
		}
		let name = if prefix.is_empty() {
			key.clone()
		} else {
			format!("{prefix}.{key}")
		};
		// Maps, lists and enum values are single preferences. Only the
		// sections pruned by Settings::changes have independently set fields.
		if matches!(old.or(new), Some(Value::Object(_))) && super::schema::is_section(&name) {
			let empty = Object::new();
			changes(
				old.and_then(Value::as_object).unwrap_or(&empty),
				new.and_then(Value::as_object).unwrap_or(&empty),
				&name,
				edits,
			);
		} else if new.is_some() || !super::ANSWERED_ELSEWHERE.contains(&name.as_str()) {
			edits.insert(name, new.cloned());
		}
	}
}

fn apply(values: &mut Object, name: &str, value: Option<Value>) -> bool {
	if let Some((key, rest)) = name.split_once('.') {
		if value.is_some() && !values.get(key).is_some_and(Value::is_object) {
			values.insert(key.to_owned(), Value::Object(Object::new()));
		}
		let Some(Value::Object(section)) = values.get_mut(key) else {
			return false;
		};
		let changed = apply(section, rest, value);
		if changed && section.is_empty() {
			values.shift_remove(key);
		}
		changed
	} else if let Some(value) = value {
		if values.get(name) == Some(&value) {
			return false;
		}
		values.insert(name.to_owned(), value);
		true
	} else {
		values.shift_remove(name).is_some()
	}
}

/// Whether the preference `name` is state. A state field that is a section
/// itself (`sqlite.dialogs`) holds state alone.
fn local(name: &str) -> bool {
	match name.split_once('.') {
		None => ROOT.contains(&name),
		Some((section, field)) => {
			let field = field.split_once('.').map_or(field, |(head, _)| head);
			SECTIONS
				.iter()
				.any(|&(s, keys)| s == section && keys.contains(&field))
		},
	}
}

/// Merge into the latest files on the writer thread. In particular, a
/// layout-only change never reads or reformats a hand-edited settings.json.
pub(super) fn save(dir: &Path, edits: Edits) -> io::Result<()> {
	let _span = tracing::debug_span!("settings_save", path = %dir.display()).entered();
	let _guard = lock(dir)?;
	let (state, prefs): (Edits, Edits) = edits.into_iter().partition(|(name, _)| local(name));
	if !state.is_empty() {
		merge(&path(dir), state)?;
		if prefs.is_empty() {
			return Ok(());
		}
	}
	merge(&dir.join(FILE), prefs)?;
	// What follows the relay switch looks once it is on disk.
	crate::daemon::remote::settings_changed();
	Ok(())
}

fn merge(file: &Path, edits: Edits) -> io::Result<()> {
	let mut values = read(file)?;
	let mut changed = false;
	if file.ends_with(FILE) && super::RETIRED.iter().any(|key| values.contains_key(*key)) {
		// Migrate before applying resets, so a retired key cannot
		// resurrect the preference that was just reset.
		let settings = Settings::from_values(values.clone());
		let Value::Object(mut migrated) = settings.changes().map_err(io::Error::other)? else {
			unreachable!("settings serialize as an object")
		};
		super::keep_unread(&mut migrated, values, &[], &Settings::default());
		values = migrated;
		changed = true;
	}
	// A file that holds nothing but may not use the relay for that (it is
	// blank, or a link to nothing) must not allow it by being filled in.
	let held_off = values.is_empty()
		&& file.ends_with(FILE)
		&& !edits.contains_key(RELAY)
		&& !super::relay_in(file, &fs::read(file));
	for (name, value) in edits {
		changed |= apply(&mut values, &name, value);
	}
	if changed && held_off {
		values.insert(RELAY.to_owned(), Value::Bool(false));
	}
	if changed {
		replace(file, &values)?;
	}
	Ok(())
}
