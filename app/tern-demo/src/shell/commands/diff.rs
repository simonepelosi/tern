//! `diff`.

use std::path::Path;

use super::{Cx, USAGE, read_file, walk::entries};
use crate::shell::io::Done;

/// Lines around a change without `-U`.
const CONTEXT: u32 = 3;

/// How differences are shown.
struct Style {
	/// Lines around each change, for `-u`.
	around: Option<u32>,
	/// Only that files differ.
	brief:  bool,
	/// Directories below too.
	deep:   bool,
	/// In colors.
	color:  bool,
}

pub(super) fn diff(cx: &mut Cx<'_>) -> Done {
	let long = [("unified", 'u'), ("recursive", 'r'), ("brief", 'q'), ("color", 'c')];
	let Some(options) = cx.options("uqrNc", "U", &long)? else {
		return Ok(USAGE);
	};
	let [old, new] = options.rest.as_slice() else {
		return cx.misused("name two files");
	};
	let style = Style {
		around: match options.value('U').map(str::parse) {
			Some(Ok(lines)) => Some(lines),
			Some(Err(_)) => return cx.misused("-U takes a number"),
			None => options.has('u').then_some(CONTEXT),
		},
		brief:  options.has('q'),
		deep:   options.has('r'),
		color:  cx.io.is_screen(),
	};
	let mut paths = Vec::new();
	for name in [old, new] {
		match cx.path(name).and_then(|path| Ok((path.metadata()?, path))) {
			Ok((_, path)) => paths.push(path),
			Err(_) if name == "-" => paths.push(name.into()),
			Err(error) => {
				cx.trouble(name, &error)?;
				return Ok(USAGE);
			},
		}
	}
	let mut names = [old.clone(), new.clone()];
	if paths[0].is_dir() && paths[1].is_dir() {
		return dirs(cx, &style, [&paths[0], &paths[1]], &names);
	}
	// A file against a directory is against the file of that name in it.
	for (dir, file) in [(0, 1), (1, 0)] {
		if paths[dir].is_dir() {
			let leaf = paths[file].file_name().unwrap_or_default().to_owned();
			names[dir] = format!("{}/{}", names[dir].trim_end_matches('/'), leaf.to_string_lossy());
			paths[dir] = match cx.path(&names[dir]) {
				Ok(path) => path,
				Err(error) => return cx.trouble(&names[dir].clone(), &error),
			};
		}
	}
	files(cx, &style, [&paths[0], &paths[1]], &names)
}

/// Compares two directories.
fn dirs(cx: &mut Cx<'_>, style: &Style, paths: [&Path; 2], names: &[String; 2]) -> Done {
	let [old, new] = paths.map(entries);
	let mut leaves: Vec<&String> = old.iter().chain(&new).map(|(leaf, _)| leaf).collect();
	leaves.sort_unstable();
	leaves.dedup();
	let mut code = 0;
	for leaf in leaves {
		cx.io.look()?;
		let inner = [paths[0].join(leaf), paths[1].join(leaf)];
		if inner.iter().any(|path| path.is_symlink()) {
			continue;
		}
		let below = names
			.clone()
			.map(|name| format!("{}/{leaf}", name.trim_end_matches('/')));
		if let Some(only) = (0..2).find(|i| !inner[1 - i].exists()) {
			write!(cx.io, "Only in {}: {leaf}\n", names[only])?;
			code = 1;
		} else if inner.iter().all(|path| path.is_dir()) {
			if style.deep {
				code = code.max(dirs(cx, style, [&inner[0], &inner[1]], &below)?);
			} else {
				write!(cx.io, "Common subdirectories: {} and {}\n", below[0], below[1])?;
			}
		} else {
			code = code.max(files(cx, style, [&inner[0], &inner[1]], &below)?);
		}
	}
	Ok(code)
}

