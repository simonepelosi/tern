//! The sample files a new machine's home holds: `hello-tern`, a small
//! project with some weeks of history by two people, and its `origin`, a
//! bare repository beside it.

use std::{io, path::Path};

/// Who made a commit: a name and an address.
type Person = (&'static str, &'static str);

/// Whose computer this is.
const DEMO: Person = ("Demo", "demo@tern.example");

/// The other one on the project.
const ADA: Person = ("Ada Park", "ada@tern.example");

const README: &str = "# hello-tern\n\nA small sample project on the demo computer.\n\n- \
                      `src/greet.py` says hello.\n- Change anything: this computer lives inside \
                      the app.\n";

const GREET: &str = "def greet(name: str) -> str:\n    return f\"Hello, {name}!\"\n\n\nif \
                     __name__ == \"__main__\":\n    print(greet(\"Tern\"))\n";

const GREET_ALL: &str = "def greet(name: str) -> str:\n    return f\"Hello, {name}!\"\n\n\ndef \
                         greet_all(names: list[str]) -> list[str]:\n    return [greet(name) for \
                         name in names]\n\n\nif __name__ == \"__main__\":\n    \
                         print(greet(\"Tern\"))\n";

const GREET_ARGS: &str = "import sys\n\n\ndef greet(name: str) -> str:\n    return f\"Hello, \
                          {name}!\"\n\n\ndef greet_all(names: list[str]) -> list[str]:\n    \
                          return [greet(name) for name in names]\n\n\nif __name__ == \
                          \"__main__\":\n    names = sys.argv[1:] or [\"Tern\"]\n    for line in \
                          greet_all(names):\n        print(line)\n";

const GREET_LANGUAGES: &str =
	"import sys\n\nfrom languages import HELLO\n\n\ndef greet(name: str, language: str = \"en\") \
	 -> str:\n    if language != \"en\":\n        return HELLO[language] + \", \" + name + \"!\"\n    \
	 return f\"Hello, {name}!\"\n\n\ndef greet_all(names: list[str]) -> list[str]:\n    return \
	 [greet(name) for name in names]\n\n\nif __name__ == \"__main__\":\n    names = sys.argv[1:] \
	 or [\"Tern\"]\n    for line in greet_all(names):\n        print(line)\n";

const LANGUAGES: &str =
	"HELLO = {\n    \"de\": \"Hallo\",\n    \"es\": \"Hola\",\n    \"tr\": \"Merhaba\",\n}\n";

const TEST_GREET: &str = r#"import sys

sys.path.insert(0, "src")

from greet import greet, greet_all


def test_greet():
    assert greet("Ada") == "Hello, Ada!"


def test_greet_all():
    assert greet_all(["Ada", "Tern"]) == [greet("Ada"), greet("Tern")]


if __name__ == "__main__":
    test_greet()
    test_greet_all()
    print("2 passed")
"#;

const FAREWELL: &str = "def farewell(name: str) -> str:\n    return f\"Goodbye, {name}!\"\n";

const TEST_FAREWELL: &str = "from farewell import farewell\n\n\ndef test_farewell():\n    assert \
                             farewell(\"Ada\") == \"Goodbye, Ada!\"\n";

const COLORS: &str = "GREEN = \"\\033[32m\"\nRESET = \"\\033[0m\"\n\n\ndef green(text: str) -> \
                      str:\n    return f\"{GREEN}{text}{RESET}\"\n";

const COLORS_ENV: &str = "import os\n\nGREEN = \"\\033[32m\"\nRESET = \"\\033[0m\"\n\n\ndef \
                          green(text: str) -> str:\n    if \"NO_COLOR\" in os.environ:\n        \
                          return text\n    return f\"{GREEN}{text}{RESET}\"\n";

/// The project being made.
struct Project<'a> {
	home: &'a Path,
	/// Now, in seconds.
	now:  i64,
}

