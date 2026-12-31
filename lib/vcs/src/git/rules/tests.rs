use std::{fs, path::Path, process::Command, sync::atomic::AtomicBool, time::Duration};

use stencil_data::rules::{Flavor, State, Suggestion};

use super::census_standalone;
use crate::git::GitRepo;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

/// Runs git in `cwd`; its stdout.
fn git(cwd: &Path, args: &[&str]) -> std::result::Result<String, Box<dyn std::error::Error>> {
	let output = Command::new("git").current_dir(cwd).args(args).output()?;
	if !output.status.success() {
		return Err(
			format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr)).into(),
		);
	}
	Ok(String::from_utf8(output.stdout)?)
}

/// Writes `files` (path, contents) under `root`.
fn write(root: &Path, files: &[(&str, &[u8])]) -> TestResult {
	for (path, contents) in files {
		let path = root.join(path);
		fs::create_dir_all(path.parent().expect("parent"))?;
		fs::write(path, contents)?;
	}
	Ok(())
}

/// A fresh repository in `root` that reads no global excludes or attributes
/// from the machine running the test.
fn init(root: &Path) -> TestResult {
	git(root, &["init", "-q", "-b", "main"])?;
	let global = root.join(".git/global-ignore");
	fs::write(&global, "*.swp\n")?;
	git(root, &["config", "core.excludesFile", global.to_str().expect("utf-8")])?;
	git(root, &[
		"config",
		"core.attributesFile",
		root.join("no-attributes").to_str().expect("utf-8"),
	])?;
	git(root, &["config", "core.ignoreCase", "false"])?;
	Ok(())
}

/// `git check-ignore -v --no-index -n` on `path`: (source, line, pattern),
/// `None` when no pattern matches.
fn check_ignore(root: &Path, path: &str) -> Option<(String, usize, String)> {
	let output = Command::new("git")
		.current_dir(root)
		.args(["check-ignore", "-v", "-n", "--no-index", path])
		.output()
		.expect("git runs");
	let out = String::from_utf8(output.stdout).expect("utf-8");
	let (rule, _) = out.split_once('\t')?;
	if rule == "::" {
		return None;
	}
	let (source, rest) = rule.split_once(':')?;
	let (line, pattern) = rest.split_once(':')?;
	Some((source.to_owned(), line.parse().ok()?, pattern.to_owned()))
}

#[test]
fn explain_agrees_with_check_ignore() -> TestResult {
	let dir = tempfile::tempdir()?;
	let root = dir.path();
	init(root)?;
	write(root, &[
		(".gitignore", b"# build\n*.log\n!keep.log\nbuild/\n/rooted.txt\nvendor\ndocs/*.tmp\n"),
		(".git/info/exclude", b"secret.env\n"),
		("src/.gitignore", b"*.tmp\n!important.tmp\ngen/\n"),
		("app.log", b""),
		("keep.log", b""),
		("src/deep/trace.log", b""),
		("src/deep/keep.log", b""),
		("build/out.bin", b""),
		("build/keep.log", b""),
		("src/build/x", b""),
		("vendor/lib/x.rs", b""),
		("rooted.txt", b""),
		("src/rooted.txt", b""),
		("src/a.tmp", b""),
		("src/important.tmp", b""),
		("a.tmp", b""),
		("docs/a.tmp", b""),
		("docs/deeper/a.tmp", b""),
		("src/gen/code.rs", b""),
		("secret.env", b""),
		("src/secret.env", b""),
		("notes.swp", b""),
		("src/main.rs", b""),
	])?;
	let repo = GitRepo::require(root)?;
	let mut excludes = repo.excludes()?;
	let paths = [
		"app.log",
		"keep.log",
		"src/deep/trace.log",
		"src/deep/keep.log",
		"build",
		"build/out.bin",
		"build/keep.log",
		"src/build",
		"src/build/x",
		"vendor/lib/x.rs",
		"rooted.txt",
		"src/rooted.txt",
		"src/a.tmp",
		"src/important.tmp",
		"a.tmp",
		"docs/a.tmp",
		"docs/deeper/a.tmp",
		"src/gen",
		"src/gen/code.rs",
		"secret.env",
		"src/secret.env",
		"notes.swp",
		"src/main.rs",
	];
	let global = root.join(".git/global-ignore");
	for path in paths {
		let is_dir = root.join(path).is_dir();
		let oracle = check_ignore(root, path);
		let ours = excludes.explain(path.as_bytes(), is_dir);
		match (oracle, ours) {
			(None, None) => {},
			(Some((source, line, pattern)), Some(decider)) => {
				assert_eq!(
					(decider.line, decider.pattern.as_str()),
					(line, pattern.as_str()),
					"{path}"
				);
				let shown = decider.source.expect("a file");
				if Path::new(&source) == global {
					assert!(
						decider
							.path
							.is_some_and(|ours| Path::new(&ours).ends_with("global-ignore"))
					);
				} else {
					assert_eq!(shown, source, "{path}");
				}
				assert_eq!(decider.negated, pattern.starts_with('!'), "{path}");
			},
			(oracle, ours) => panic!("{path}: git says {oracle:?}, we say {ours:?}"),
		}
	}
	Ok(())
}

