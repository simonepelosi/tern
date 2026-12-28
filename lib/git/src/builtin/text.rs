//! Lines: what changed between two files, the hunks a diff groups the
//! changes in, and merging three versions of one.

use std::{borrow::Cow, ops::Range};

use gix::{
	bstr::{BStr, BString, ByteSlice as _},
	diff::blob::{Algorithm, Diff, InternedInput},
	merge::blob::{
		Resolution,
		builtin_driver::text::{Conflict, ConflictStyle, Labels, Options},
	},
};

/// How far into a file a NUL makes it binary.
const BINARY_PROBE: usize = 8000;

/// Which blanks a comparison leaves out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Space {
	/// None.
	#[default]
	Exact,
	/// All of them (`-w`).
	All,
	/// How many there are (`-b`).
	Amount,
	/// Those at line ends (`--ignore-space-at-eol`).
	End,
}

impl Space {
	/// `line` as it is compared.
	fn key(self, line: &[u8]) -> Cow<'_, [u8]> {
		match self {
			Self::Exact => Cow::Borrowed(line),
			Self::End => Cow::Borrowed(line.trim_end()),
			Self::All => Cow::Owned(
				line
					.iter()
					.copied()
					.filter(|b| !b.is_ascii_whitespace())
					.collect(),
			),
			Self::Amount => {
				let mut key = Vec::with_capacity(line.len());
				for &b in line.trim_end() {
					if !b.is_ascii_whitespace() {
						key.push(b);
					} else if key.last() != Some(&b' ') {
						key.push(b' ');
					}
				}
				Cow::Owned(key)
			},
		}
	}
}

/// The lines replaced in the old file and those that replace them.
pub type Change = (Range<usize>, Range<usize>);

/// `text` in lines, newlines kept.
pub fn lines(text: &[u8]) -> Vec<&[u8]> {
	text.lines_with_terminator().collect()
}

/// Whether git calls `data` binary.
pub fn is_binary(data: &[u8]) -> bool {
	data[..data.len().min(BINARY_PROBE)].contains(&0)
}

/// What changed between two files' lines, placed as git places it.
pub fn changes(old: &[&[u8]], new: &[&[u8]], space: Space, how: Algorithm) -> Vec<Change> {
	let mut input: InternedInput<Cow<'_, [u8]>> = InternedInput::default();
	input.reserve(old.len() as u32, new.len() as u32);
	input.update_before(old.iter().map(|line| space.key(line)));
	input.update_after(new.iter().map(|line| space.key(line)));
	let mut diff = Diff::compute(how, &input);
	diff.postprocess_lines(&input);
	diff
		.hunks()
		.map(|hunk| {
			let range = |range: Range<u32>| range.start as usize..range.end as usize;
			(range(hunk.before), range(hunk.after))
		})
		.collect()
}

/// Changes near enough to be shown together, and the lines shown with them.
#[derive(Clone, Debug)]
pub struct Hunk {
	/// Which of the changes.
	pub changes: Range<usize>,
	pub old:     Range<usize>,
	pub new:     Range<usize>,
}

/// `changes` as hunks with `context` lines around them, joined across gaps
/// of `gap` further lines.
pub fn hunks(changes: &[Change], old_len: usize, context: usize, gap: usize) -> Vec<Hunk> {
	let mut hunks = Vec::new();
	let mut at = 0;
	while at < changes.len() {
		let mut end = at + 1;
		while end < changes.len()
			&& changes[end].0.start - changes[end - 1].0.end <= 2 * context + gap
		{
			end += 1;
		}
		let (first, last) = (&changes[at], &changes[end - 1]);
		let before = context.min(first.0.start);
		let after = context.min(old_len - last.0.end);
		hunks.push(Hunk {
			changes: at..end,
			old:     first.0.start - before..last.0.end + after,
			new:     first.1.start - before..last.1.end + after,
		});
		at = end;
	}
	hunks
}

/// The line a hunk starting at old line `start` stands under: the nearest
/// above it that begins a function, as git guesses.
pub fn function<'a>(old: &[&'a [u8]], start: usize) -> Option<&'a [u8]> {
	old[..start.min(old.len())].iter().rev().find_map(|&line| {
		let first = *line.first()?;
		(first.is_ascii_alphabetic() || first == b'_' || first == b'$')
			.then(|| line[..line.len().min(80)].trim_end())
	})
}

/// What the sides of a conflict are called in its markers.
#[derive(Clone, Copy, Debug)]
pub struct Names<'a> {
	pub base:   &'a str,
	pub ours:   &'a str,
	pub theirs: &'a str,
}

/// How a conflict that would be left is settled instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Favor {
	/// Not at all: markers.
	#[default]
	None,
	Ours,
	Theirs,
}

/// `ours` and `theirs`, both changed from `base`, as one; whether conflicts
/// were left in markers.
pub fn merge(
	base: &[u8],
	ours: &[u8],
	theirs: &[u8],
	names: Names<'_>,
	style: ConflictStyle,
	favor: Favor,
	marker: u8,
) -> (Vec<u8>, bool) {
	let mut merged = Vec::new();
	let mut input = InternedInput::default();
	let conflict = match favor {
		Favor::Ours => Conflict::ResolveWithOurs,
		Favor::Theirs => Conflict::ResolveWithTheirs,
		Favor::None => Conflict::Keep {
			style,
			marker_size: std::num::NonZeroU8::new(marker).unwrap_or(std::num::NonZeroU8::MIN),
		},
	};
	let label = |name: &'_ str| -> Option<BString> { (!name.is_empty()).then(|| name.into()) };
	let (base_name, ours_name, theirs_name) =
		(label(names.base), label(names.ours), label(names.theirs));
	let how = gix::merge::blob::builtin_driver::text(
		&mut merged,
		&mut input,
		Labels {
			ancestor: base_name.as_ref().map(|name| BStr::new(name)),
			current:  ours_name.as_ref().map(|name| BStr::new(name)),
			other:    theirs_name.as_ref().map(|name| BStr::new(name)),
		},
		ours,
		base,
		theirs,
		Options { diff_algorithm: Algorithm::Myers, conflict },
	);
	(merged, how == Resolution::Conflict)
}
