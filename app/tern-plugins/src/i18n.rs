// Only the helpers used by this crate need to be live.
#[allow(dead_code, reason = "catalog macro defines every lookup helper")]
mod messages {
	stencil_i18n::catalog! {
		domain: "stencil-plugins",
		files: ["locales/messages.toml"],
	}
}

pub use messages::{init, t, tf};

/// Reading and merging plugin-owned translation catalogs.
pub mod disk {
	use std::{
		collections::BTreeMap,
		fs,
		path::{Component, Path},
	};

	use stencil_i18n::{Bundle, CatalogEntries, Locale, parse_json_entries, parse_toml_entries, tr};

	use crate::api::fs::read_bounded_checked;

	const MAX_FILES: usize = 64;
	const MAX_FILE_BYTES: usize = 512 << 10;
	/// Conventional translation directory inside a plugin.
	pub const DEFAULT_DIR: &str = "locales";

	/// The configured directory or the conventional directory if it exists.
	#[must_use]
	pub fn discover<'a>(root: &Path, configured: Option<&'a Path>) -> Option<&'a Path> {
		configured.or_else(|| {
			root
				.join(DEFAULT_DIR)
				.is_dir()
				.then(|| Path::new(DEFAULT_DIR))
		})
	}

	/// Plugin `id`'s catalogs in its package `root` ([`discover`], [`load`]);
	/// none when they do not load, which is logged.
	pub fn catalogs(
		id: &str,
		root: &Path,
		configured: Option<&Path>,
	) -> BTreeMap<Locale, CatalogEntries> {
		let Some(rel) = discover(root, configured) else {
			return BTreeMap::new();
		};
		load(root, rel).unwrap_or_else(|error| {
			tracing::warn!(plugin = id, %error, "cannot load plugin locales");
			BTreeMap::new()
		})
	}

	/// Parses bounded catalogs from a relative directory inside `root`.
	///
	/// # Errors
	/// An escaping path, invalid or unreadable catalog, or a size limit
	/// violation.
	pub fn load(root: &Path, rel: &Path) -> Result<BTreeMap<Locale, CatalogEntries>, String> {
		if rel.as_os_str().is_empty()
			|| rel
				.components()
				.any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
		{
			return Err(tr!("i18n.relative_dir", path = rel.to_string_lossy()));
		}
		let confined = |path: &Path| tr!("i18n.outside_package", path = path.to_string_lossy());
		let root = root
			.canonicalize()
			.map_err(|error| file_error(root, error))?;
		let dir = root.join(rel);
		let dir = dir
			.canonicalize()
			.map_err(|error| file_error(&dir, error))?;
		if !dir.starts_with(&root) {
			return Err(confined(rel));
		}
		let mut files = Vec::new();
		for entry in fs::read_dir(&dir).map_err(|error| file_error(&dir, error))? {
			let entry = entry.map_err(|error| file_error(&dir, error))?;
			let path = entry.path();
			let parse: fn(&str) -> Result<CatalogEntries, _> =
				match path.extension().and_then(|ext| ext.to_str()) {
					Some("toml") => parse_toml_entries,
					Some("json") => parse_json_entries,
					_ => continue,
				};
			let Some(locale) = path
				.file_stem()
				.and_then(|name| name.to_str())
				.and_then(|tag| Locale::parse(tag).ok())
			else {
				continue;
			};
			let kind = entry
				.file_type()
				.map_err(|error| file_error(&path, error))?;
			if !kind.is_file() && !kind.is_symlink() {
				continue;
			}
			if files.len() == MAX_FILES {
				return Err(tr!("i18n.too_many_files").into_owned());
			}
			files.push((path, locale, parse));
		}
		files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
		let mut locales = BTreeMap::<Locale, CatalogEntries>::new();
		for (path, locale, parse) in files {
			let target = path
				.canonicalize()
				.map_err(|error| file_error(&path, error))?;
			if !target.starts_with(&root) {
				return Err(confined(&path));
			}
			let before = fs::symlink_metadata(&target).map_err(|error| file_error(&path, error))?;
			let bytes = read_bounded_checked(&target, MAX_FILE_BYTES, &before)
				.map_err(|error| file_error(&path, error))?;
			let text = std::str::from_utf8(&bytes).map_err(|error| file_error(&path, error))?;
			let parsed = parse(text).map_err(|error| file_error(&path, error))?;
			let catalog = locales.entry(locale).or_default();
			for (key, value) in parsed.messages {
				catalog.plurals.remove(&key);
				catalog.messages.insert(key, value);
			}
			for (key, forms) in parsed.plurals {
				catalog.messages.remove(&key);
				catalog.plurals.insert(key, forms);
			}
		}
		Ok(locales)
	}

	/// Merges flattened messages, returning the number inserted or replaced.
	pub fn merge(bundle: &mut Bundle, locale: &Locale, entries: CatalogEntries) -> usize {
		let count = entries.messages.len() + entries.plurals.len();
		bundle.insert_map(locale, entries.messages);
		for (key, forms) in entries.plurals {
			bundle.insert_plural(locale, key, forms);
		}
		count
	}

	fn file_error(path: &Path, error: impl std::fmt::Display) -> String {
		tr!("i18n.catalog_error", path = path.to_string_lossy(), error = error.to_string())
	}
}

#[cfg(test)]
mod tests {
	use super::messages::CATALOG;

	#[test]
	fn english_catalog_is_valid() {
		assert!(CATALOG.validate().is_ok());
	}
}