#[test]
fn check_path_names_the_rule_and_this_file() -> TestResult {
	let dir = tempfile::tempdir()?;
	let root = dir.path();
	init(root)?;
	write(root, &[
		(".gitignore", b"/target/\n"),
		("web/.gitignore", b"dist/\n*.map\n!keep.map\n"),
		("web/.dockerignore", b"node_modules\n*.md\n!README.md\n"),
		("web/dist/app.js", b""),
		("web/a.map", b""),
		("web/keep.map", b""),
		("web/README.md", b""),
		("target/debug/x", b""),
	])?;
	let repo = GitRepo::require(root)?;
	let web = root.join("web/.gitignore");

	let verdict = repo.check_path(&web, Flavor::Ignore, "dist/app.js")?;
	assert!(verdict.exists);
	let decider = verdict.ignore.expect("ignored");
	assert_eq!((decider.source, decider.line, decider.pattern.as_str()), (None, 1, "dist/"));

	let verdict = repo.check_path(&web, Flavor::Ignore, "keep.map")?;
	let decider = verdict.ignore.expect("re-included");
	assert!(decider.negated);
	assert_eq!(decider.line, 3);

	let verdict = repo.check_path(&root.join(".gitignore"), Flavor::Ignore, "target/debug/x")?;
	assert_eq!(verdict.ignore.expect("ignored").pattern, "/target/");

	let verdict = repo.check_path(&root.join(".gitignore"), Flavor::Ignore, "web/a.map")?;
	let decider = verdict.ignore.expect("ignored");
	assert_eq!(decider.source.as_deref(), Some("web/.gitignore"));

	let verdict = repo.check_path(&root.join(".gitignore"), Flavor::Ignore, "missing.txt")?;
	assert!(!verdict.exists);
	assert_eq!(verdict.ignore, None);

	// A file git does not read answers with its own patterns.
	let docker = root.join("web/.dockerignore");
	let verdict = repo.check_path(&docker, Flavor::Ignore, "README.md")?;
	let decider = verdict.ignore.expect("re-included");
	assert_eq!((decider.source, decider.line, decider.negated), (None, 3, true));
	Ok(())
}

/// `git check-attr -a` on `path`: (attribute, state) pairs, sorted.
fn check_attr(root: &Path, path: &str) -> Vec<(String, State)> {
	let out = git(root, &["check-attr", "-a", path]).expect("git check-attr");
	let mut attrs: Vec<(String, State)> = out
		.lines()
		.filter_map(|line| {
			let mut parts = line.rsplitn(3, ": ");
			let value = parts.next()?;
			let name = parts.next()?;
			let state = match value {
				"set" => State::Set,
				"unset" => State::Unset,
				"unspecified" => State::Unspecified,
				value => State::Value(value.to_owned()),
			};
			Some((name.to_owned(), state))
		})
		.collect();
	attrs.sort_by(|a, b| a.0.cmp(&b.0));
	attrs
}

