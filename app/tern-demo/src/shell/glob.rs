//! Patterns: `*`, `?`, `[…]` against names ([`wild`]) and files ([`files`]).

use std::{fs, path::Path};

use super::vfs::Vfs;

/// Whether `pattern` matches all of `text`; `\` before a character makes it
/// stand for itself.
pub(super) fn wild(pattern: &str, text: &str) -> bool {
	let (pattern, text): (Vec<char>, Vec<char>) =
		(pattern.chars().collect(), text.chars().collect());
	let (mut p, mut t) = (0, 0);
	// Where to go on after the last `*` when what follows it does not match.
	let mut star: Option<(usize, usize)> = None;
	while t < text.len() {
		if pattern.get(p) == Some(&'*') {
			star = Some((p + 1, t));
			p += 1;
			continue;
		}
		if let Some(used) = one(&pattern[p..], text[t]) {
			p += used;
			t += 1;
			continue;
		}
		let Some((after, from)) = star else {
			return false;
		};
		star = Some((after, from + 1));
		(p, t) = (after, from + 1);
	}
	pattern[p..].iter().all(|&c| c == '*')
}

/// Matches `c` with the start of `pattern`; the pattern's length used.
fn one(pattern: &[char], c: char) -> Option<usize> {
	match *pattern.first()? {
		'?' => Some(1),
		'\\' => (pattern.get(1) == Some(&c)).then_some(2),
		'[' => {
			let not = matches!(pattern.get(1), Some('!' | '^'));
			let start = 1 + usize::from(not);
			let Some(len) = pattern[start..].iter().skip(1).position(|&c| c == ']') else {
				return (c == '[').then_some(1);
			};
			let set = &pattern[start..=start + len];
			let mut found = false;
			let mut i = 0;
			while i < set.len() {
				if i + 2 < set.len() && set[i + 1] == '-' {
					found |= (set[i]..=set[i + 2]).contains(&c);
					i += 3;
				} else {
					found |= set[i] == c;
					i += 1;
				}
			}
			(found != not).then_some(start + len + 2)
		},
		p => (p == c).then_some(1),
	}
}

/// Whether `text` holds a pattern.
pub(super) fn is_pattern(text: &str) -> bool {
	text.contains(['*', '?'])
		|| text
			.find('[')
			.is_some_and(|open| text[open + 1..].contains(']'))
}

/// `text` as a pattern that matches only itself.
pub(super) fn literal(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	for c in text.chars() {
		if "*?[]\\".contains(c) {
			out.push('\\');
		}
		out.push(c);
	}
	out
}

/// A pattern that matches only itself as text.
fn plain(pattern: &str) -> String {
	let mut out = String::with_capacity(pattern.len());
	let mut chars = pattern.chars();
	while let Some(c) = chars.next() {
		out.extend(if c == '\\' { chars.next() } else { Some(c) });
	}
	out
}

/// The files `pattern` matches seen from `cwd`, sorted, named as the pattern
/// names them; `**` matches any depth of directories.
pub(super) fn files(vfs: &Vfs, cwd: &Path, pattern: &str) -> Vec<String> {
	let mut found = vec![if pattern.starts_with('/') {
		"/".to_owned()
	} else {
		String::new()
	}];
	let only_dirs = pattern.ends_with('/');
	let mut parts = pattern
		.split('/')
		.filter(|part| !part.is_empty())
		.peekable();
	while let Some(part) = parts.next() {
		let last = parts.peek().is_none();
		let mut next = Vec::new();
		for base in &found {
			if part == "**" && !last {
				next.push(base.clone());
				below(vfs, cwd, base, &mut next);
			} else if is_pattern(part) {
				let shown = part.starts_with('.');
				for (name, dir) in names(vfs, cwd, base) {
					if (shown || !name.starts_with('.'))
						&& (dir || (last && !only_dirs))
						&& wild(part, &name)
					{
						next.push(format!("{base}{name}{}", if last && !only_dirs { "" } else { "/" }));
					}
				}
			} else {
				let path = format!("{base}{}", plain(part));
				// Only what lies inside the home is ever looked at; the way
				// there (`/Users`) is taken on trust until the whole is.
				if !last {
					next.push(path + "/");
				} else if vfs
					.resolve_link(cwd, &path)
					.is_ok_and(|real| real.symlink_metadata().is_ok())
				{
					next.push(path);
				}
			}
		}
		found = next;
	}
	found.sort_unstable();
	found.dedup();
	found
}

/// The names in the directory `base`, and whether each is a directory.
fn names(vfs: &Vfs, cwd: &Path, base: &str) -> Vec<(String, bool)> {
	let dir = if base.is_empty() { "." } else { base };
	let Ok(entries) = vfs.resolve(cwd, dir).and_then(fs::read_dir) else {
		return Vec::new();
	};
	entries
		.flatten()
		.map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path().is_dir()))
		.collect()
}

/// Adds every directory below `base` to `found`, links not followed.
fn below(vfs: &Vfs, cwd: &Path, base: &str, found: &mut Vec<String>) {
	for (name, dir) in names(vfs, cwd, base) {
		let path = format!("{base}{name}");
		let linked = || {
			vfs.resolve_link(cwd, &path)
				.is_ok_and(|real| real.is_symlink())
		};
		if dir && !name.starts_with('.') && !linked() {
			let path = path + "/";
			found.push(path.clone());
			below(vfs, cwd, &path, found);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn patterns_match_as_a_shell_has_them() {
		for (pattern, text, matches) in [
			("*.rs", "main.rs", true),
			("*.rs", "main.rs.bak", false),
			("a*b*c", "a-b-b-c", true),
			("?[a-c]", "xb", true),
			("[!a-c]x", "bx", false),
			("[]x]", "]", true),
			("\\*", "x", false),
			("[", "[", true),
			("*", "", true),
		] {
			assert_eq!(wild(pattern, text), matches, "{pattern} {text}");
		}
	}
}
