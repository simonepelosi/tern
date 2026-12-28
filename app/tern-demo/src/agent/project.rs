//! The sample project as the scripts change it: Python and Markdown text in,
//! the changed text out. What the user changed meanwhile is kept, and `None`
//! says a script's line is gone.

use std::{
	fmt::Write as _,
	ops::Range,
	path::{Path, PathBuf},
};

/// The program, below the project.
pub(super) const GREET: &str = "src/greet.py";
/// Its tests.
pub(super) const TESTS: &str = "tests/test_greet.py";
/// Its README.
pub(super) const README: &str = "README.md";

/// Most files [`Project::files`] lists.
const MAX_FILES: usize = 200;

/// Where the scripts work.
pub(super) struct Project {
	/// The project's directory.
	pub(super) root: PathBuf,
	/// The directory the agent was started in.
	cwd:             PathBuf,
	/// The home directory.
	home:            PathBuf,
}

impl Project {
	/// The project of `cwd`: the closest directory up to `home` that holds
	/// the sample program, the sample project from the home itself, else
	/// `cwd`.
	pub(super) fn of(cwd: &Path, home: &Path) -> Self {
		let sample = || cwd == home && home.join("hello-tern").is_dir();
		let root = cwd
			.ancestors()
			.take_while(|dir| dir.starts_with(home))
			.find(|dir| dir.join(GREET).is_file())
			.map(Path::to_path_buf)
			.or_else(|| sample().then(|| home.join("hello-tern")))
			.unwrap_or_else(|| cwd.to_path_buf());
		Self { root, cwd: cwd.to_path_buf(), home: home.to_path_buf() }
	}

	/// The text of file `path` below the project.
	pub(super) fn read(&self, path: &str) -> Option<String> {
		std::fs::read_to_string(self.root.join(path)).ok()
	}

	/// `path` below the project as the user would type it.
	pub(super) fn shown(&self, path: &str) -> String {
		let full = self.root.join(path);
		if let Ok(below) = full.strip_prefix(&self.cwd) {
			below.display().to_string()
		} else if let Ok(below) = full.strip_prefix(&self.home) {
			format!("~/{}", below.display())
		} else {
			full.display().to_string()
		}
	}

	/// The command line that runs the project's script `path`.
	pub(super) fn command(&self, path: &str) -> String {
		if self.root == self.cwd {
			return format!("python3 {path}");
		}
		let root = self.shown("");
		format!("cd {} && python3 {path}", root.trim_end_matches('/'))
	}

	/// The project's name.
	pub(super) fn name(&self) -> String {
		self
			.root
			.file_name()
			.map_or_default(|name| name.to_string_lossy().into_owned())
	}

	/// Its files, sorted, without hidden ones.
	pub(super) fn files(&self) -> Vec<String> {
		files_below(&self.root)
	}
}

/// The files below `root`, sorted, without hidden ones.
pub(super) fn files_below(root: &Path) -> Vec<String> {
	let mut files = Vec::new();
	let mut dirs = vec![root.to_path_buf()];
	while let Some(dir) = dirs.pop() {
		for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
			let path = entry.path();
			let name = entry.file_name();
			let hidden = name.to_string_lossy().starts_with(['.', '_']);
			// Links are not followed: one could lead back up.
			match entry.file_type() {
				_ if hidden || files.len() >= MAX_FILES => {},
				Ok(kind) if kind.is_dir() => dirs.push(path),
				Ok(kind) if kind.is_file() => {
					if let Ok(below) = path.strip_prefix(root) {
						files.push(below.to_string_lossy().into_owned());
					}
				},
				_ => {},
			}
		}
	}
	files.sort_unstable();
	files
}

/// The program, greeting with `greeting`.
pub(super) fn program(greeting: &str) -> String {
	format!(
		"def greet(name: str) -> str:\n    return f\"{greeting}, {{name}}!\"\n\n\nif __name__ == \
		 \"__main__\":\n    print(greet(\"Tern\"))\n"
	)
}

/// Where `greet` says its greeting in `source`: the text up to the name.
fn greeting_at(source: &str) -> Option<Range<usize>> {
	const RETURN: &str = "return f\"";
	let def = source.find("def greet(")?;
	let start = def + source[def..].find(RETURN)? + RETURN.len();
	let line = source[start..].lines().next()?;
	let text = line[..line.find('{')?].trim_end_matches([',', ' ']);
	(!text.is_empty()).then(|| start..start + text.len())
}

/// What `greet` in `source` says before the name.
pub(super) fn greeting(source: &str) -> Option<&str> {
	Some(&source[greeting_at(source)?])
}