#[test]
fn check_path_attributes_agree_with_check_attr() -> TestResult {
	let dir = tempfile::tempdir()?;
	let root = dir.path();
	init(root)?;
	let pointer = b"version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";
	write(root, &[
		(
			".gitattributes",
			b"[attr]mine -diff whitespace=tab\n*.md text\n*.txt text eol=lf\n*.bin binary\n\
			  docs/*.md -text eol=crlf\n*.cfg mine\n*.psd filter=lfs diff=lfs merge=lfs -text\n",
		),
		("sub/.gitattributes", b"*.txt -text\n"),
		(".git/info/attributes", b"*.cfg diff=cfg\n"),
		("README.md", b"x"),
		("docs/guide.md", b"x"),
		("notes.txt", b"x"),
		("sub/notes.txt", b"x"),
		("data.bin", b"x"),
		("app.cfg", b"x"),
		("art.psd", b"x"),
		("pointer.dat", pointer),
	])?;
	git(root, &["add", "pointer.dat", "README.md"])?;
	let repo = GitRepo::require(root)?;
	let file = root.join(".gitattributes");
	for path in [
		"README.md",
		"docs/guide.md",
		"notes.txt",
		"sub/notes.txt",
		"data.bin",
		"app.cfg",
		"art.psd",
		"pointer.dat",
	] {
		let verdict = repo.check_path(&file, Flavor::Attributes, path)?;
		let ours: Vec<(String, State)> = verdict
			.attrs
			.iter()
			.map(|assigned| (assigned.name.clone(), assigned.state.clone()))
			.collect();
		assert_eq!(ours, check_attr(root, path), "{path}");
	}

	let verdict = repo.check_path(&file, Flavor::Attributes, "docs/guide.md")?;
	let text = verdict
		.attrs
		.iter()
		.find(|a| a.name == "text")
		.expect("text");
	assert_eq!((text.source.as_deref(), text.line, text.overrides), (None, 5, Some(2)));
	let eol = verdict.attrs.iter().find(|a| a.name == "eol").expect("eol");
	assert!(eol.no_effect, "eol under -text does nothing");

	let verdict = repo.check_path(&file, Flavor::Attributes, "sub/notes.txt")?;
	let text = verdict
		.attrs
		.iter()
		.find(|a| a.name == "text")
		.expect("text");
	assert_eq!((text.source.as_deref(), text.line), (Some("sub/.gitattributes"), 1));

	let verdict = repo.check_path(&file, Flavor::Attributes, "app.cfg")?;
	let diff = verdict
		.attrs
		.iter()
		.find(|a| a.name == "diff")
		.expect("diff");
	assert_eq!((diff.source.as_deref(), diff.line), (Some(".git/info/attributes"), 1));
	let whitespace = verdict
		.attrs
		.iter()
		.find(|a| a.name == "whitespace")
		.expect("from the macro");
	assert_eq!((whitespace.source.as_deref(), whitespace.line), (None, 6));

	assert!(
		repo
			.check_path(&file, Flavor::Attributes, "pointer.dat")?
			.pointer
	);
	assert!(
		!repo
			.check_path(&file, Flavor::Attributes, "README.md")?
			.pointer
	);
	Ok(())
}

#[test]
fn check_path_overrides_through_nested_macros() -> TestResult {
	let dir = tempfile::tempdir()?;
	let root = dir.path();
	init(root)?;
	// Each macro names itself 20 times.
	let looping = |name: &str| format!("[attr]{name}{}\n", format!(" {name}").repeat(20));
	let text = format!(
		"{}{}* text\n* loop\n* outer\n*.txt text\n",
		looping("loop"),
		looping("outer").replacen("[attr]outer", "[attr]outer -text", 1),
	);
	write(root, &[
		(".gitattributes", text.as_bytes()),
		("sub/.gitattributes", b"* outer\n*.txt text\n"),
		("notes.txt", b"x"),
		("notes.md", b"x"),
		("sub/notes.txt", b"x"),
	])?;
	let repo = GitRepo::require(root)?;
	let file = root.join(".gitattributes");
	// `loop` assigns no `text`, so line 4 is never the one overridden.
	for (path, line, overrides) in [("notes.txt", 6, 5), ("notes.md", 5, 3), ("sub/notes.txt", 2, 1)]
	{
		let verdict = repo.check_path(&file, Flavor::Attributes, path)?;
		let ours: Vec<(String, State)> = verdict
			.attrs
			.iter()
			.map(|assigned| (assigned.name.clone(), assigned.state.clone()))
			.collect();
		assert_eq!(ours, check_attr(root, path), "{path}");
		let text = verdict
			.attrs
			.iter()
			.find(|a| a.name == "text")
			.expect("text");
		assert_eq!((text.line, text.overrides), (line, Some(overrides)), "{path}");
	}
	Ok(())
}

