//! Plugin style sheets' `url()`s, resolved against the plugin's directory
//! before the sheet parses, and confined to it.

use std::{borrow::Cow, cell::LazyCell, collections::HashSet, path::Path};

use crate::session::hosts::HostId;

/// The selector key shared by a widget and the sheet from its renderer.
pub(crate) fn widget_source(host: HostId, plugin: &str, revision: u64) -> String {
	format!("{host}/{plugin}/{revision:x}")
}

/// The scoped sheet for one package instance, if it has widget styles.
pub(crate) fn widget_styles(
	css: &str,
	plugin: &str,
	host: HostId,
	dir: Option<&Path>,
) -> Option<String> {
	let revision = tern_plugins::widget::style_revision(css)?;
	let source = widget_source(host, plugin, revision);
	Some(tern_plugins::widget::scoped_styles(&resolve_urls(css, plugin, dir), &source))
}

/// What an unresolvable `url()` becomes: CSS's invalid URL, which loads
/// nothing ([`resolve_urls`] logs the reason).
const INVALID: &str = "about:invalid";

/// Whether `url` stays as written: a `data:` URL or a `#fragment`, which name
/// no file.
fn stays(url: &str) -> bool {
	url.starts_with('#') || stencil_encoding::data_url::strip_scheme(url).is_some()
}

/// `css` with every `url()` that [`resolve_urls`] would look up loading
/// nothing. Borrowed when there is none, so the sheet installs as it is; asks
/// nothing of the disk.
pub fn without_files(css: &str) -> Cow<'_, str> {
	stencil_ui::css::rewrite_urls(css, &mut |url| {
		(!stays(url.trim())).then(|| String::from(INVALID))
	})
}

/// Plugin `plugin`'s sheet `css` with every `url()` naming a file resolved
/// to that file's absolute path inside `dir`, the plugin's directory
/// (`None`: the sheet came from another host, whose files are not on this
/// machine). `data:` URLs and `#fragment` references stay as written.
/// Absolute paths, other schemes, `..` and links out of `dir` are refused, as
/// are missing files: each becomes [`INVALID`], with one warning per URL.
///
/// With a `dir` it waits for the disk, so never call it on the UI thread then.
pub fn resolve_urls<'a>(css: &'a str, plugin: &str, dir: Option<&Path>) -> Cow<'a, str> {
	// Looked up for a sheet that names a file only.
	let root = LazyCell::new(|| dir.and_then(|d| dunce::canonicalize(d).ok()));
	let mut warned = HashSet::new();
	let mut refuse = |url: &str, why: &str| {
		if warned.insert(url.to_owned()) {
			tracing::warn!(plugin, url, "plugin style sheet url() {why}; it loads nothing");
		}
		Some(String::from(INVALID))
	};
	stencil_ui::css::rewrite_urls(css, &mut |url| {
		let url = url.trim();
		if stays(url) {
			return None;
		}
		let Some(root) = &*root else {
			return refuse(url, "names a file of a plugin on another host (only data: URLs load)");
		};
		let Some(rel) = relative(url) else {
			return refuse(url, "must be a path relative to the plugin's directory");
		};
		match dunce::canonicalize(root.join(rel)) {
			Ok(path) if path.starts_with(root) && path.is_file() => {
				Some(path.to_string_lossy().into_owned())
			},
			Ok(_) => refuse(url, "leaves the plugin's directory or is not a file"),
			Err(_) => refuse(url, "names no file in the plugin's directory"),
		}
	})
}

/// `url` as a path relative to a plugin's directory (its query and fragment
/// dropped), or `None` when it is absolute, has a scheme or a `..`.
fn relative(url: &str) -> Option<std::path::PathBuf> {
	let path = url.split(['?', '#']).next().unwrap_or_default();
	let scheme = path
		.split_once(':')
		.is_some_and(|(s, _)| !s.contains(['/', '\\']));
	if path.is_empty() || scheme || path.starts_with(['/', '\\']) {
		return None;
	}
	let mut rel = std::path::PathBuf::new();
	for part in path.split(['/', '\\']) {
		match part {
			"" | "." => {},
			".." => return None,
			part => rel.push(part),
		}
	}
	(!rel.is_empty()).then_some(rel)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn urls_resolve_inside_the_plugin_and_nowhere_else() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = tmp.path().join("pack");
		std::fs::create_dir_all(dir.join("icons")).unwrap();
		std::fs::write(dir.join("icons/ts.svg"), "<svg/>").unwrap();
		std::fs::write(tmp.path().join("secret.svg"), "<svg/>").unwrap();
		#[cfg(unix)]
		std::os::unix::fs::symlink(tmp.path().join("secret.svg"), dir.join("out.svg")).unwrap();
		let icon = dunce::canonicalize(dir.join("icons/ts.svg")).unwrap();
		let css = ".a{background-image:url(icons/ts.svg)}.b{background:url('./icons/ts.svg#x')}\
		           .c{background:url(../secret.svg)}.d{background:url(/etc/x.svg)}\
		           .e{background:url(https://x/y.svg)}.f{background:url(icons/none.svg)}\
		           .g{filter:url(#f)}.h{background:url(data:image/svg+xml,<svg/>)}\
		           .i{background:url(out.svg)}";
		let out = resolve_urls(css, "pack", Some(&dir));
		let quoted = format!("url(\"{}\")", icon.to_string_lossy().replace('\\', "\\\\"));
		assert_eq!(out.matches(&quoted).count(), 2, "{out}");
		// `..`, absolute, https:, missing, and a link out of the plugin.
		assert_eq!(out.matches("url(\"about:invalid\")").count(), 5, "{out}");
		assert!(out.contains(".g{filter:url(#f)}") && out.contains("url(data:image/svg+xml,<svg/>)"));
		let remote = resolve_urls(css, "pack", None);
		assert_eq!(remote.matches("about:invalid").count(), 7, "{remote}");
	}
}