/// `source` with `greet` saying `greeting`.
pub(super) fn with_greeting(source: &str, greeting: &str) -> Option<String> {
	let mut changed = source.to_owned();
	changed.replace_range(greeting_at(source)?, greeting);
	Some(changed)
}

/// Whether `greet` in `source` greets a blank name as a friend.
pub(super) fn greets_blank(source: &str) -> bool {
	source.contains("or \"friend\"")
}

/// `source` with `greet` greeting a blank name as a friend.
pub(super) fn with_blank(source: &str) -> Option<String> {
	let greeting = greeting(source)?;
	let line = format!("    return f\"{greeting}, {{name}}!\"\n");
	source.contains(&line).then(|| {
		source.replacen(
			&line,
			&format!("    who = name.strip() or \"friend\"\n    return f\"{greeting}, {{who}}!\"\n"),
			1,
		)
	})
}

/// A test of `greet`: its name, the name it greets, and who is greeted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Case {
	/// The test function.
	pub(super) name: &'static str,
	/// What it is called with.
	arg:             &'static str,
	/// The name in what comes back.
	who:             &'static str,
	/// What it checks, for a sentence.
	pub(super) what: &'static str,
}

/// The everyday case.
const BY_NAME: Case =
	Case { name: "test_greets_by_name", arg: "Tern", who: "Tern", what: "a plain name" };
/// A name with a space in it.
const FULL_NAME: Case = Case {
	name: "test_keeps_a_full_name",
	arg:  "Ada Lovelace",
	who:  "Ada Lovelace",
	what: "a first and last name",
};
/// No name at all.
pub(super) const BLANK: Case = Case {
	name: "test_greets_a_blank_name_as_friend",
	arg:  "  ",
	who:  "friend",
	what: "a blank name",
};

impl Case {
	/// Whether the test file `tests` has it.
	pub(super) fn is_in(&self, tests: &str) -> bool {
		tests.contains(&format!("def {}(", self.name))
	}

	/// The test function for a `greet` that says `greeting`.
	fn code(&self, greeting: &str) -> String {
		let Self { name, arg, who, .. } = self;
		format!("def {name}():\n    assert greet(\"{arg}\") == \"{greeting}, {who}!\"\n")
	}
}

/// The next test to write for `source`, tested so far by `tests`.
pub(super) fn next_case(source: &str, tests: &str) -> Option<Case> {
	[BY_NAME, FULL_NAME, BLANK]
		.into_iter()
		.filter(|case| *case != BLANK || greets_blank(source))
		.find(|case| !case.is_in(tests))
}

/// A line that starts the part of a test file that runs its tests.
const MAIN: &str = "if __name__ == \"__main__\":\n";

/// `tests` (`None`: no file yet) with `case` for a `greet` that says
/// `greeting`.
pub(super) fn with_case(tests: Option<&str>, case: Case, greeting: &str) -> Option<String> {
	let Case { name, .. } = case;
	let code = case.code(greeting);
	let Some(tests) = tests.filter(|text| !text.trim().is_empty()) else {
		return Some(format!(
			"\"\"\"Tests for src/greet.py. Run them with: python3 {TESTS}\"\"\"\n\nimport \
			 sys\n\nsys.path.insert(0, \"src\")\n\nfrom greet import greet\n\n\n{code}\n\n{MAIN}    \
			 {name}()\n    print(\"1 passed\")\n"
		));
	};
	let main = tests.find(MAIN)?;
	let report = main + tests[main..].rfind("    print(\"")?;
	let count = tests[..main].matches("\ndef test_").count() + 1;
	let after = tests[report..]
		.find('\n')
		.map_or("", |end| &tests[report + end + 1..]);
	Some(format!(
		"{}{code}\n\n{}    {name}()\n    print(\"{count} passed\")\n{after}",
		&tests[..main],
		&tests[main..report],
	))
}

/// `tests` expecting `greeting` where they expect another one; `None` when
/// they already do.
pub(super) fn expecting(tests: &str, greeting: &str) -> Option<String> {
	let mut changed = String::with_capacity(tests.len());
	for line in tests.split_inclusive('\n') {
		let old = line
			.contains("assert greet(")
			.then_some(line)
			.and_then(|line| {
				const SAYS: &str = "== \"";
				let start = line.find(SAYS)? + SAYS.len();
				let len = line[start..].rfind(", ")?;
				Some(start..start + len)
			});
		match old {
			Some(old) => {
				changed.push_str(&line[..old.start]);
				changed.push_str(greeting);
				changed.push_str(&line[old.end..]);
			},
			None => changed.push_str(line),
		}
	}
	(changed != tests).then_some(changed)
}