/// A small repository for the census: (repo dir, `.gitignore` path).
fn census_fixture() -> std::result::Result<tempfile::TempDir, Box<dyn std::error::Error>> {
	let dir = tempfile::tempdir()?;
	let root = dir.path();
	init(root)?;
	write(root, &[
		(".gitignore", b"# Build\n/target/\n*.log\n!keep.log\n.env\n"),
		("target/debug/a.bin", &[0; 100]),
		("target/b", &[0; 50]),
		("x.log", &[0; 10]),
		("sub/y.log", &[0; 5]),
		("keep.log", &[0; 3]),
		(".env", b"SECRET=1\n"),
		("src/main.rs", b"fn main() {}\n"),
		("src/new.rs", b""),
		(".DS_Store", b""),
		("src/.DS_Store", b""),
		("coverage/lcov.info", b""),
		("coverage/html/index.html", b""),
		("web/.gitignore", b"dist/\n"),
		("web/dist/app.js", &[0; 7]),
		("web/index.html", b""),
	])?;
	git(root, &["add", ".gitignore", "src/main.rs", "web/index.html", "web/.gitignore"])?;
	git(root, &["add", "-f", ".env"])?;
	Ok(dir)
}

#[test]
fn census_counts_rules_tracked_files_and_suggestions() -> TestResult {
	let dir = census_fixture()?;
	let root = dir.path();
	let repo = GitRepo::require(root)?;
	let file = root.join(".gitignore");
	let text = fs::read_to_string(&file)?;
	let cancel = AtomicBool::new(false);
	let facts = repo.census(&file, &text, Flavor::Ignore, 7, &cancel, Duration::from_secs(30))?;
	assert_eq!(facts.generation, 7);
	assert!(!facts.standalone);
	assert_eq!(facts.rules.len(), 4);

	let target = &facts.rules[0];
	assert_eq!((target.folders, target.files, target.bytes, target.partial), (1, 2, 150, false));
	assert_eq!(target.top, vec![("target".to_owned(), 150, true)]);

	let logs = &facts.rules[1];
	assert_eq!((logs.files, logs.bytes), (2, 15));
	assert_eq!(logs.top[0], ("x.log".to_owned(), 10, false));

	let keep = &facts.rules[2];
	assert_eq!((keep.files, keep.bytes), (1, 3), "what the re-include keeps");

	let env = &facts.rules[3];
	assert_eq!(env.files, 0, "a tracked file is not ignored");
	assert_eq!(env.tracked, vec![".env".to_owned()]);

	let labels: Vec<(&str, bool)> = facts
		.sources
		.iter()
		.map(|source| (source.label.as_str(), source.this))
		.collect();
	assert_eq!(&labels[..2], &[("web/.gitignore", false), (".gitignore", true)]);
	assert!(facts.sources.iter().any(|source| source.global));

	assert_eq!(facts.untracked, vec![
		Suggestion { pattern: ".DS_Store".to_owned(), count: 2 },
		Suggestion { pattern: "coverage/".to_owned(), count: 2 },
	]);

	// The text measured, not the file on disk.
	let edited = "/target/\n/web/\n";
	let facts = repo.census(&file, edited, Flavor::Ignore, 8, &cancel, Duration::from_secs(30))?;
	assert_eq!(facts.rules[1].folders, 1);
	assert_eq!(facts.rules[1].tracked, vec![
		"web/.gitignore".to_owned(),
		"web/index.html".to_owned()
	]);
	Ok(())
}

#[test]
fn census_is_partial_past_its_budget_and_stops_when_cancelled() -> TestResult {
	let dir = census_fixture()?;
	let root = dir.path();
	let repo = GitRepo::require(root)?;
	let file = root.join(".gitignore");
	let text = fs::read_to_string(&file)?;

	let facts =
		repo.census(&file, &text, Flavor::Ignore, 1, &AtomicBool::new(false), Duration::ZERO)?;
	assert!(facts.rules.iter().all(|rule| rule.partial));

	let facts = repo.census(
		&file,
		&text,
		Flavor::Ignore,
		2,
		&AtomicBool::new(true),
		Duration::from_secs(30),
	)?;
	assert!(
		facts
			.rules
			.iter()
			.all(|rule| rule.partial && rule.files == 0)
	);
	Ok(())
}

