//! A pull request's diff, file by file: `gh pr diff`'s text parsed and
//! aligned on the worker that fetched it ([`super::query::fetch`]), so the
//! Files changed tab only lays rows out.

use std::sync::Arc;

use stencil_diff::patch::FilePatch;
use stencil_git::{
	Encoding,
	model::{DiffDoc, DiffRequest, Scope, Whitespace},
};
use stencil_i18n::tr;

/// How a pull request changes a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Change {
	/// A new file.
	Added,
	/// Changed in place.
	#[default]
	Modified,
	/// Removed.
	Deleted,
	/// Moved (and maybe changed).
	Renamed,
	/// Copied from another file.
	Copied,
}

impl Change {
	/// The change from GitHub's `changeType`.
	pub fn of(change_type: &str) -> Self {
		match change_type {
			"ADDED" => Self::Added,
			"DELETED" => Self::Deleted,
			"RENAMED" => Self::Renamed,
			"COPIED" => Self::Copied,
			_ => Self::Modified,
		}
	}

	/// Its chip's letter.
	pub const fn letter(self) -> &'static str {
		match self {
			Self::Added => "A",
			Self::Modified => "M",
			Self::Deleted => "D",
			Self::Renamed => "R",
			Self::Copied => "C",
		}
	}

	/// Its chip's tone class.
	pub const fn tone(self) -> &'static str {
		match self {
			Self::Added => "add",
			Self::Modified => "mod",
			Self::Deleted => "del",
			Self::Renamed | Self::Copied => "ren",
		}
	}

	/// Its word, the chip's tooltip.
	pub fn word(self) -> String {
		match self {
			Self::Added => tr!("github_tabs.files.added"),
			Self::Modified => tr!("github_tabs.files.modified"),
			Self::Deleted => tr!("github_tabs.files.deleted"),
			Self::Renamed => tr!("github_tabs.files.renamed"),
			Self::Copied => tr!("github_tabs.files.copied"),
		}
		.into_owned()
	}
}

/// One file of a pull request's diff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileDiff {
	/// Its path (the new one when moved).
	pub path:   String,
	/// The path it was moved or copied from.
	pub from:   Option<String>,
	/// How it changes.
	pub change: Change,
	/// Its mode's change (`100644`, `100755`).
	pub modes:  Option<(String, String)>,
	/// Lines added.
	pub adds:   u32,
	/// Lines removed.
	pub dels:   u32,
	/// A binary file's (`Binary files … differ`): no lines to show.
	pub binary: bool,
	/// Its lines, aligned; `None` for a file without hunks.
	pub doc:    Option<Arc<DiffDoc>>,
	/// A hash of its hunks: whether a drawn diff changed.
	pub sum:    u64,
}

/// The files of unified diff `text` (`gh pr diff`), in its order.
pub fn parse(text: &[u8]) -> Vec<FileDiff> {
	stencil_diff::patch::parse_patch_bytes(text)
		.iter()
		.filter_map(file)
		.collect()
}

