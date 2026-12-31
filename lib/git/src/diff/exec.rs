//! Running `git diff` and reading files for [`super::diff`] and the file
//! view. Native only ([`crate::IN_PROCESS`]).

use std::{fs, process::Command};

use stencil_i18n::tr;

use super::*;
use crate::{
	GitError, Repo, asset, formatting,
	model::{DiffDoc, DiffRequest, FileBases, FileDoc, Rev, Scope, Whitespace, short},
};

/// How many leading bytes [`file`] scans for a NUL to call content binary.
const BINARY_PROBE: usize = 8000;

/// `git diff` with the output-affecting settings pinned, plus `extra`
/// (revisions, `--cached`, rename flags), limited to the literal `paths`.
pub fn git_diff(repo: &Repo, extra: &[&str], paths: &[&str]) -> Result<Vec<u8>, GitError> {
	let mut args = vec![
		"--literal-pathspecs",
		"diff",
		"--no-color",
		"--no-ext-diff",
		"--no-textconv",
		"--src-prefix=a/",
		"--dst-prefix=b/",
		"-U3",
	];
	args.extend_from_slice(extra);
	args.push("--");
	args.extend_from_slice(paths);
	repo.git_bytes(&args, None)
}

/// The index-to-worktree diff of `path` (also limited to `paths`, which
/// include it), or its `/dev/null` diff when it is untracked.
pub fn unstaged_patch(
	repo: &Repo,
	path: &str,
	extra: &[&str],
	paths: &[&str],
) -> Result<Vec<u8>, GitError> {
	let out = git_diff(repo, extra, paths)?;
	if !out.is_empty() || !untracked(repo, path)? {
		return Ok(out);
	}
	new_file_patch(repo, path, &[])
}

/// The worktree diff the diff view shows for `paths`, and whether it is
/// against `HEAD`: an unmerged path's index diff is a combined (`diff
/// --cc`) one, which has no rows to show, so a conflicted file diffs
/// against `HEAD` instead, its conflict markers among the changes. (Line
/// staging keeps [`unstaged_patch`]: its patches apply to the index.)
fn worktree_patch(
	repo: &Repo,
	extra: &[&str],
	paths: &[&str],
) -> Result<(Vec<u8>, bool), GitError> {
	let out = git_diff(repo, extra, paths)?;
	if !out.starts_with(b"diff --cc ") {
		return Ok((out, false));
	}
	let args = [extra, &["HEAD"]].concat();
	Ok((git_diff(repo, &args, paths)?, true))
}

/// Untracked `path`'s diff against `/dev/null`, plus `extra` (`--binary`).
fn new_file_patch(repo: &Repo, path: &str, extra: &[&str]) -> Result<Vec<u8>, GitError> {
	let mut args = vec![
		"diff",
		"--no-index",
		"--no-color",
		"--no-ext-diff",
		"--no-textconv",
		"--src-prefix=a/",
		"--dst-prefix=b/",
		"-U3",
	];
	args.extend_from_slice(extra);
	args.extend(["--", "/dev/null", path]);
	no_index(repo.command(&args)?, &repo.config.program, &args)
}

/// The patch of `scope`'s changes under `path` (a folder or a file), as
/// `git apply` takes it: renames detected, binary changes in full, and an
/// unstaged scope's untracked files there (not ignored) as new files.
///
/// # Errors
/// A failed `git diff` or `git ls-files`.
pub fn patch_under(repo: &Repo, scope: &Scope, path: &str) -> Result<Vec<u8>, GitError> {
	let paths = [path];
	let parent = |id: &str| -> Result<String, GitError> {
		Ok(first_parent(repo, id)?.unwrap_or_else(|| EMPTY_TREE.to_owned()))
	};
	let mut out = match scope {
		Scope::Commit(id) => git_diff(repo, &["-M", "--binary", &parent(id)?, id], &paths)?,
		Scope::Range { oldest, newest } => {
			git_diff(repo, &["-M", "--binary", &parent(oldest)?, newest], &paths)?
		},
		Scope::Compare { base, tip } => git_diff(repo, &["-M", "--binary", base, tip], &paths)?,
		Scope::Staged => git_diff(repo, &["--cached", "-M", "--binary"], &paths)?,
		Scope::Unstaged => git_diff(repo, &["-M", "--binary"], &paths)?,
	};
	if *scope == Scope::Unstaged {
		let others = repo.git(&[
			"--literal-pathspecs",
			"ls-files",
			"-z",
			"--others",
			"--exclude-standard",
			"--",
			path,
		])?;
		for file in others.split('\0').filter(|f| !f.is_empty()) {
			out.extend(new_file_patch(repo, file, &["--binary"])?);
		}
	}
	Ok(out)
}

/// Runs a `git diff --no-index`, which exits 1 when the files differ.
fn no_index(command: Command, program: &str, args: &[&str]) -> Result<Vec<u8>, GitError> {
	let output = crate::output(command, program, args, None)?;
	match output.code {
		Some(0 | 1) => Ok(output.stdout),
		code => Err(GitError::Failed {
			args: args.join(" "),
			code,
			message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
		}),
	}
}

