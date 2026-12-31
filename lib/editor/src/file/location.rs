//! The location field and the paths, positions and links it reads.

use super::*;

/// Leaves the location field: the location shows as text again.
pub(super) fn close_location(ui: &mut UiDocument, root: NodeId) {
	FileHandle::from_root(root).with_view(ui, |ui, view| {
		ui.remove_class(view.head.bar, "loc-edit");
	});
}

/// The location field's keys: ⏎ opens the typed path in this block, or
/// goes to `:line[:col]`; Esc puts the path back. Either way the text takes
/// focus again.
pub(super) fn location_key(ui: &mut UiDocument, root: NodeId, ev: &mut Event) {
	let key = ev.key;
	let Some((bar, field)) =
		FileHandle::from_root(root).with_view(ui, |_, view| (view.head.bar, view.head.loc_in))
	else {
		return;
	};
	match key {
		Some(Key::Enter) => {
			ev.prevent();
			let text = ui.input_value(field).to_owned();
			ui.remove_class(bar, "loc-edit");
			FileHandle::from_root(root).with_view(ui, |ui, view| {
				view.focus(ui);
			});
			if let Some(target) = location_target(&text) {
				ui.emit(root, EditorAction::Open { target, mods: stencil_ui::Modifiers::default() });
			}
		},
		Some(Key::Escape) => {
			ev.prevent();
			ev.stop();
			ui.remove_class(bar, "loc-edit");
			FileHandle::from_root(root).with_view(ui, |ui, view| {
				view.focus(ui);
			});
		},
		_ => {},
	}
}

/// What the location field's text asks for: `:line[:col]` in this file,
/// else a path (with an optional `:line[:col]` suffix).
pub fn location_target(text: &str) -> Option<OpenTarget> {
	let text = text.trim();
	if text.is_empty() {
		return None;
	}
	let (path, line, col) = split_position(text);
	Some(OpenTarget::Path { path: path.to_owned(), line, col, fragment: None })
}

/// Splits `path[:line[:col]]` or `path:start-end` (a bare `:line[:col]` has an
/// empty path).
pub fn split_position(text: &str) -> (&str, Option<LineRange>, Option<u32>) {
	let mut parts = text.rsplitn(3, ':');
	let last = parts.next().unwrap_or_default();
	let mid = parts.next();
	let first = parts.next();
	match (first, mid, last.parse().ok()) {
		(Some(path), Some(line), Some(col)) if let Ok(line) = line.parse::<u32>() => {
			(path, Some(line.into()), Some(col))
		},
		(_, Some(_), _) if let Some(line) = LineRange::parse(last) => {
			let cut = text.len() - last.len() - 1;
			(&text[..cut], Some(line), None)
		},
		_ => (text, None, None),
	}
}

/// Whether `target` starts with a URL scheme.
///
/// A scheme (RFC 3986) is a letter, then letters, digits, `+`, `-` or `.`,
/// then `:`. A single letter is a
/// Windows drive (`C:\x`, `C:/x`), so a path; so is a file name with an
/// extension and only a position after the colon (`notes.md:3`,
/// `a.rs:10:5`, `a.rs:10-20`, see [`split_position`]): it reads like a
/// scheme, but no URL is a dotted scheme followed by nothing but numbers.
pub fn has_scheme(target: &str) -> bool {
	target.split_once(':').is_some_and(|(scheme, _)| {
		scheme.len() > 1
			&& scheme.starts_with(|c: char| c.is_ascii_alphabetic())
			&& scheme
				.chars()
				.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
			&& !(scheme.contains('.') && file_position(target, scheme))
	})
}

/// Whether `target` is the file name `name` then only a `:line[:col]` or
/// `:start-end` position (and maybe a `#fragment`).
fn file_position(target: &str, name: &str) -> bool {
	let target = target.split_once('#').map_or(target, |(t, _)| t);
	let (path, line, _) = split_position(target);
	line.is_some() && path == name
}

/// The path, lines and column a link `href` without a scheme names: the path
/// is `%XX`-decoded, its `:line[:col]` or `:start-end` suffix or else the
/// fragment ([`fragment_position`]) gives the position.
pub fn path_link(href: &str) -> (String, Option<LineRange>, Option<u32>) {
	let (path, fragment) = href
		.split_once('#')
		.map_or((href, None), |(p, f)| (p, Some(f)));
	let decoded = stencil_encoding::percent::decode_str(path).unwrap_or(Cow::Borrowed(path));
	let (path, line, col) = split_position(&decoded);
	if line.is_some() {
		return (path.to_owned(), line, col);
	}
	let (line, col) = fragment.map_or_default(fragment_position);
	(decoded.into_owned(), line, col)
}

/// The lines and column a URL fragment names: `L12`, `L12C4`, `12`, `L12:4`,
/// or a range `L10-L20`, `L10-20` or `10-20`.
///
/// A range is of whole lines: columns written in it (`L10C5-L20C7`) are left
/// out. Any other fragment names none, a heading that starts with a number
/// (`3-setup`) among them.
pub fn fragment_position(fragment: &str) -> (Option<LineRange>, Option<u32>) {
	let f = fragment.trim_start_matches(['L', 'l']);
	let (start, end) = f
		.split_once('-')
		.map_or((f, None), |(start, end)| (start, Some(end)));
	let (line, col) = start
		.split_once(['C', 'c', ':'])
		.map_or((start, None), |(l, c)| (l, Some(c)));
	let Ok(first) = line.parse::<u32>() else {
		return (None, None);
	};
	let Some(end) = end else {
		return (Some(first.into()), col.and_then(|c| c.parse().ok()));
	};
	let end = end.trim_start_matches(['L', 'l']);
	let digits = end.find(|c: char| !c.is_ascii_digit()).unwrap_or(end.len());
	if f.len() == fragment.len() && digits < end.len() {
		return (None, None);
	}
	// From a line on (`L50-`), it is that line.
	let last = end[..digits].parse().unwrap_or(first);
	(Some(LineRange::new(first, last)), None)
}

/// A `file://` URL's path as a local path: on Windows `/C:/x` (or `/C:\x`)
/// names the drive's `C:/x`.
pub fn drive_path(path: &str) -> &str {
	let bytes = path.as_bytes();
	if bytes.len() >= 3
		&& bytes[0] == b'/'
		&& bytes[1].is_ascii_alphabetic()
		&& bytes[2] == b':'
		&& bytes.get(3).is_none_or(|&b| b == b'/' || b == b'\\')
	{
		&path[1..]
	} else {
		path
	}
}