/// Something to build from a plan.
pub(super) struct Feature {
	/// What the plan is called.
	pub(super) title: &'static str,
	/// The function it adds.
	pub(super) name:  &'static str,
	/// Why, for the plan.
	pub(super) why:   &'static str,
	/// What the function does, for the plan and the README.
	pub(super) does:  &'static str,
	/// The function.
	code:             &'static str,
	/// The body of its test.
	checks:           &'static str,
}

/// What the agent can plan, in order.
const FEATURES: [Feature; 2] = [
	Feature {
		title:  "Greet by the time of day",
		name:   "part_of_day",
		why:    "`greet` says the same thing at breakfast and at midnight. A small function that \
		         turns an hour into a greeting is easy to test, because it never reads the clock.",
		does:   "turns an hour (0 to 23) into “Good morning”, “Good afternoon” or “Good evening”",
		code:   "def part_of_day(hour: int) -> str:\n    if hour < 12:\n        return \"Good \
		         morning\"\n    if hour < 18:\n        return \"Good afternoon\"\n    return \"Good \
		         evening\"\n",
		checks: "    assert part_of_day(8) == \"Good morning\"\n    assert part_of_day(12) == \
		         \"Good afternoon\"\n    assert part_of_day(18) == \"Good evening\"\n",
	},
	Feature {
		title:  "Greet several people at once",
		name:   "greet_all",
		why:    "`greet` takes one name. A guest list needs a line per person, and the callers \
		         should not have to write that loop themselves.",
		does:   "greets every name of a list, one line each",
		code:   "def greet_all(names: list) -> str:\n    return \"\\n\".join([greet(name) for name \
		         in names])\n",
		checks: "    lines = greet_all([\"Ada\", \"Grace\"]).split(\"\\n\")\n    assert len(lines) \
		         == 2\n    assert \"Ada\" in lines[0]\n    assert \"Grace\" in lines[1]\n",
	},
];

/// The next feature `source` lacks.
pub(super) fn next_feature(source: &str) -> Option<&'static Feature> {
	FEATURES
		.iter()
		.find(|feature| !source.contains(&format!("def {}(", feature.name)))
}

impl Feature {
	/// The file of its test.
	pub(super) fn test_path(&self) -> String {
		format!("tests/test_{}.py", self.name)
	}

	/// `source` with its function.
	pub(super) fn added_to(&self, source: &str) -> String {
		match source.find(MAIN) {
			Some(main) => {
				format!("{}{}\n\n{}", &source[..main], self.code, &source[main..])
			},
			None => format!("{}\n\n\n{}", source.trim_end(), self.code),
		}
	}

	/// Its test file.
	pub(super) fn test(&self) -> String {
		let Self { name, checks, .. } = self;
		format!(
			"import sys\n\nsys.path.insert(0, \"src\")\n\nfrom greet import {name}\n\n\ndef \
			 test_{name}():\n{checks}\n\n{MAIN}    test_{name}()\n    print(\"1 passed\")\n"
		)
	}

	/// `readme` with a line about it.
	pub(super) fn noted_in(&self, readme: &str) -> String {
		format!("{}\n\n`{}` {}.\n", readme.trim_end(), self.name, self.does)
	}
}

/// The next section `readme` lacks, heading and body; `None` when it has
/// them all.
pub(super) fn next_section(
	readme: &str,
	source: Option<&str>,
	files: &[String],
) -> Option<(&'static str, String)> {
	let running = || {
		let mut body = format!("```sh\npython3 {GREET}\n```\n");
		if let Some(greeting) = source.and_then(greeting)
			&& source.is_some_and(|source| source.contains("print(greet(\"Tern\"))"))
		{
			let _ = write!(body, "\nIt prints `{greeting}, Tern!`.\n");
		}
		("Running it", body)
	};
	let testing = || {
		let body = format!(
			"```sh\npython3 {TESTS}\n```\n\nThe tests are plain asserts, so there is nothing to \
			 install.\n"
		);
		("Testing", body)
	};
	let layout = || {
		let mut body = String::new();
		for file in files.iter().filter(|file| *file != README) {
			let _ = writeln!(body, "- `{file}`");
		}
		("Files", body)
	};
	let has = |heading: &str| {
		readme.lines().any(|line| {
			line
				.trim_start_matches('#')
				.trim()
				.eq_ignore_ascii_case(heading)
		})
	};
	let mut sections = Vec::with_capacity(3);
	if source.is_some() {
		sections.push(running());
	}
	if files.iter().any(|file| file == TESTS) {
		sections.push(testing());
	}
	if files.iter().any(|file| file != README) {
		sections.push(layout());
	}
	sections.into_iter().find(|(heading, _)| !has(heading))
}