/// Whether `path` exists in the worktree but not in the index.
fn untracked(repo: &Repo, path: &str) -> Result<bool, GitError> {
	if repo.abs(path).and_then(fs::symlink_metadata).is_err() {
		return Ok(false);
	}
	Ok(repo
		.git_bytes(&["--literal-pathspecs", "ls-files", "-z", "--", path], None)?
		.is_empty())
}

/// The first parent of commit `id`, `None` for a root.
pub fn first_parent(repo: &Repo, id: &str) -> Result<Option<String>, GitError> {
	let out = repo.git(&["rev-list", "--parents", "-n", "1", id, "--"])?;
	Ok(out.split_whitespace().nth(1).map(str::to_owned))
}

/// One file's diff for `req`: rename-aware (`-M` with both paths), aligned
/// into rows with a hunk index, decoded with `repo.config.encoding`, with
/// `req.whitespace` applied.
///
/// Files over [`asset::MAX_FILE_BYTES`] are not diffed (placeholders in
/// `assets`); binary diffs, image paths and LFS pointer changes get their
/// sides classified into `assets` (previews, resolved LFS objects).
pub fn diff(repo: &Repo, req: &DiffRequest) -> Result<DiffDoc, GitError> {
	diff_sides(repo, req, &mut asset::Sides::of(repo, req)?)
}