impl Project<'_> {
	/// Runs `git <args>` in `dir` of the home, `days` ago.
	fn git_in(&self, dir: &str, who: Person, days: i64, args: &[&str]) -> io::Result<()> {
		let date = format!("@{} +0000", self.now - days * 86_400);
		let home = self.home.to_string_lossy();
		let output = stencil_git::builtin::run_env(&self.home.join(dir), args, None, &[
			("HOME", &home),
			("GIT_AUTHOR_NAME", who.0),
			("GIT_AUTHOR_EMAIL", who.1),
			("GIT_AUTHOR_DATE", &date),
			("GIT_COMMITTER_NAME", who.0),
			("GIT_COMMITTER_EMAIL", who.1),
			("GIT_COMMITTER_DATE", &date),
		]);
		if output.code == 0 {
			Ok(())
		} else {
			let why = String::from_utf8_lossy(&output.stderr);
			Err(io::Error::other(format!("git {}: {}", args.join(" "), why.trim())))
		}
	}

	fn git(&self, args: &[&str]) -> io::Result<()> {
		self.git_in("hello-tern", DEMO, 0, args)
	}

	fn write(&self, path: &str, text: &str) -> io::Result<()> {
		let path = self.home.join("hello-tern").join(path);
		if let Some(dir) = path.parent() {
			std::fs::create_dir_all(dir)?;
		}
		std::fs::write(path, text)
	}

	/// Commits `files` as `who`, `days` ago.
	fn commit(
		&self,
		who: Person,
		days: i64,
		message: &str,
		files: &[(&str, &str)],
	) -> io::Result<()> {
		for (path, text) in files {
			self.write(path, text)?;
		}
		self.git(&["add", "-A"])?;
		self.git_in("hello-tern", who, days, &["commit", "-q", "-m", message])
	}
}

/// Fills `home` with the sample files.
///
/// # Errors
/// When a file cannot be written.
pub(crate) fn fill(home: &Path) -> io::Result<()> {
	std::fs::write(
		home.join(".gitconfig"),
		"[user]\n\tname = Demo\n\temail = demo@tern.example\n[init]\n\tdefaultBranch = main\n",
	)?;
	let project = Project { home, now: stencil_time::clock::now().as_second() };
	project.git_in("", DEMO, 25, &["init", "-q", "--bare", "hello-tern.git"])?;
	project.git_in("", DEMO, 25, &["init", "-q", "hello-tern"])?;
	// Relative: the app's files move when it is updated.
	project.git(&["remote", "add", "origin", "../hello-tern.git"])?;
	project
		.commit(DEMO, 24, "Start hello-tern", &[("README.md", README), ("src/greet.py", GREET)])?;
	let readme = format!("{README}\nRun it with `python3 src/greet.py`.\n");
	project.commit(ADA, 23, "Say how to run it", &[("README.md", &readme)])?;
	project.commit(DEMO, 21, "Greet more than one person", &[("src/greet.py", GREET_ALL)])?;
	project.commit(ADA, 20, "Ignore Python caches", &[(".gitignore", "__pycache__/\n*.pyc\n")])?;
	project.commit(DEMO, 18, "Test the greetings", &[("tests/test_greet.py", TEST_GREET)])?;
	project.git(&["tag", "v0.1"])?;

	project.git(&["switch", "-q", "-c", "farewell"])?;
	project.commit(ADA, 16, "Add a farewell", &[("src/farewell.py", FAREWELL)])?;
	project.commit(ADA, 15, "Test the farewell", &[("tests/test_farewell.py", TEST_FAREWELL)])?;
	project.git(&["switch", "-q", "main"])?;
	project
		.commit(DEMO, 14, "Read the names from the command line", &[("src/greet.py", GREET_ARGS)])?;
	project.git_in("hello-tern", DEMO, 13, &["merge", "-q", "--no-edit", "farewell"])?;
	project.commit(ADA, 10, "List the languages", &[("src/languages.py", LANGUAGES)])?;
	project.commit(DEMO, 8, "Greet in other languages", &[("src/greet.py", GREET_LANGUAGES)])?;
	project.git_in("hello-tern", DEMO, 8, &["tag", "-a", "-m", "Languages", "v0.2"])?;
	project.git(&["push", "-q", "-u", "origin", "main"])?;
	project.git(&["push", "-q", "--tags", "origin"])?;

	// An open branch, one commit behind what was pushed: something to pull.
	project.git(&["switch", "-q", "-c", "colors"])?;
	project.commit(ADA, 4, "Color the greeting", &[("src/colors.py", COLORS)])?;
	project.commit(ADA, 3, "Leave colors out for NO_COLOR", &[("src/colors.py", COLORS_ENV)])?;
	project.git(&["push", "-q", "-u", "origin", "colors"])?;
	project.git(&["reset", "-q", "--hard", "HEAD~1"])?;

	// A commit nobody else has: something to push.
	project.git(&["switch", "-q", "main"])?;
	let listed = format!("{readme}\nIt speaks English, German, Spanish and Turkish.\n");
	project.commit(DEMO, 1, "Name the languages in the README", &[("README.md", &listed)])?;

	project.write("src/languages.py", &LANGUAGES.replace('}', "    \"fr\": \"Bonjour\",\n}"))?;
	project.git(&["stash", "push", "-q", "-m", "Try French"])?;

	project.write("src/farewell.py", &FAREWELL.replace("Goodbye", "See you soon"))?;
	project.write("notes.txt", "Ideas:\n- greet by time of day\n- more languages\n")
}