#[test]
fn attributes_census_finds_large_files_outside_lfs() -> TestResult {
	let dir = tempfile::tempdir()?;
	let root = dir.path();
	init(root)?;
	let big = vec![0; 6 * 1024 * 1024];
	write(root, &[
		(".gitattributes", b"*.psd filter=lfs diff=lfs merge=lfs -text\n*.txt text\n"),
		(".gitignore", b"ignored/\n"),
		("art.psd", &big),
		("video.mov", &big),
		("ignored/huge.mov", &big),
		("a.txt", b"abc"),
		("docs/b.txt", b"de"),
	])?;
	git(root, &["config", "filter.lfs.process", "git-lfs filter-process"])?;
	let repo = GitRepo::require(root)?;
	let file = root.join(".gitattributes");
	let text = fs::read_to_string(&file)?;
	let facts = repo.census(
		&file,
		&text,
		Flavor::Attributes,
		3,
		&AtomicBool::new(false),
		Duration::from_secs(30),
	)?;
	assert_eq!((facts.rules[0].files, facts.rules[0].bytes), (1, big.len() as u64));
	assert_eq!((facts.rules[1].files, facts.rules[1].bytes), (2, 5));
	assert_eq!(facts.large.len(), 1, "{:?}", facts.large);
	assert_eq!((facts.large[0].pattern.as_str(), facts.large[0].files), ("*.mov", 1));
	assert!(facts.lfs, "the repository's configuration names the LFS filter");

	// Without the LFS rule in the text the PSD is large too.
	let facts = repo.census(
		&file,
		"*.txt text\n",
		Flavor::Attributes,
		4,
		&AtomicBool::new(false),
		Duration::from_secs(30),
	)?;
	assert_eq!(facts.large.len(), 2);

	// The repository's own config wins over the machine's: emptied, the
	// filter is not set up.
	git(root, &["config", "filter.lfs.process", ""])?;
	git(root, &["config", "filter.lfs.clean", ""])?;
	let repo = GitRepo::require(root)?;
	let facts = repo.census(
		&file,
		&text,
		Flavor::Attributes,
		5,
		&AtomicBool::new(false),
		Duration::from_secs(30),
	)?;
	assert!(!facts.lfs);
	Ok(())
}

#[test]
fn attributes_census_expands_macros_as_check_attr() -> TestResult {
	let dir = tempfile::tempdir()?;
	let root = dir.path();
	init(root)?;
	// Expanding every mention would take 20^8 steps: `loop` names itself, each
	// `level` the next one.
	let mut text = format!("[attr]loop{}\n", " loop".repeat(20));
	text.extend((0..10).map(|level| {
		let next = format!(" level{}", level + 1).repeat(20);
		format!("[attr]level{level}{next}\n")
	}));
	text += "\
[attr]level10 filter=lfs
[attr]lfs -filter
[attr]lfs filter=lfs
[attr]plain -filter
[attr]ping filter=lfs pong
[attr]pong -filter ping
*.loop filter=lfs loop
*.levels level0
*.plain lfs plain
*.lfs plain lfs
*.again lfs plain lfs
*.cycle ping
*.off lfs -lfs
*.direct lfs filter=other
";
	write(root, &[(".gitattributes", text.as_bytes())])?;
	let names = ["loop", "levels", "plain", "lfs", "again", "cycle", "off", "direct"];
	for name in names {
		fs::File::create(root.join(format!("big.{name}")))?.set_len(6 * 1024 * 1024)?;
	}
	let facts = GitRepo::require(root)?.census(
		&root.join(".gitattributes"),
		&text,
		Flavor::Attributes,
		1,
		&AtomicBool::new(false),
		Duration::from_secs(30),
	)?;
	let lfs = ("filter".to_owned(), State::Value("lfs".to_owned()));
	for name in names {
		let covered = !facts
			.large
			.iter()
			.any(|large| large.pattern == format!("*.{name}"));
		let expected = check_attr(root, &format!("big.{name}")).contains(&lfs);
		assert_eq!(covered, expected, "{name}");
	}
	Ok(())
}

#[test]
fn standalone_census_matches_its_own_patterns() -> TestResult {
	let dir = tempfile::tempdir()?;
	let root = dir.path();
	write(root, &[
		(".dockerignore", b"node_modules/\n*.md\n!README.md\n"),
		("node_modules/a/index.js", &[0; 20]),
		("node_modules/b.js", &[0; 4]),
		("CHANGELOG.md", &[0; 9]),
		("README.md", &[0; 2]),
		("docs/guide.md", &[0; 1]),
	])?;
	let file = root.join(".dockerignore");
	let text = fs::read_to_string(&file)?;
	let facts = census_standalone(
		&file,
		&text,
		Flavor::Ignore,
		5,
		&AtomicBool::new(false),
		Duration::from_secs(30),
	);
	assert!(facts.standalone);
	assert_eq!(facts.generation, 5);
	assert_eq!((facts.rules[0].folders, facts.rules[0].files, facts.rules[0].bytes), (1, 2, 24));
	assert_eq!((facts.rules[1].files, facts.rules[1].bytes), (2, 10));
	assert_eq!(facts.rules[2].files, 1);
	assert_eq!(facts.sources.len(), 1);
	assert!(facts.untracked.is_empty());
	Ok(())
}