/// [`diff`] of `sides`, without looking up again what is known of them
/// (sizes probed, blobs a stream read, a commit's first parent).
pub fn diff_sides(
	repo: &Repo,
	req: &DiffRequest,
	sides: &mut asset::Sides,
) -> Result<DiffDoc, GitError> {
	let _span = tracing::debug_span!("diff_doc", path = %req.path).entered();
	sides.probe(repo, req)?;
	if let Some(assets) = sides.sizes_exceed(repo)? {
		let (old_label, new_label) = match &req.scope {
			Scope::Staged => (String::from("HEAD"), String::from("index")),
			Scope::Unstaged => (String::from("index"), String::from("worktree")),
			Scope::Commit(id) => (tr!("diff.parent").into_owned(), short(id).to_owned()),
			Scope::Range { newest, .. } => (tr!("diff.base").into_owned(), short(newest).to_owned()),
			Scope::Compare { base, tip } => (short(base).to_owned(), short(tip).to_owned()),
		};
		return Ok(DiffDoc {
			request: req.clone(),
			old_label,
			new_label,
			rows: Vec::new(),
			hunks: Vec::new(),
			binary: true,
			adds: 0,
			dels: 0,
			patchable: false,
			assets: Some(Box::new(assets)),
			mode_change: None,
			submodule: None,
		});
	}
	let mut paths = vec![req.path.as_str()];
	paths.extend(req.old_path.as_deref().filter(|old| *old != req.path));
	let ws = req.whitespace.diff_args();
	let with = |first: &[&'static str]| -> Vec<&'static str> { [first, ws].concat() };
	// A commit or range diffs against its first parent, a root against the
	// empty tree.
	let base = sides.parent.as_deref().unwrap_or(EMPTY_TREE);
	let empty = || tr!("diff.empty").into_owned();
	// A conflicted path's rows are against HEAD, not the index line staging
	// applies to.
	let mut conflicted = false;
	let (out, old_label, new_label) = match &req.scope {
		Scope::Commit(id) => {
			let old_label = sides
				.parent
				.as_deref()
				.map_or_else(empty, |parent| short(parent).to_owned());
			let mut args: Vec<&str> = with(&["-M"]);
			args.extend([base, id.as_str()]);
			(git_diff(repo, &args, &paths)?, old_label, short(id).to_owned())
		},
		Scope::Range { oldest, newest } => {
			let old_label = sides
				.parent
				.as_ref()
				.map_or_else(empty, |_| format!("{}^", short(oldest)));
			let mut args: Vec<&str> = with(&["-M"]);
			args.extend([base, newest.as_str()]);
			(git_diff(repo, &args, &paths)?, old_label, short(newest).to_owned())
		},
		Scope::Compare { base, tip } => {
			let mut args: Vec<&str> = with(&["-M"]);
			args.extend([base.as_str(), tip.as_str()]);
			(git_diff(repo, &args, &paths)?, short(base).to_owned(), short(tip).to_owned())
		},
		Scope::Staged => (
			git_diff(repo, &with(&["-M", "--cached"]), &paths)?,
			String::from("HEAD"),
			String::from("index"),
		),
		// `git diff` shows nothing of an untracked path.
		Scope::Unstaged if sides.untracked() => {
			(new_file_patch(repo, &req.path, &[])?, String::from("index"), String::from("worktree"))
		},
		Scope::Unstaged => {
			let (out, against_head) = worktree_patch(repo, &with(&["-M"]), &paths)?;
			conflicted = against_head;
			let old_label = if against_head { "HEAD" } else { "index" };
			(out, String::from(old_label), String::from("worktree"))
		},
	};
	let sections = sections(&out);
	let patch = parse(pick(&sections, &req.path));
	let (rows, hunks) = if patch.binary {
		(Vec::new(), Vec::new())
	} else {
		align(&patch.hunks, repo.config.encoding)
	};
	let (adds, dels) = patch.counts();
	let lfs_pointer = rows.iter().any(|r| {
		r.kind != RowKind::Context
			&& [&r.old, &r.new].into_iter().flatten().any(|l| {
				l.no == 1
					&& l
						.text
						.starts_with("version https://git-lfs.github.com/spec/")
			})
	});
	let assets = if patch.binary || lfs_pointer || asset::path_is_image(&req.path) {
		sides.load(repo)?.map(Box::new)
	} else {
		None
	};
	let mode_change = parse_mode_change(&patch.header);
	let submodule = (!patch.binary)
		.then(|| parse_submodule_diff(&patch.header, &rows))
		.flatten();
	let mut doc = DiffDoc {
		request: req.clone(),
		old_label,
		new_label,
		rows,
		hunks,
		binary: patch.binary,
		adds,
		dels,
		patchable: req.whitespace.patchable()
			&& !conflicted
			&& submodule.is_none()
			&& matches!(req.scope, Scope::Staged | Scope::Unstaged),
		assets,
		mode_change,
		submodule,
	};
	if req.whitespace == Whitespace::IgnoreFormatting {
		formatting::demote(&mut doc);
	}
	Ok(doc)
}

/// The whole of `path` at `rev`, without bases ([`whole`] adds them).
///
/// Decoded with `repo.config.encoding` ([`decode`]), or `binary` (a NUL in
/// the first 8000 bytes) with no text. A worktree symlink reads as its
/// target, like git stores it.
pub fn file(repo: &Repo, path: &str, rev: &Rev) -> Result<FileDoc, GitError> {
	Ok(decoded(repo, path, rev.clone(), &file_bytes(repo, path, rev)?))
}

/// The bytes of `path` at `rev` ([`file`]).
fn file_bytes(repo: &Repo, path: &str, rev: &Rev) -> Result<Vec<u8>, GitError> {
	match rev {
		Rev::Worktree => worktree_bytes(repo, path),
		Rev::Index => blob_bytes(repo, &format!(":0:{path}")),
		Rev::Commit(id) => blob_bytes(repo, &format!("{id}:{path}")),
	}
}

/// `bytes`, the content of `path` at `rev`, as [`file`] reads it.
fn decoded(repo: &Repo, path: &str, rev: Rev, bytes: &[u8]) -> FileDoc {
	let binary = is_binary(bytes);
	let (text, stored, lossy) = if binary {
		(stencil_textbuf::Rope::new(), stencil_textbuf::encoding::Meta::default(), false)
	} else {
		decode(bytes, repo.config.encoding)
	};
	FileDoc {
		path: path.to_owned(),
		rev,
		text,
		stored,
		lossy,
		size: bytes.len() as u64,
		binary,
		bases: FileBases::default(),
	}
}

/// The whole file `req` names at its scope's new side ([`file`]) with the
/// versions its changes show against ([`bases`]).
pub fn whole(repo: &Repo, req: &DiffRequest) -> Result<FileDoc, GitError> {
	with_bases(repo, req, file(repo, &req.path, &new_side(&req.scope))?)
}

/// Both sides of the file `req` names whole, for a diff drawn from them.
///
/// [`whole`], as a rendered Markdown diff reads it, but a new side the path
/// is missing from (a deleted file) is empty, every line removed, as
/// [`bases`] reads a missing old side.
pub fn whole_sides(repo: &Repo, req: &DiffRequest) -> Result<FileDoc, GitError> {
	let rev = new_side(&req.scope);
	let bytes = match file_bytes(repo, &req.path, &rev) {
		Err(_) if !present(repo, &req.path, &rev) => Vec::new(),
		bytes => bytes?,
	};
	with_bases(repo, req, decoded(repo, &req.path, rev, &bytes))
}

/// `doc` with the versions `req`'s changes show against ([`bases`]), unless
/// it is binary.
fn with_bases(repo: &Repo, req: &DiffRequest, mut doc: FileDoc) -> Result<FileDoc, GitError> {
	if !doc.binary {
		doc.bases = bases(repo, req)?;
	}
	Ok(doc)
}

/// The revision `scope`'s changes lead to: its diff's new side.
fn new_side(scope: &Scope) -> Rev {
	match scope {
		Scope::Unstaged => Rev::Worktree,
		Scope::Staged => Rev::Index,
		Scope::Commit(id) => Rev::Commit(id.clone()),
		Scope::Range { newest, .. } => Rev::Commit(newest.clone()),
		Scope::Compare { tip, .. } => Rev::Commit(tip.clone()),
	}
}

/// Whether `path` is there at `rev`; a worktree path that cannot be looked
/// at counts as there (only its absence reads as empty).
fn present(repo: &Repo, path: &str, rev: &Rev) -> bool {
	match rev {
		Rev::Worktree => !matches!(
			repo.abs(path).and_then(fs::symlink_metadata),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound
		),
		Rev::Index => repo.git(&["cat-file", "-e", &format!(":0:{path}")]).is_ok(),
		Rev::Commit(id) => repo
			.git(&["cat-file", "-e", &format!("{id}:{path}")])
			.is_ok(),
	}
}

/// The versions the whole file of `req` shows its changes against.
///
/// See [`FileBases`]: the index and `HEAD` for the worktree, else the old
/// side of the scope's diff (`HEAD`, or the first parent of the commit or
/// the range's oldest commit) at the old path of a rename.
pub fn bases(repo: &Repo, req: &DiffRequest) -> Result<FileBases, GitError> {
	let old = req.old_path.as_deref().unwrap_or(&req.path);
	let blob = |spec: String| -> Option<stencil_textbuf::Rope> {
		let bytes = blob_bytes(repo, &spec).ok()?;
		Some(decode(&bytes, repo.config.encoding).0)
	};
	// A side the path is missing from shows every line as added.
	let old_side = |tree: Option<String>| {
		let text = tree
			.and_then(|tree| blob(format!("{tree}:{old}")))
			.unwrap_or_default();
		FileBases { index: Some(text.snapshot()), head: Some(text) }
	};
	Ok(match &req.scope {
		Scope::Unstaged => FileBases {
			// Untracked: every line is an unstaged addition.
			index: Some(blob(format!(":0:{}", req.path)).unwrap_or_default()),
			head:  blob(format!("HEAD:{}", req.path)),
		},
		Scope::Staged => old_side(Some(String::from("HEAD"))),
		Scope::Commit(id) => old_side(first_parent(repo, id)?),
		Scope::Range { oldest, .. } => old_side(first_parent(repo, oldest)?),
		Scope::Compare { base, .. } => old_side(Some(base.clone())),
	})
}

/// The worktree content of `path` (a symlink's target path; a submodule's
/// checkout, a directory, its [`subproject`] line).
pub fn worktree_bytes(repo: &Repo, path: &str) -> Result<Vec<u8>, GitError> {
	let abs = repo.abs(path)?;
	let meta = fs::symlink_metadata(&abs)?;
	if meta.file_type().is_symlink() {
		return Ok(fs::read_link(&abs)?.into_os_string().into_encoded_bytes());
	}
	if meta.is_dir() {
		// `-C` stacks on the repository's own, so `path` stays relative.
		return Ok(subproject(&repo.git(&["-C", path, "rev-parse", "HEAD"])?));
	}
	Ok(fs::read(abs)?)
}

/// The blob `spec` (`:0:path`, `<rev>:path`) names; a gitlink (a submodule
/// entry, whose object is a commit) reads as its [`subproject`] line.
fn blob_bytes(repo: &Repo, spec: &str) -> Result<Vec<u8>, GitError> {
	repo
		.git_bytes(&["cat-file", "blob", spec], None)
		.or_else(|error| {
			// A submodule's commit usually lives in its own repository, not in
			// these objects: an entry that resolves to an object missing here
			// is one too.
			let gitlink = repo
				.git(&["cat-file", "-t", spec])
				.map_or(true, |kind| kind.trim() == "commit");
			match gitlink.then(|| repo.git(&["rev-parse", "--verify", "--quiet", spec])) {
				Some(Ok(oid)) if !oid.trim().is_empty() => Ok(subproject(&oid)),
				_ => Err(error),
			}
		})
}

/// A submodule at commit `oid` as `git diff` shows it.
fn subproject(oid: &str) -> Vec<u8> {
	format!("Subproject commit {}\n", oid.trim()).into_bytes()
}

/// Whether `bytes` has a NUL within the probe window.
pub fn is_binary(bytes: &[u8]) -> bool {
	bytes[..bytes.len().min(BINARY_PROBE)].contains(&0)
}

#[cfg(test)]
pub mod tests {
	use std::{
		path::PathBuf,
		process::Command,
		sync::atomic::{AtomicUsize, Ordering},
	};

	use stencil_textbuf::Rope;

	use super::*;
	use crate::GitConfig;

	/// A throwaway repository under the temp dir, removed on drop.
	pub struct TempRepo {
		/// The worktree root.
		pub dir: PathBuf,
	}

	impl TempRepo {
		/// `git init -b main` with a fixed identity and no signing.
		pub fn new() -> Self {
			static NEXT: AtomicUsize = AtomicUsize::new(0);
			let dir = std::env::temp_dir().join(format!(
				"git-git-diff-{}-{}",
				std::process::id(),
				NEXT.fetch_add(1, Ordering::Relaxed)
			));
			let _ = std::fs::remove_dir_all(&dir);
			std::fs::create_dir_all(&dir).unwrap();
			let repo = Self { dir };
			repo.git(&["init", "-q", "-b", "main"]);
			repo.git(&["config", "user.name", "Test"]);
			repo.git(&["config", "user.email", "test@example.com"]);
			repo.git(&["config", "commit.gpgsign", "false"]);
			repo.git(&["config", "core.autocrlf", "false"]);
			repo
		}

		/// Runs git in the repo, panicking on failure; returns stdout.
		pub fn git(&self, args: &[&str]) -> String {
			let out = Command::new("git")
				.arg("-C")
				.arg(&self.dir)
				.args(args)
				.output()
				.unwrap();
			assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
			String::from_utf8(out.stdout).unwrap()
		}

		/// Writes `content` to `path`, creating parent directories.
		pub fn write(&self, path: &str, content: impl AsRef<[u8]>) {
			let path = self.dir.join(path);
			std::fs::create_dir_all(path.parent().unwrap()).unwrap();
			std::fs::write(path, content).unwrap();
		}

		/// Reads `path` from the worktree.
		pub fn read(&self, path: &str) -> String {
			std::fs::read_to_string(self.dir.join(path)).unwrap()
		}

		/// The index content of `path`.
		pub fn index(&self, path: &str) -> String {
			self.git(&["show", &format!(":{path}")])
		}

		/// Stages everything and commits; returns the new HEAD id.
		pub fn commit(&self, message: &str) -> String {
			self.git(&["add", "-A"]);
			self.git(&["commit", "-q", "-m", message]);
			self.git(&["rev-parse", "HEAD"]).trim().to_owned()
		}

		/// A `Repo` handle with default settings.
		pub fn repo(&self) -> Repo {
			Repo { root: self.dir.clone(), config: GitConfig::default() }
		}
	}

	impl Drop for TempRepo {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.dir);
		}
	}

	/// A request for `path` in `scope`.
	fn request(path: &str, scope: Scope) -> DiffRequest {
		DiffRequest { path: path.to_owned(), old_path: None, scope, whitespace: Default::default() }
	}

	/// Rows as compact `kind old new` strings for assertions.
	fn render(rows: &[DiffRow]) -> Vec<String> {
		rows
			.iter()
			.map(|row| {
				let side = |line: &Option<Line>| {
					line
						.as_ref()
						.map_or_else(|| String::from("·"), |l| format!("{}:{}", l.no, l.text))
				};
				format!("{:?} {} {}", row.kind, side(&row.old), side(&row.new))
			})
			.collect()
	}

	/// Parses and aligns a literal patch.
	fn aligned(patch: &str) -> (Vec<DiffRow>, Vec<Hunk>) {
		align(&parse(patch.as_bytes()).hunks, Encoding::Utf8)
	}

	#[test]
	fn whole_sides_read_a_deleted_file_as_empty_against_its_old_text() {
		let t = TempRepo::new();
		t.write("guide.md", "# Guide\n\nGone soon.\n");
		t.commit("add");
		let old = Some("# Guide\n\nGone soon.\n");
		let read = |scope: Scope| {
			let doc = whole_sides(&t.repo(), &request("guide.md", scope)).expect("read");
			(doc.text.to_string(), doc.bases.index.map(|r| r.to_string()))
		};
		std::fs::remove_file(t.dir.join("guide.md")).unwrap();
		assert_eq!(read(Scope::Unstaged), (String::new(), old.map(String::from)), "deleted unstaged");
		t.git(&["rm", "-q", "--cached", "guide.md"]);
		assert_eq!(read(Scope::Staged), (String::new(), old.map(String::from)), "deleted staged");
		let gone = t.commit("remove");
		assert_eq!(
			read(Scope::Commit(gone)),
			(String::new(), old.map(String::from)),
			"deleted by a commit"
		);
		assert!(
			whole(&t.repo(), &request("guide.md", Scope::Unstaged)).is_err(),
			"File mode still fails"
		);
	}

	#[test]
	fn worktree_reads_refuse_paths_outside_the_worktree() {
		let t = TempRepo::new();
		let repo = Repo { root: t.dir.join("repo"), config: GitConfig::default() };
		std::fs::create_dir(&repo.root).unwrap();
		t.write("outside.txt", "outside\n");
		let outside = t.dir.join("outside.txt");
		for path in ["../outside.txt", outside.to_str().unwrap()] {
			assert!(file(&repo, path, &Rev::Worktree).is_err(), "{path}");
			assert!(whole_sides(&repo, &request(path, Scope::Unstaged)).is_err(), "{path}");
		}
	}

	#[cfg(unix)]
	#[test]
	fn a_folder_replaced_by_a_symlink_reads_as_deleted_files() {
		let t = TempRepo::new();
		let target = TempRepo::new();
		t.write("dir/a.txt", "one\n");
		t.commit("add");
		std::fs::remove_dir_all(t.dir.join("dir")).unwrap();
		target.write("a.txt", "outside\n");
		std::os::unix::fs::symlink(&target.dir, t.dir.join("dir")).unwrap();

		assert!(file(&t.repo(), "dir/a.txt", &Rev::Worktree).is_err());
		let req = request("dir/a.txt", Scope::Unstaged);
		assert_eq!(whole_sides(&t.repo(), &req).unwrap().text.to_string(), "");
		let doc = diff(&t.repo(), &req).unwrap();
		assert_eq!((doc.adds, doc.dels), (0, 1));

		let link = file(&t.repo(), "dir", &Rev::Worktree).unwrap();
		assert_eq!(
			link.text.to_string(),
			target.dir.to_str().unwrap(),
			"the link reads as its target"
		);
	}

	#[test]
	fn parse_reads_header_ranges_numbers_and_no_eol() {
		let text = b"diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@ fn x\n a\n-b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n";
		let patch = parse(text);
		assert_eq!(patch.header.len(), 4);
		assert!(!patch.binary);
		let hunk = &patch.hunks[0];
		assert_eq!((hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines), (1, 2, 1, 2));
		assert_eq!(hunk.context(), b" fn x");
		let lines: Vec<_> = hunk
			.lines
			.iter()
			.map(|l| (l.kind, l.old, l.new, l.text, l.no_eol))
			.collect();
		assert_eq!(lines, vec![
			(LineKind::Context, Some(1), Some(1), &b"a"[..], false),
			(LineKind::Removed, Some(2), None, &b"b"[..], true),
			(LineKind::Added, None, Some(2), &b"c"[..], true),
		]);
	}

	#[test]
	fn parse_defaults_missing_counts_and_keeps_empty_context_lines() {
		let patch = parse(b"@@ -3 +3,2 @@\n\n+x\n@@ -9,0 +11 @@\n+y\n");
		assert_eq!(patch.hunks.len(), 2);
		let first = &patch.hunks[0];
		assert_eq!((first.old_lines, first.new_lines), (1, 2));
		assert_eq!(first.lines[0].kind, LineKind::Context);
		assert_eq!(first.lines[0].text, b"");
		assert_eq!((first.lines[1].new, first.lines[1].text), (Some(4), &b"x"[..]));
		assert_eq!(patch.hunks[1].lines[0].new, Some(11));
	}

	#[test]
	fn parse_flags_binary() {
		let patch = parse(b"diff --git a/i.png b/i.png\nindex 1..2 100644\nBinary files a/i.png and b/i.png differ\n");
		assert!(patch.binary);
		assert!(patch.hunks.is_empty());
	}

	#[test]
	fn sections_split_and_pick_by_new_path() {
		let out = b"diff --git a/old b/old\ndeleted file mode 100644\ndiff --git a/new b/new\nnew file mode 100644\n";
		let parts = sections(out);
		assert_eq!(parts.len(), 2);
		assert!(pick(&parts, "new").starts_with(b"diff --git a/new"));
		assert!(pick(&parts, "zzz").starts_with(b"diff --git a/new"));
		assert!(pick(&[], "x").is_empty());
	}

	#[test]
	fn align_pairs_uneven_change_runs() {
		let (rows, hunks) = aligned("@@ -1,4 +1,3 @@\n ctx\n-a1\n-a2\n-a3\n+b1\n+b2\n");
		assert_eq!(render(&rows), vec![
			"Hunk · ·",
			"Context 1:ctx 1:ctx",
			"Changed 2:a1 2:b1",
			"Changed 3:a2 3:b2",
			"Deleted 4:a3 ·",
		]);
		assert_eq!(hunks[0].row, 0);
		let (rows, _) = aligned("@@ -1,1 +1,3 @@\n-a\n+b\n+c\n+d\n");
		assert_eq!(render(&rows)[1..], ["Changed 1:a 1:b", "Added · 2:c", "Added · 3:d"]);
	}

	#[test]
	fn align_handles_pure_blocks_and_multiple_hunks() {
		let (rows, hunks) = aligned("@@ -0,0 +1,2 @@\n+x\n+y\n@@ -10,2 +12,0 @@\n-p\n-q\n");
		assert_eq!(render(&rows), vec![
			"Hunk · ·",
			"Added · 1:x",
			"Added · 2:y",
			"Hunk · ·",
			"Deleted 10:p ·",
			"Deleted 11:q ·",
		]);
		assert_eq!(hunks.iter().map(|h| h.row).collect::<Vec<_>>(), [0, 3]);
		assert_eq!(hunks[1].header, "@@ -10,2 +12,0 @@");
	}

	#[test]
	fn align_skips_no_eol_marker_and_expands_tabs_before_marking() {
		let (rows, _) = aligned("@@ -1 +1 @@\n-\tfoo\r\n\\ No newline at end of file\n+\tfoO\n");
		assert_eq!(rows.len(), 2);
		let old = rows[1].old.as_ref().unwrap();
		let new = rows[1].new.as_ref().unwrap();
		assert_eq!(old.text, "    foo");
		assert_eq!(old.mark, Some((6, 7)));
		assert_eq!(new.mark, Some((6, 7)));
	}

	#[test]
	fn align_decodes_latin1() {
		let (rows, _) = align(&parse(b"@@ -1 +1 @@\n-caf\xe9\n+cafe\n").hunks, Encoding::Latin1);
		assert_eq!(rows[1].old.as_ref().unwrap().text, "café");
		assert_eq!(rows[1].old.as_ref().unwrap().mark, Some((3, 5)));
	}

	#[test]
	fn intraline_marks_the_middle_on_char_boundaries() {
		assert_eq!(intraline("let x = 1;", "let x = 22;"), (Some((8, 9)), Some((8, 10))));
		assert_eq!(intraline("abc", "abXc"), (None, Some((2, 3))));
		assert_eq!(intraline("héllo wörld", "héllo wèrld"), (Some((8, 10)), Some((8, 10))));
		let (old, new) = intraline("日本語", "日英語");
		assert_eq!((old, new), (Some((3, 6)), Some((3, 6))));
		assert_eq!(intraline("same", "same"), (None, None));
		assert_eq!(intraline("", "x"), (None, None));
		// Repeated chars: prefix and suffix must not overlap.
		assert_eq!(intraline("aa", "aaa"), (None, Some((2, 3))));
	}

	#[test]
	fn expand_tabs_uses_four_column_stops_counting_chars() {
		assert_eq!(expand_tabs("\tx"), "    x");
		assert_eq!(expand_tabs("ab\tc"), "ab  c");
		assert_eq!(expand_tabs("abcd\te"), "abcd    e");
		assert_eq!(expand_tabs("é\t|"), "é   |");
		assert!(matches!(expand_tabs("plain"), Cow::Borrowed("plain")));
	}

	#[test]
	fn diff_covers_every_scope() {
		let temp = TempRepo::new();
		temp.write("f.txt", "one\ntwo\nthree\n");
		let first = temp.commit("first");
		temp.write("f.txt", "one\nTWO\nthree\n");
		let second = temp.commit("second");
		let repo = temp.repo();

		let root = diff(&repo, &request("f.txt", Scope::Commit(first.clone()))).unwrap();
		assert_eq!((root.adds, root.dels, root.old_label.as_str()), (3, 0, "empty"));
		assert!(root.rows[1..].iter().all(|row| row.kind == RowKind::Added));

		let commit = diff(&repo, &request("f.txt", Scope::Commit(second.clone()))).unwrap();
		assert_eq!(commit.old_label, short(&first));
		assert_eq!(render(&commit.rows)[2], "Changed 2:two 2:TWO");
		assert_eq!(commit.rows[2].new.as_ref().unwrap().mark, Some((0, 3)));

		let range = Scope::Range { oldest: first, newest: second };
		let range = diff(&repo, &request("f.txt", range)).unwrap();
		assert_eq!((range.adds, range.dels), (3, 0));

		temp.write("f.txt", "one\nTWO\nthree\nfour\n");
		temp.git(&["add", "f.txt"]);
		temp.write("f.txt", "zero\none\nTWO\nthree\nfour\n");
		let staged = diff(&repo, &request("f.txt", Scope::Staged)).unwrap();
		assert_eq!((staged.adds, staged.dels, staged.old_label.as_str()), (1, 0, "HEAD"));
		assert_eq!(render(&staged.rows).last().unwrap(), "Added · 4:four");
		let unstaged = diff(&repo, &request("f.txt", Scope::Unstaged)).unwrap();
		assert_eq!(render(&unstaged.rows)[1], "Added · 1:zero");
		assert_eq!(unstaged.hunks[0].header, "@@ -1,3 +1,4 @@");
	}

	#[test]
	fn diff_of_untracked_file_is_all_additions() {
		let temp = TempRepo::new();
		temp.write("base", "x\n");
		temp.commit("base");
		temp.write("dir/new.txt", "a\nb\n");
		let doc = diff(&temp.repo(), &request("dir/new.txt", Scope::Unstaged)).unwrap();
		assert_eq!(render(&doc.rows), vec!["Hunk · ·", "Added · 1:a", "Added · 2:b"]);
		assert_eq!(doc.adds, 2);
	}

	#[test]
	fn diff_follows_renames_with_old_path() {
		let temp = TempRepo::new();
		let body = (1..=20)
			.map(|n| format!("line {n}"))
			.collect::<Vec<_>>()
			.join("\n")
			+ "\n";
		temp.write("old.txt", &body);
		temp.commit("add");
		std::fs::remove_file(temp.dir.join("old.txt")).unwrap();
		temp.write("new.txt", body.replace("line 10\n", "line ten\n"));
		let id = temp.commit("rename");
		let req = DiffRequest {
			path:       String::from("new.txt"),
			old_path:   Some(String::from("old.txt")),
			scope:      Scope::Commit(id),
			whitespace: Default::default(),
		};
		let doc = diff(&temp.repo(), &req).unwrap();
		assert_eq!((doc.adds, doc.dels), (1, 1));
		assert!(render(&doc.rows).contains(&String::from("Changed 10:line 10 10:line ten")));
	}

	#[test]
	fn diff_detects_binary_files() {
		let temp = TempRepo::new();
		temp.write("blob.bin", [0_u8, 1, 2, 3]);
		temp.commit("bin");
		temp.write("blob.bin", [0_u8, 9, 9]);
		let doc = diff(&temp.repo(), &request("blob.bin", Scope::Unstaged)).unwrap();
		assert!(doc.binary);
		assert!(doc.rows.is_empty());
	}

	#[test]
	fn file_reads_worktree_index_and_commit() {
		let temp = TempRepo::new();
		temp.write("f.txt", "a\n\tb\n");
		let id = temp.commit("c");
		temp.write("f.txt", "a\nstaged\n");
		temp.git(&["add", "f.txt"]);
		temp.write("f.txt", "worktree\r\nonly");
		let repo = temp.repo();
		let commit = file(&repo, "f.txt", &Rev::Commit(id.clone())).unwrap();
		assert_eq!(commit.text, "a\n\tb\n");
		assert_eq!(file(&repo, "f.txt", &Rev::Index).unwrap().text, "a\nstaged\n");
		let worktree = file(&repo, "f.txt", &Rev::Worktree).unwrap();
		assert_eq!(worktree.text, "worktree\r\nonly");
		assert!(!worktree.stored.final_newline);
		temp.write("bin", [b'x', 0, b'y']);
		let bin = file(&repo, "bin", &Rev::Worktree).unwrap();
		assert!(bin.binary && bin.text.is_empty());
		assert!(file(&repo, "missing", &Rev::Index).is_err());

		// Each scope's whole file shows its changes against its diff's
		// old side.
		let req = |scope: Scope| DiffRequest {
			path: String::from("f.txt"),
			old_path: None,
			scope,
			whitespace: Whitespace::Exact,
		};
		let unstaged = whole(&repo, &req(Scope::Unstaged)).unwrap().bases;
		assert_eq!(unstaged.index.unwrap(), "a\nstaged\n");
		assert_eq!(unstaged.head.unwrap(), "a\n\tb\n");
		let staged = whole(&repo, &req(Scope::Staged)).unwrap();
		assert_eq!(
			(staged.text, staged.bases.index.unwrap()),
			(Rope::from("a\nstaged\n"), Rope::from("a\n\tb\n"))
		);
		// A root commit's files were all added.
		let root = whole(&repo, &req(Scope::Commit(id))).unwrap().bases;
		assert_eq!((root.index.unwrap(), root.head.unwrap()), (Rope::new(), Rope::new()));
		// An untracked file is all unstaged additions, with nothing at HEAD.
		temp.write("new.txt", "fresh\n");
		let mut untracked = req(Scope::Unstaged);
		untracked.path = String::from("new.txt");
		let bases = whole(&repo, &untracked).unwrap().bases;
		assert_eq!((bases.index, bases.head), (Some(Rope::new()), None));
	}

	#[test]
	fn a_changed_submodule_reads_as_its_subproject_commit() {
		let sub = TempRepo::new();
		sub.write("a.txt", "a\n");
		let old = sub.commit("a");
		let parent = TempRepo::new();
		parent.write("f.txt", "x\n");
		parent.commit("init");
		let url = sub.dir.to_string_lossy().into_owned();
		parent.git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", &url, "sub"]);
		parent.commit("sm");
		let checkout = TempRepo { dir: parent.dir.join("sub") };
		checkout.git(&["config", "user.name", "Test"]);
		checkout.git(&["config", "user.email", "test@example.com"]);
		checkout.git(&["config", "commit.gpgsign", "false"]);
		checkout.write("a.txt", "b\n");
		let new = checkout.commit("b");
		// Dropping it would delete the submodule's checkout too early.
		std::mem::forget(checkout);

		let req = DiffRequest {
			path:       String::from("sub"),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Whitespace::Exact,
		};
		let doc = whole(&parent.repo(), &req).unwrap();
		assert_eq!(doc.text, format!("Subproject commit {new}\n").as_str());
		assert_eq!(doc.bases.index.unwrap(), format!("Subproject commit {old}\n").as_str());

		let diff_doc = diff(&parent.repo(), &req).unwrap();
		let sub_diff = diff_doc.submodule.expect("submodule diff parsed");
		assert_eq!(sub_diff.old.as_deref(), Some(old.as_str()));
		assert_eq!(sub_diff.new.as_deref(), Some(new.as_str()));
		assert!(!sub_diff.dirty);
		assert!(!diff_doc.patchable);
	}

	#[test]
	fn intraline_tokens_highlights_multiple_changed_words() {
		let old = "let alpha = foo(bar, baz);";
		let new = "let alpha = qux(bar, quux);";
		let (old_marks, new_marks) = intraline_tokens(old, new);
		let old_slices: Vec<&str> = old_marks.iter().map(|&(a, z)| &old[a..z]).collect();
		let new_slices: Vec<&str> = new_marks.iter().map(|&(a, z)| &new[a..z]).collect();
		assert_eq!(old_slices, vec!["foo", "baz"]);
		assert_eq!(new_slices, vec!["qux", "quux"]);
	}

	#[test]
	fn parse_mode_change_reads_old_and_new_modes() {
		let header: &[&[u8]] =
			&[b"diff --git a/run.sh b/run.sh", b"old mode 100644", b"new mode 100755"];
		assert_eq!(
			parse_mode_change(header),
			Some(ModeChange { old: "100644".into(), new: "100755".into() })
		);
		let unchanged: &[&[u8]] = &[b"old mode 100644", b"new mode 100644"];
		assert_eq!(parse_mode_change(unchanged), None);
	}

	#[test]
	fn parse_submodule_diff_detects_dirty_and_clean_subprojects() {
		let patch = concat!(
			"diff --git a/sub b/sub\n",
			"index 1111111..2222222 160000\n",
			"--- a/sub\n",
			"+++ b/sub\n",
			"@@ -1 +1 @@\n",
			"-Subproject commit 1111111111111111111111111111111111111111\n",
			"+Subproject commit 2222222222222222222222222222222222222222-dirty\n",
		);
		let parsed = parse(patch.as_bytes());
		let (rows, _) = align(&parsed.hunks, Encoding::Utf8);
		let sub = parse_submodule_diff(&parsed.header, &rows).expect("submodule diff");
		assert_eq!(sub.old.as_deref(), Some("1111111111111111111111111111111111111111"));
		assert_eq!(sub.new.as_deref(), Some("2222222222222222222222222222222222222222"));
		assert!(sub.dirty);
	}

	#[test]
	fn find_line_ranges_supports_case_word_and_regex() {
		assert_eq!(find_line_ranges("Foo foo FOO", "foo", false, false, false), vec![
			(0, 3),
			(4, 7),
			(8, 11)
		]);
		assert_eq!(find_line_ranges("Foo foo FOO", "foo", true, false, false), vec![(4, 7)]);
		assert_eq!(find_line_ranges("foobar foo _foo", "foo", false, true, false), vec![(7, 10)]);
		assert_eq!(find_line_ranges("a1 b22 c333", r"[a-z]\d+", false, false, true), vec![
			(0, 2),
			(3, 6),
			(7, 11)
		]);
		assert!(find_line_ranges("abc", "[", false, false, true).is_empty());
	}
}