/// Compares two files.
fn files(cx: &mut Cx<'_>, style: &Style, paths: [&Path; 2], names: &[String; 2]) -> Done {
	let mut texts = Vec::new();
	for (path, name) in paths.into_iter().zip(names) {
		let bytes = if name == "-" {
			Ok(cx.io.read_all()?)
		} else {
			read_file(path)
		};
		match bytes {
			Ok(bytes) => texts.push(bytes),
			Err(error) => {
				cx.trouble(name, &error)?;
				return Ok(USAGE);
			},
		}
	}
	if texts[0] == texts[1] {
		return Ok(0);
	}
	let [old, new] = names;
	if style.brief {
		write!(cx.io, "Files {old} and {new} differ\n")?;
		return Ok(1);
	}
	let (Ok(before), Ok(after)) = (std::str::from_utf8(&texts[0]), std::str::from_utf8(&texts[1]))
	else {
		write!(cx.io, "Binary files {old} and {new} differ\n")?;
		return Ok(1);
	};
	if style.deep {
		let flag = if style.around.is_some() { "-ru" } else { "-r" };
		write!(cx.io, "diff {flag} {old} {new}\n")?;
	}
	if let Some(around) = style.around {
		line(cx, style, "1", &format!("--- {old}"))?;
		line(cx, style, "1", &format!("+++ {new}"))?;
		for hunk in stencil_diff::structured_patch_hunks(before, after, Some(around)) {
			let head = format!(
				"@@ -{},{} +{},{} @@",
				hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
			);
			line(cx, style, "36", &head)?;
			for text in &hunk.lines {
				line(cx, style, color(text), text)?;
			}
		}
		return Ok(1);
	}
	plain(cx, style, before, after)?;
	Ok(1)
}

/// The color of a line of a diff.
fn color(text: &str) -> &'static str {
	match text.as_bytes().first() {
		Some(b'+' | b'>') => "32",
		Some(b'-' | b'<') => "31",
		_ => "",
	}
}

/// Prints a line in `color`.
fn line(cx: &mut Cx<'_>, style: &Style, color: &str, text: &str) -> Done<()> {
	if style.color && !color.is_empty() {
		write!(cx.io, "\x1b[{color}m{text}\x1b[0m\n")
	} else {
		write!(cx.io, "{text}\n")
	}
}

/// The oldest way to show differences: `2,3c2`, then the lines.
fn plain(cx: &mut Cx<'_>, style: &Style, before: &str, after: &str) -> Done<()> {
	let (old, new) = (stencil_diff::line_tokens(before), stencil_diff::line_tokens(after));
	let (mut a, mut b) = (0, 0);
	let runs = stencil_diff::line_runs(before, after);
	let mut runs = runs.iter().peekable();
	while let Some(run) = runs.next() {
		let count = run.count as usize;
		if !run.added && !run.removed {
			a += count;
			b += count;
			continue;
		}
		let (mut gone, mut come) = if run.removed { (count, 0) } else { (0, count) };
		while let Some(next) = runs.next_if(|run| run.added || run.removed) {
			if next.removed {
				gone += next.count as usize
			} else {
				come += next.count as usize
			}
		}
		// A side without lines names the line before the change.
		let range = |at: usize, count: usize| match count {
			0 => at.to_string(),
			1 => (at + 1).to_string(),
			_ => format!("{},{}", at + 1, at + count),
		};
		let kind = match (gone, come) {
			(0, _) => 'a',
			(_, 0) => 'd',
			_ => 'c',
		};
		line(cx, style, "36", &format!("{}{kind}{}", range(a, gone), range(b, come)))?;
		for (lines, sign) in [(&old[a..a + gone], '<'), (&new[b..b + come], '>')] {
			if sign == '>' && kind == 'c' {
				cx.io.write(b"---\n")?;
			}
			for text in lines {
				let shown = format!("{sign} {}", text.trim_end_matches('\n'));
				line(cx, style, color(&shown), &shown)?;
				if !text.ends_with('\n') {
					cx.io.write(b"\\ No newline at end of file\n")?;
				}
			}
		}
		a += gone;
		b += come;
	}
	Ok(())
}
