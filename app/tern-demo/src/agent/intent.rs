//! What a prompt asks for, read from its words.

/// Something the agent has a script for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Intent {
	/// Change what `greet` says.
	Greeting,
	/// Add a test.
	AddTest,
	/// Run the tests.
	RunTests,
	/// Make a failing test pass.
	FixTest,
	/// Run the program.
	Run,
	/// Say what the project is.
	Explain,
	/// Write a README section.
	Readme,
	/// Plan a feature, then build it.
	Plan,
	/// Ask the user something.
	Ask,
	/// Two subagents at work.
	Subagents,
	/// Show what Markdown can do.
	Markdown,
	/// Put the last change back.
	Undo,
	/// Say hello.
	Hello,
	/// Say what it can do and what it is.
	About,
	/// Be thanked.
	Thanks,
}

impl Intent {
	/// What the session is called while it does this.
	pub(super) const fn title(self) -> &'static str {
		match self {
			Self::Greeting => "Change the greeting",
			Self::AddTest => "Add a test",
			Self::RunTests => "Run the tests",
			Self::FixTest => "Fix the failing test",
			Self::Run => "Run greet.py",
			Self::Explain => "Explain the project",
			Self::Readme => "Write a README section",
			Self::Plan => "Plan a feature",
			Self::Ask => "Pick a greeting",
			Self::Subagents => "Review with two subagents",
			Self::Markdown => "Show Markdown",
			Self::Undo => "Undo the last change",
			Self::Hello | Self::About | Self::Thanks => "Demo agent",
		}
	}
}

/// What `prompt` asks for; `None` without a script for it.
pub(super) fn read(prompt: &str) -> Option<Intent> {
	let lower = prompt.to_lowercase().replace('’', "'");
	let words: Vec<&str> = lower
		.split(|c: char| !(c.is_alphanumeric() || c == '\''))
		.filter(|word| !word.is_empty())
		.collect();
	let any = |list: &[&str]| words.iter().any(|word| list.contains(word));
	let says = |phrase: &str| lower.contains(phrase);
	let makes = any(&[
		"add",
		"write",
		"create",
		"make",
		"change",
		"update",
		"edit",
		"fix",
		"extend",
		"generate",
		"set",
		"replace",
		"improve",
		"implement",
		"put",
	]);
	let tests = any(&["test", "tests", "testing", "unittest", "pytest", "coverage"]);
	let greets = any(&["greeting", "greetings", "greet", "greets", "salutation", "welcome"]);

	if any(&["undo", "revert", "rollback"]) || says("roll back") || says("put it back") {
		return Some(Intent::Undo);
	}
	if any(&["subagent", "subagents", "agents", "parallel", "delegate", "delegates"])
		|| says("side by side")
		|| says("sub-agent")
	{
		return Some(Intent::Subagents);
	}
	if any(&["plan", "plans", "roadmap", "todo", "todos"])
		|| says("to-do")
		|| says("step by step")
		|| says("before you start")
	{
		return Some(Intent::Plan);
	}
	if any(&["readme", "documentation", "docs", "document"]) && !says("read the readme") {
		return Some(Intent::Readme);
	}
	if any(&["markdown", "mermaid", "diagram", "flowchart", "latex", "math", "equation", "formula"])
		|| (any(&["table"]) && any(&["show", "render", "draw", "with", "make"]))
	{
		return Some(Intent::Markdown);
	}
	if any(&["question", "questions", "quiz", "poll"])
		|| says("ask me")
		|| says("multiple choice")
		|| says("multiple-choice")
		|| says("let me choose")
		|| says("let me pick")
	{
		return Some(Intent::Ask);
	}
	if any(&["fix", "repair", "debug", "solve", "failing", "fails", "failed", "broken", "red"])
		&& (tests || any(&["bug", "bugs", "error", "errors", "failure", "it"]))
	{
		return Some(Intent::FixTest);
	}
	let explains = any(&[
		"explain",
		"describe",
		"overview",
		"understand",
		"summarize",
		"summarise",
		"summary",
		"tour",
		"architecture",
	]) || says("what does")
		|| says("what is this")
		|| says("what's this")
		|| says("what's in")
		|| says("what is in")
		|| says("walk me")
		|| says("how does")
		|| says("tell me about");
	if explains && !makes {
		let itself =
			says("about you") || says("do you") || says("are you") || says("how does this demo");
		return Some(if itself {
			Intent::About
		} else {
			Intent::Explain
		});
	}
	if tests {
		let runs = any(&["run", "rerun", "execute", "pass", "passing", "check"]);
		return Some(if runs && !makes {
			Intent::RunTests
		} else {
			Intent::AddTest
		});
	}
	if greets
		|| (makes && any(&["hello", "message", "hi"]))
		|| (says("say ") && (makes || words.first() == Some(&"say") || any(&["instead"])))
	{
		let runs = any(&["run", "execute", "start"]) && !makes;
		return Some(if runs { Intent::Run } else { Intent::Greeting });
	}
	if any(&["run", "execute", "launch"])
		&& any(&["it", "program", "script", "project", "app", "code", "python", "python3"])
	{
		return Some(Intent::Run);
	}
	if any(&["thanks", "thank", "thx", "cheers", "great", "nice", "perfect", "cool", "awesome"])
		&& words.len() <= 6
	{
		return Some(Intent::Thanks);
	}
	if says("who are you")
		|| says("what are you")
		|| says("are you real")
		|| says("are you an ai")
		|| says("what can you")
		|| says("can you do")
		|| says("what should i")
		|| (any(&["help"]) && words.len() <= 4)
	{
		return Some(Intent::About);
	}
	if any(&["hello", "hi", "hey", "yo", "howdy", "hallo", "hola"]) && words.len() <= 4 {
		return Some(Intent::Hello);
	}
	None
}