/// `readme` (blank: named `name`) with section `heading`.
pub(super) fn with_section(readme: &str, name: &str, heading: &str, body: &str) -> String {
	let start = if readme.trim().is_empty() {
		format!("# {name}")
	} else {
		readme.trim_end().to_owned()
	};
	format!("{start}\n\n## {heading}\n\n{body}")
}

/// The functions `source` defines at its top level.
pub(super) fn functions(source: &str) -> Vec<&str> {
	source
		.lines()
		.filter_map(|line| line.strip_prefix("def ")?.split('(').next())
		.collect()
}

/// The first paragraph of `readme` under its title.
pub(super) fn first_paragraph(readme: &str) -> Option<&str> {
	readme
		.split("\n\n")
		.map(str::trim)
		.find(|text| !text.is_empty() && !text.starts_with(['#', '-', '`', '|']))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_changed_greeting_breaks_its_tests_until_they_expect_it() {
		let source = program("Hello");
		let first = next_case(&source, "").unwrap();
		let tests = with_case(None, first, "Hello").unwrap();
		let second = next_case(&source, &tests).unwrap();
		let tests = with_case(Some(&tests), second, "Hello").unwrap();
		assert_eq!(tests.matches("Hello, ").count(), 2);
		assert!(tests.contains("print(\"2 passed\")") && !tests.contains("1 passed"));
		assert_eq!(next_case(&source, &tests), None, "a blank name is not handled yet");

		let source = with_greeting(&source, "Good day").unwrap();
		assert_eq!(greeting(&source), Some("Good day"));
		let tests = expecting(&tests, "Good day").unwrap();
		assert_eq!(tests.matches("== \"Good day, ").count(), 2);
		assert_eq!(expecting(&tests, "Good day"), None);

		let source = with_blank(&source).unwrap();
		assert!(greets_blank(&source));
		assert_eq!(greeting(&source), Some("Good day"), "still found with the blank name handled");
		assert_eq!(next_case(&source, &tests), Some(BLANK));
	}

	#[test]
	fn a_rewritten_program_is_left_alone() {
		for source in ["", "print('hi')\n", "def greet(name):\n    return 'Hi ' + name\n"] {
			assert_eq!(with_greeting(source, "Hey"), None, "{source}");
			assert_eq!(with_blank(source), None, "{source}");
		}
	}

	#[test]
	fn features_and_sections_are_added_once_and_keep_the_rest() {
		let mut source = program("Hello");
		while let Some(feature) = next_feature(&source) {
			source = feature.added_to(&source);
		}
		assert_eq!(functions(&source), ["greet", "part_of_day", "greet_all"]);
		assert!(source.ends_with("print(greet(\"Tern\"))\n"), "the program still ends the file");

		let files = [GREET, README, TESTS].map(String::from);
		let mut readme = String::from("# hello\n\nMine.\n");
		let mut headings = Vec::new();
		while let Some((heading, body)) = next_section(&readme, Some(&source), &files) {
			headings.push(heading);
			readme = with_section(&readme, "hello", heading, &body);
		}
		assert_eq!(headings, ["Running it", "Testing", "Files"]);
		assert!(readme.starts_with("# hello\n\nMine.\n"));
		assert!(readme.contains("It prints `Hello, Tern!`."));
	}

	#[test]
	fn the_project_is_found_from_inside_and_from_the_home() {
		let dir = tempfile::tempdir().unwrap();
		let home = dir.path();
		std::fs::create_dir_all(home.join("hello-tern/src")).unwrap();
		std::fs::create_dir_all(home.join("notes")).unwrap();
		std::fs::write(home.join("hello-tern").join(GREET), program("Hello")).unwrap();
		let at = |cwd: &str| Project::of(&home.join(cwd), home);
		let inside = at("hello-tern/src");
		assert_eq!(inside.shown(README), "~/hello-tern/README.md");
		assert_eq!(inside.command(GREET), "cd ~/hello-tern && python3 src/greet.py");
		assert_eq!(at("hello-tern").command(GREET), "python3 src/greet.py");
		let from_home = Project::of(home, home);
		assert_eq!(from_home.command(GREET), "cd hello-tern && python3 src/greet.py");
		assert_eq!(at("notes").root, home.join("notes"), "another folder keeps its own files");
	}
}