/// File section `patch`; `None` for one that names no file.
fn file(patch: &FilePatch<'_>) -> Option<FileDiff> {
	let decode = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
	let header = |prefix: &[u8]| {
		patch
			.header
			.iter()
			.find_map(|l| l.strip_prefix(prefix))
			.map(decode)
	};
	let path = patch.path.as_deref().map(decode)?;
	let from = patch.source().as_deref().map(decode);
	let change = if patch.creates() {
		Change::Added
	} else if patch.deletes() {
		Change::Deleted
	} else if patch.renames() {
		Change::Renamed
	} else if from.is_some() {
		Change::Copied
	} else {
		Change::Modified
	};
	let (adds, dels) = patch.counts();
	let doc = (!patch.hunks.is_empty()).then(|| {
		let (rows, hunks) = stencil_git::diff::align(&patch.hunks, Encoding::Utf8);
		let mode_change = stencil_git::diff::parse_mode_change(&patch.header);
		let submodule = stencil_git::diff::parse_submodule_diff(&patch.header, &rows);
		Arc::new(DiffDoc {
			request: DiffRequest {
				path:       path.clone(),
				old_path:   from.clone(),
				scope:      Scope::Compare { base: String::new(), tip: String::new() },
				whitespace: Whitespace::Exact,
			},
			old_label: String::new(),
			new_label: String::new(),
			rows,
			hunks,
			binary: false,
			adds,
			dels,
			patchable: false,
			assets: None,
			mode_change,
			submodule,
		})
	});
	Some(FileDiff {
		from,
		change,
		modes: header(b"old mode ").zip(header(b"new mode ")),
		adds,
		dels,
		binary: patch.binary,
		doc,
		sum: stencil_hash::hash(&patch.raw[patch.header_text.len().min(patch.raw.len())..]),
		path,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	const DIFF: &str = "\
diff --git a/Cargo.lock b/Cargo.lock
index ca853b9..89e4267 100644
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,2 +1,3 @@
 [[package]]
+name = \"x\"
-version = \"1\"
+version = \"2\"
diff --git a/img/badge.png b/img/badge.png
new file mode 100644
index 0000000..3f2a9c1
Binary files /dev/null and b/img/badge.png differ
diff --git a/src/glyphs.rs b/src/icons.rs
similarity index 91%
rename from src/glyphs.rs
rename to src/icons.rs
index 1c7a358..11e9006 100644
--- a/src/glyphs.rs
+++ b/src/icons.rs
@@ -2,1 +2,1 @@ fn a() {
--- old
+++ new
diff --git a/tools/check.sh b/tools/check.sh
old mode 100644
new mode 100755
diff --git a/lib/nerd.rs b/lib/nerd.rs
deleted file mode 100644
index 5b1e0c2..0000000
--- a/lib/nerd.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-a
-b
";

	#[test]
	fn a_diff_splits_into_its_files() {
		let parts = parse(DIFF.as_bytes());
		let shape: Vec<_> = parts
			.iter()
			.map(|p| (p.path.as_str(), p.from.as_deref(), p.change, p.binary, p.adds, p.dels))
			.collect();
		assert_eq!(shape, [
			("Cargo.lock", None, Change::Modified, false, 2, 1),
			("img/badge.png", None, Change::Added, true, 0, 0),
			("src/icons.rs", Some("src/glyphs.rs"), Change::Renamed, false, 1, 1),
			("tools/check.sh", None, Change::Modified, false, 0, 0),
			("lib/nerd.rs", None, Change::Deleted, false, 0, 2),
		]);
		// A removed `-- old` and an added `++ new` are lines, not a header.
		let lines = |at: usize| {
			let doc = parts[at].doc.as_ref().expect("hunks");
			let row = &doc.rows[1];
			[&row.old, &row.new].map(|l| l.as_ref().map(|l| (l.no, l.text.clone())))
		};
		assert_eq!(lines(2), [Some((2, "-- old".to_owned())), Some((2, "++ new".to_owned()))]);
		assert!(parts[1].doc.is_none() && parts[3].doc.is_none());
		assert_eq!(parts[3].modes, Some(("100644".to_owned(), "100755".to_owned())));
		assert_eq!(lines(4), [Some((1, "a".to_owned())), None]);
	}

	#[test]
	fn paths_with_spaces_and_quotes_keep_whole() {
		let parts = parse(
			b"diff --git a/docs/a b.md b/docs/a b.md\n--- a/docs/a b.md\n+++ b/docs/a b.md\n@@ -1 +1 \
			 @@\n-x\n+y\ndiff --git \"a/t\\303\\251.txt\" \"b/t\\303\\251.txt\"\nnew file mode \
			 100644\n",
		);
		assert_eq!(parts[0].path, "docs/a b.md");
		assert_eq!(parts[0].from, None);
		assert_eq!(parts[1].path, "té.txt");
		assert_eq!(parts[1].from, None);
	}

	#[test]
	fn moves_without_changes_name_both_paths() {
		let parts = parse(
			b"diff --git \"a/old \\303\\251.md\" b/new b/x.md\nsimilarity index 100%\nrename from \
			 \"old \\303\\251.md\"\nrename to new b/x.md\ndiff --git a/a.rs b/b.rs\nsimilarity index \
			 100%\ncopy from a.rs\ncopy to b.rs\n",
		);
		let moves: Vec<_> = parts
			.iter()
			.map(|p| (p.from.as_deref(), p.path.as_str(), p.change))
			.collect();
		assert_eq!(moves, [
			(Some("old é.md"), "new b/x.md", Change::Renamed),
			(Some("a.rs"), "b.rs", Change::Copied),
		]);
	}
}