/// The greeting `prompt` asks for: what stands in quotes, a language or a
/// manner it names, else what follows its last "to" or a "say".
pub(super) fn wanted(prompt: &str) -> Option<String> {
	/// Longest greeting taken, in characters.
	const LONGEST: usize = 32;
	/// Words that ask for a kind of greeting.
	const KINDS: [(&str, &str); 9] = [
		("spanish", "Hola"),
		("french", "Bonjour"),
		("german", "Guten Tag"),
		("italian", "Ciao"),
		("pirate", "Ahoy"),
		("formal", "Good day"),
		("polite", "Good day"),
		("casual", "Hey"),
		("friendlier", "Hey there"),
	];
	/// First words that name no greeting.
	const VAGUE: [&str; 14] = [
		"something",
		"anything",
		"be",
		"the",
		"a",
		"an",
		"me",
		"make",
		"use",
		"sound",
		"another",
		"more",
		"it",
		"greet",
	];
	let straight = prompt
		.replace(['“', '”', '«', '»'], "\"")
		.replace(['‘', '’'], "'");
	let quoted = straight.split('"').nth(1).map(str::to_owned).or_else(|| {
		// An apostrophe inside a word opens no quote.
		let open = straight.find(" '")? + 2;
		let len = straight[open..].find('\'')?;
		Some(straight[open..open + len].to_owned())
	});
	let lower = straight.to_ascii_lowercase();
	let kind = || {
		KINDS
			.iter()
			.find_map(|(word, greeting)| lower.contains(word).then(|| (*greeting).to_owned()))
	};
	let named = || {
		let at = lower
			.rfind(" to ")
			.map(|at| at + " to ".len())
			.or_else(|| lower.find("say ").map(|at| at + "say ".len()))?;
		let rest = &straight[at..];
		let end = [" instead", " in ", " and ", " for ", ".", "!", "?", "\n", ","]
			.iter()
			.filter_map(|stop| rest.find(stop))
			.min()
			.unwrap_or(rest.len());
		Some(rest[..end].to_owned())
	};
	let text = quoted.or_else(kind).or_else(named)?;
	// It goes into a Python f-string.
	let text: String = text
		.split(['{', '}', '\\', '"', '\n'])
		.collect::<String>()
		.trim()
		.trim_end_matches(['!', ',', '.', ' '])
		.to_owned();
	let first = text.split_whitespace().next()?.to_lowercase();
	if text.chars().count() > LONGEST || VAGUE.contains(&first.as_str()) {
		return None;
	}
	let mut chars = text.chars();
	let first = chars.next()?;
	Some(first.to_uppercase().chain(chars).collect())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn paraphrases_reach_their_script() {
		use Intent as I;
		for (prompt, intent) in [
			("Change the greeting in src/greet.py", Some(I::Greeting)),
			("make it say “Howdy” instead", Some(I::Greeting)),
			("can you update the hello message?", Some(I::Greeting)),
			("Add a test", Some(I::AddTest)),
			("write unit tests for greet", Some(I::AddTest)),
			("run the tests please", Some(I::RunTests)),
			("do the tests pass?", Some(I::RunTests)),
			("Fix the failing test", Some(I::FixTest)),
			("my test is broken, repair it", Some(I::FixTest)),
			("Explain this project", Some(I::Explain)),
			("what does this code do", Some(I::Explain)),
			("What's in this folder?", Some(I::Explain)),
			("Write a README section on running it", Some(I::Readme)),
			("Add a table of contents to the readme", Some(I::Readme)),
			("make a plan to add tests", Some(I::Plan)),
			("Ask me a multiple-choice question", Some(I::Ask)),
			("ask two subagents to review the code", Some(I::Subagents)),
			("show me a table, a diagram and some math", Some(I::Markdown)),
			("run it", Some(I::Run)),
			("undo that", Some(I::Undo)),
			("hey there", Some(I::Hello)),
			("What can you do?", Some(I::About)),
			("tell me about you", Some(I::About)),
			("Thanks, that's great", Some(I::Thanks)),
			("Book me a flight to Lisbon", None),
			("Port the backend to Kubernetes", None),
			("", None),
		] {
			assert_eq!(read(prompt), intent, "{prompt}");
		}
	}

	#[test]
	fn a_named_greeting_is_taken_and_a_vague_one_is_not() {
		for (prompt, greeting) in [
			("Change the greeting to howdy partner!", Some("Howdy partner")),
			("make greet say \"Good {evil}\\ day\"", Some("Good evil day")),
			("say 'Ahoy' instead of hello", Some("Ahoy")),
			("it's fine, change the greeting", None),
			("change the greeting to something else", None),
			("greet people in Spanish", Some("Hola")),
			("Change the greeting", None),
		] {
			assert_eq!(wanted(prompt).as_deref(), greeting, "{prompt}");
		}
	}
}
