//! What the agent answers. Every script reads and changes real files, and
//! says what is so: when a file is not as the script knows it, it says that
//! instead of pretending.

use std::time::Instant;

use serde_json::{Value, json};

use super::{
	chat::{Block, Chat, Halt, OFFERS, Subagent, ms},
	draft::Prompt,
	intent::{self, Intent},
	panels::{Answer, Asks, PlanReview, Sheet},
	project::{self, BLANK, Feature, GREET, Project, README, TESTS},
	turn::Ran,
	view::{self, Call, Card, Stage},
};

/// What the agent says of itself.
pub(super) const ABOUT: &str = "I'm the demo agent. I follow a script instead of thinking: no \
                                model runs here, and nothing leaves this device. The files I \
                                change are real, though, and so are the approvals, questions and \
                                subagents you see.\n\nConnect a computer in Tern to work with the \
                                real omp, or with Claude Code, Codex and the others.";

/// Everything there is a script for, to tap.
pub(super) const ALL: [(&str, &str); 9] = [
	("Change the greeting in src/greet.py", "pen"),
	("Add a test", "check"),
	("Fix a failing test", "refresh"),
	("Explain this project", "file"),
	("Write a README section", "doc"),
	("Plan a feature and wait for my approval", "list-checks"),
	("Ask me a multiple-choice question", "message"),
	("Review the project with two subagents", "users"),
	("Show me Markdown with a table, code, a diagram and math", "code"),
];

/// How a script went on, or why it stopped.
type Told = Result<(), Halt>;

/// Answers `prompt`.
pub(super) fn answer(chat: &mut Chat, prompt: &Prompt) -> Told {
	attachments(chat, prompt)?;
	if let Some(mut notes) = chat.refining.take()
		&& !prompt.text.trim().is_empty()
	{
		notes.push(prompt.text.trim().to_owned());
		return plan(chat, notes);
	}
	let project = Project::of(&chat.cwd, &chat.home);
	match intent::read(&prompt.text) {
		Some(Intent::Greeting) => greeting(chat, &project, intent::wanted(&prompt.text)),
		Some(Intent::AddTest) => add_test(chat, &project),
		Some(Intent::RunTests) => run_tests(chat, &project),
		Some(Intent::FixTest) => fix_test(chat, &project),
		Some(Intent::Run) => run(chat, &project),
		Some(Intent::Explain) => explain(chat, &project),
		Some(Intent::Readme) => readme(chat, &project),
		Some(Intent::Plan) => plan(chat, Vec::new()),
		Some(Intent::Ask) => ask(chat, &project),
		Some(Intent::Subagents) => subagents(chat, &project),
		Some(Intent::Markdown) => markdown(chat),
		Some(Intent::Undo) => undo(chat, &project),
		Some(Intent::Hello) => {
			chat.say("Hello! I'm the demo agent. Here are three things to try:")?;
			offer(chat);
			Ok(())
		},
		Some(Intent::About) => {
			chat.say(ABOUT)?;
			chat.say("These are the things I have a script for:")?;
			offers(chat, &ALL);
			Ok(())
		},
		Some(Intent::Thanks) => chat.say("You're welcome. Say “undo” to put my last change back."),
		None if prompt.text.trim().is_empty() => {
			chat.say("Tell me what to do next, or tap one of these:")?;
			offer(chat);
			Ok(())
		},
		None => {
			chat
				.think("Nothing in my script covers this. I should say so and offer what I can do.")?;
			chat.say(
				"I don't have a script for that. I'm the demo agent: I only play the parts I was \
				 written for, and no model runs here.\n\nConnect a computer in Tern and the real omp \
				 takes this prompt. Meanwhile, I can do these:",
			)?;
			offer(chat);
			Ok(())
		},
	}
}

/// Names the files attached to `prompt`.
fn attachments(chat: &mut Chat, prompt: &Prompt) -> Told {
	if prompt.files.is_empty() {
		return Ok(());
	}
	let names: Vec<String> = prompt
		.files
		.iter()
		.map(|file| {
			let what = if file.is_picture() { "picture" } else { "file" };
			format!("`{}` ({what}, {})", file.name(), view::size(file.size))
		})
		.collect();
	chat.say(&format!(
		"I got {}. A scripted agent can't look inside; the real omp reads what you attach.",
		listed(&names)
	))
}

/// Three things to tap.
fn offer(chat: &mut Chat) {
	offers(chat, &OFFERS);
}

/// `prompts` to tap, under what was said.
fn offers(chat: &mut Chat, prompts: &[(&str, &str)]) {
	let id = chat.next_id();
	chat.part(view::suggestions(&format!("offers{id}"), prompts), "");
}

/// `items` as a list in a sentence.
fn listed(items: &[String]) -> String {
	match items {
		[] => String::new(),
		[one] => one.clone(),
		[most @ .., last] => format!("{} and {last}", most.join(", ")),
	}
}

/// Says that `path` is not as the script knows it.
fn unknown_file(chat: &mut Chat, path: &str) -> Told {
	chat.say(&format!(
		"`{path}` isn't written the way my script expects, so I leave it alone: I look for a \
		 `greet` function that returns `f\"Hello, {{name}}!\"`. The real omp would read it and work \
		 it out."
	))
}

// ---------------------------------------------------------------- scripts

/// Changes the greeting to `wanted`, or to the next of a few.
fn greeting(chat: &mut Chat, project: &Project, wanted: Option<String>) -> Told {
	/// Greetings to go through when none was asked for.
	const GREETINGS: [&str; 4] = ["Good to see you", "Welcome back", "Hey there", "Hello"];
	chat.think(
		"The greeting is a string in src/greet.py. I'll read the file, change that one line, and \
		 run it to see the new greeting. Running a program needs a yes from the user first.",
	)?;
	let source = chat.read(project, GREET)?;
	let old = source.as_deref().and_then(project::greeting);
	let new = wanted.unwrap_or_else(|| {
		let next = GREETINGS
			.iter()
			.position(|greeting| Some(*greeting) == old)
			.map_or(0, |at| (at + 1) % GREETINGS.len());
		GREETINGS[next].to_owned()
	});
	let changed = match &source {
		None => {
			chat.say("There is no `src/greet.py` here yet, so I'll write one.")?;
			project::program(&new)
		},
		Some(_) if old == Some(new.as_str()) => {
			return chat.say(&format!("`greet` already says “{new}”, so there is nothing to change."));
		},
		Some(source) => match project::with_greeting(source, &new) {
			Some(changed) => changed,
			None => return unknown_file(chat, GREET),
		},
	};
	if !chat.write(project, GREET, changed)? {
		return Ok(());
	}
	let was = old.map_or_else(String::new, |old| format!(" instead of “{old}”"));
	chat.say(&format!("`greet` now says “{new}”{was}. Let me run it to check."))?;
	match chat.python(project, GREET, "Running the program")? {
		None => {
			chat.say("Fine, I didn't run it. The edit stays; say “undo” to put the old greeting back.")
		},
		Some(ran) if ran.ok => {
			let line = ran.output.lines().next().unwrap_or_default().to_owned();
			let tests = project.read(TESTS);
			let stale = tests.is_some_and(|tests| project::expecting(&tests, &new).is_some());
			let more = if stale {
				" The tests still expect the old greeting. Say “fix the failing test” and I'll sort \
				 that out."
			} else {
				""
			};
			chat.say(&format!("Done. It prints `{line}`.{more}"))
		},
		Some(_) => failed(chat),
	}
}

/// Says that a run failed.
fn failed(chat: &mut Chat) -> Told {
	chat.say("That run failed; the output above says why. Say “undo” to put my change back.")
}

/// Adds the next test and runs them.
fn add_test(chat: &mut Chat, project: &Project) -> Told {
	chat.think(
		"I'll look at what greet does and which cases are tested already. Then I add the next one \
		 and run the file.",
	)?;
	let Some(source) = chat.read(project, GREET)? else {
		return chat.say(
			"There is no `src/greet.py` here to test. Ask me to change the greeting and I'll write \
			 one.",
		);
	};
	let tests = match project.read(TESTS) {
		Some(_) => chat.read(project, TESTS)?,
		None => None,
	};
	let Some(greeting) = project::greeting(&source) else {
		return unknown_file(chat, GREET);
	};
	let Some(case) = project::next_case(&source, tests.as_deref().unwrap_or_default()) else {
		chat.say("Every case I know of is tested. Let me run them all once more.")?;
		return run_tests(chat, project);
	};
	let Some(text) = project::with_case(tests.as_deref(), case, greeting) else {
		return chat.say(&format!(
			"`{TESTS}` isn't laid out the way my script expects, so I leave it alone."
		));
	};
	if !chat.write(project, TESTS, text)? {
		return Ok(());
	}
	chat.say(&format!("I added `{}`, which checks {}. Let me run it.", case.name, case.what))?;
	match chat.python(project, TESTS, "Running the tests")? {
		None => chat.say("Not run, then. The test is in the file for when you want it."),
		Some(ran) if ran.ok => passed(chat, &ran),
		Some(_) => chat.say("It fails. Say “fix the failing test” and I'll look into it."),
	}
}

/// Says that the tests of `ran` passed.
fn passed(chat: &mut Chat, ran: &Ran) -> Told {
	let last = ran.output.lines().next_back().unwrap_or("nothing");
	chat.say(&format!("The tests pass: the run says `{last}`."))
}

/// Runs the tests.
fn run_tests(chat: &mut Chat, project: &Project) -> Told {
	if project.read(TESTS).is_none() {
		return chat.say("There are no tests yet. Say “add a test” and I'll write the first one.");
	}
	match chat.python(project, TESTS, "Running the tests")? {
		None => chat.say("Fine, I didn't run them."),
		Some(ran) if ran.ok => passed(chat, &ran),
		Some(_) => chat.say("A test fails. Say “fix the failing test” and I'll look into it."),
	}
}

/// Makes a failing test pass; writes one that fails when none does.
fn fix_test(chat: &mut Chat, project: &Project) -> Told {
	chat.think(
		"First I need to see the failure, so I run the tests. If none fails, I can write one for a \
		 case nobody covered: a blank name.",
	)?;
	let Some(mut source) = chat.read(project, GREET)? else {
		return chat.say("There is no `src/greet.py` here, so there is nothing to test or fix.");
	};
	let Some(greeting) = project::greeting(&source).map(str::to_owned) else {
		return unknown_file(chat, GREET);
	};
	let mut tests = project.read(TESTS);
	let mut failing = false;
	if tests.is_some() {
		let Some(ran) = chat.python(project, TESTS, "Running the tests")? else {
			return chat.say("I can't fix a failure I'm not allowed to look at. Nothing changed.");
		};
		failing = !ran.ok;
	}
	if !failing {
		if tests.as_deref().is_some_and(|tests| BLANK.is_in(tests)) {
			return chat.say(
				"All tests pass, and the cases I know of are covered. Change the greeting and they \
				 will fail: they check its exact words.",
			);
		}
		chat.say(
			"Nothing fails right now, so here is a case nobody covered: a blank name should greet a \
			 friend. I'll write that test first and watch it fail.",
		)?;
		let Some(text) = project::with_case(tests.as_deref(), BLANK, &greeting) else {
			return chat.say(&format!(
				"`{TESTS}` isn't laid out the way my script expects, so I leave it alone."
			));
		};
		if !chat.write(project, TESTS, text.clone())? {
			return Ok(());
		}
		tests = Some(text);
		if chat
			.python(project, TESTS, "Running the new test")?
			.is_some_and(|ran| ran.ok)
		{
			return chat.say("It passes already: `greet` handles a blank name.");
		}
	}
	let tests = tests.unwrap_or_default();
	if let Some(text) = project::expecting(&tests, &greeting) {
		chat.think(
			"The tests expect an old greeting. The program changed on purpose, so the tests are what \
			 is out of date.",
		)?;
		if !chat.write(project, TESTS, text)? {
			return Ok(());
		}
		chat.say(&format!(
			"The tests still expected an old greeting. They now expect “{greeting}”, as `greet` says."
		))?;
	}
	if BLANK.is_in(&tests) && !project::greets_blank(&source) {
		chat.think(
			"greet puts a blank name into the sentence as it is. It should fall back to a word.",
		)?;
		match project::with_blank(&source) {
			Some(changed) => source = changed,
			None => return unknown_file(chat, GREET),
		}
		if !chat.write(project, GREET, source)? {
			return Ok(());
		}
		chat.say("`greet` now trims the name and falls back to “friend”.")?;
	}
	if !chat.changed {
		return chat.say(
			"This failure isn't one my script knows, so I changed nothing. The output above names \
			 the line; the real omp would take it from there.",
		);
	}
	match chat.python(project, TESTS, "Running the tests again")? {
		None => chat.say("The fix is in, but not checked: you didn't let me run the tests."),
		Some(ran) if ran.ok => {
			chat.say("Fixed.")?;
			passed(chat, &ran)
		},
		Some(_) => failed(chat),
	}
}

/// Runs the program.
fn run(chat: &mut Chat, project: &Project) -> Told {
	if project.read(GREET).is_none() {
		return chat.say("There is no `src/greet.py` here to run.");
	}
	match chat.python(project, GREET, "Running the program")? {
		None => chat.say("Fine, I didn't run it."),
		Some(ran) if ran.ok => {
			let line = ran.output.lines().next().unwrap_or_default().to_owned();
			chat.say(&format!("It prints `{line}`."))
		},
		Some(_) => chat.say("It failed; the output above says why."),
	}
}

/// Says what the project is, from its files.
fn explain(chat: &mut Chat, project: &Project) -> Told {
	chat.think(
		"I'll list the files, then read the README and the source. What I say should come from what \
		 is in them.",
	)?;
	let files = chat.list(project)?;
	if files.is_empty() {
		return chat.say("This folder has no files yet.");
	}
	let has = |path: &str| files.iter().any(|file| file == path);
	let about = if has(README) {
		chat.read(project, README)?
	} else {
		None
	};
	let source = if has(GREET) {
		chat.read(project, GREET)?
	} else {
		None
	};
	let mut text = format!("**{}** has {} files.", project.name(), files.len());
	if let Some(line) = about.as_deref().and_then(project::first_paragraph) {
		text.push_str(&format!(" Its README says: “{}”", line.replace('\n', " ")));
	}
	text.push_str("\n\n| File | Lines |\n| --- | ---: |\n");
	const SHOWN: usize = 12;
	for file in files.iter().take(SHOWN) {
		// A file that is not text has no lines to count.
		let lines = project
			.read(file)
			.map_or_else(|| String::from("–"), |text| text.lines().count().to_string());
		text.push_str(&format!("| `{file}` | {lines} |\n"));
	}
	if files.len() > SHOWN {
		text.push_str(&format!("\nThere are {} more.\n", files.len() - SHOWN));
	}
	if let Some(source) = &source {
		let functions: Vec<String> = project::functions(source)
			.into_iter()
			.map(|name| format!("`{name}`"))
			.collect();
		if !functions.is_empty() {
			text.push_str(&format!("\n`{GREET}` defines {}.", listed(&functions)));
		}
		if let Some(greeting) = project::greeting(source) {
			text.push_str(&format!(
				" `greet` puts a name into “{greeting}, …!”{}.",
				if project::greets_blank(source) {
					" and calls a blank one “friend”"
				} else {
					""
				}
			));
		}
		text.push_str(&format!(" Run it with `{}`.", project.command(GREET)));
	}
	chat.say(&text)
}

/// Adds the section the README lacks.
fn readme(chat: &mut Chat, project: &Project) -> Told {
	chat.think(
		"I'll check which sections the README has. The missing one should be written from what is \
		 in the project.",
	)?;
	let files = chat.list(project)?;
	let old = if files.iter().any(|file| file == README) {
		chat.read(project, README)?.unwrap_or_default()
	} else {
		String::new()
	};
	let source = project.read(GREET);
	let Some((heading, body)) = project::next_section(&old, source.as_deref(), &files) else {
		return chat.say(
			"The README already says how to run the project, how to test it and which files it has. \
			 I have nothing to add.",
		);
	};
	let text = project::with_section(&old, &project.name(), heading, &body);
	if !chat.write(project, README, text)? {
		return Ok(());
	}
	chat.say(&format!(
		"The README has a new section, **{heading}**:\n\n{body}\nTap the file above to open it."
	))
}

/// Puts back what the last change replaced.
fn undo(chat: &mut Chat, project: &Project) -> Told {
	let before = std::mem::take(&mut chat.before);
	if before.is_empty() {
		return chat.say("I have no change to put back.");
	}
	let mut names = Vec::with_capacity(before.len());
	for (path, old) in before {
		let below = path
			.strip_prefix(&project.root)
			.map_or_else(|_| path.display().to_string(), |below| below.display().to_string());
		let put = match old {
			Some(old) => std::fs::write(&path, old),
			None => std::fs::remove_file(&path),
		};
		match put {
			Ok(()) => names.push(format!("`{below}`")),
			Err(error) => chat.say(&format!("I could not put `{below}` back: {error}."))?,
		}
	}
	if names.is_empty() {
		return Ok(());
	}
	chat.say(&format!("I put {} back as it was before my last change.", listed(&names)))
}

/// Asks which greeting to use, and uses it.
fn ask(chat: &mut Chat, project: &Project) -> Told {
	const OPTIONS: &[(&str, &str)] =
		&[("Friendly", "Hey there, Tern!"), ("Formal", "Good day, Tern!"), ("Pirate", "Ahoy, Tern!")];
	const GREETINGS: [&str; 3] = ["Hey there", "Good day", "Ahoy"];
	const QUESTION: &str = "How should the program greet people?";
	chat.think("There are a few good answers here, so the user should pick.")?;
	chat.say("One question before I touch the greeting.")?;
	let options: Vec<String> = OPTIONS
		.iter()
		.map(|(label, _)| (*label).to_owned())
		.collect();
	chat.call(
		Call::Ask { question: QUESTION.to_owned(), options, picked: None },
		Stage::Pending,
		None,
	);
	chat.label("Waiting for your answer");
	let answer = chat.ask(QUESTION, Asks::Choice { options: OPTIONS, at: 0, picked: None })?;
	let Answer::Pick(at) = answer else {
		chat.done(true);
		return chat.say("Skipped. The greeting stays as it is.");
	};
	chat.change(|card: &mut Card| {
		if let Call::Ask { picked, .. } = &mut card.call {
			*picked = Some(at);
		}
	});
	chat.done(true);
	greeting(chat, project, GREETINGS.get(at).map(|greeting| (*greeting).to_owned()))
}

/// Shows what Markdown can hold.
fn markdown(chat: &mut Chat) -> Told {
	chat
		.think("A table, a code block, a diagram and a formula, all about the same small program.")?;
	chat.say(
		"### A tour of Markdown\n\nReplies can mix **bold**, *italic*, `code`, ~~old~~ and \
		 [links](https://commonmark.org).\n\n| Input | Output | Characters |\n| --- | --- | ---: \
		 |\n| `\"Ada\"` | Hello, Ada! | 11 |\n| `\"Grace\"` | Hello, Grace! | 13 |\n| `\"  \"` | \
		 Hello, friend! | 14 |\n\nThe function behind it:\n\n```python\ndef greet(name: str) -> \
		 str:\n    who = name.strip() or \"friend\"\n    return f\"Hello, {who}!\"\n```\n\nThe same \
		 as a diagram:\n\n```mermaid\nflowchart TD\n    A[name] --> B{blank?}\n    B -- yes --> \
		 C[friend]\n    B -- no --> D[name, trimmed]\n    C --> E[Hello, …!]\n    D --> \
		 E\n```\n\nAnd as math, for a name of $n$ characters:\n\n$$\n\\operatorname{len}(n) = \
		 \\begin{cases} 8 + n & n > 0 \\\\ 14 & n = 0 \\end{cases}\n$$\n\n- [x] Table\n- [x] Code, \
		 diagram and math\n- [ ] Your own prompt\n\n> Hold any of these to copy or share it.",
	)
}

// ---------------------------------------------------------------- the plan

/// The steps of building a feature.
const STEPS: [&str; 3] = ["Add the function", "Test it", "Note it in the README"];

/// The todo list with `done` steps behind, and the user's `notes`.
fn phases(feature: &Feature, done: usize, notes: &[String]) -> Value {
	let mut items: Vec<Value> = STEPS
		.iter()
		.enumerate()
		.map(|(i, step)| {
			let status = match i.cmp(&done) {
				std::cmp::Ordering::Less => "done",
				std::cmp::Ordering::Equal => "active",
				std::cmp::Ordering::Greater => "pending",
			};
			json!({ "id": format!("s{i}"), "text": step, "status": status })
		})
		.collect();
	items.extend(notes.iter().enumerate().map(|(i, note)| {
		json!({
			"id": format!("n{i}"),
			"text": note,
			"status": "blocked",
			"note": "Your note. A scripted agent can't act on it.",
		})
	}));
	json!([{ "id": "plan", "title": feature.title, "items": items }])
}

/// Plans the next feature with the user's `notes`, and builds it once
/// approved.
fn plan(chat: &mut Chat, notes: Vec<String>) -> Told {
	let project = Project::of(&chat.cwd, &chat.home);
	chat.think(
		"I read the code first, so the plan fits it. Then the user decides: nothing changes before \
		 they approve.",
	)?;
	let Some(source) = chat.read(&project, GREET)? else {
		return chat.say(
			"There is no `src/greet.py` here to plan for. Ask me to change the greeting and I'll \
			 write one.",
		);
	};
	let Some(feature) = project::next_feature(&source) else {
		return chat.say(
			"Both features I can plan are built: `part_of_day` and `greet_all`. Say “explain this \
			 project” to see how they fit in.",
		);
	};
	let total = STEPS.len() + notes.len();
	chat.todos(&phases(feature, 0, &notes), format!("0/{total}"))?;
	chat.say(&format!("I have a plan: **{}**. Have a look before I start.", feature.title))?;
	let mut changes = format!(
		"1. Add `{name}` to `{GREET}`: it {does}.\n2. Test it in `{test}` and run that file.\n3. \
		 Add a line about it to `{README}`.",
		name = feature.name,
		does = feature.does,
		test = feature.test_path(),
	);
	for note in &notes {
		changes.push_str(&format!(
			"\n\n> Your note: {note}\n>\n> I'm scripted, so I keep the note but can't act on it."
		));
	}
	let review = PlanReview {
		title:    feature.title.to_owned(),
		sections: vec![
			("Context", feature.why.to_owned()),
			("Changes", changes),
			(
				"Check",
				"`greet` itself does not change, so what the program prints stays the same.".to_owned(),
			),
		],
		at:       0,
		section:  0,
	};
	let markdown = review.markdown();
	let question = format!("Approve the plan “{}”?", feature.title);
	chat.label("Waiting for your approval");
	let answer = chat.review(Sheet::Plan(review), &question)?;
	match answer {
		Answer::Allow | Answer::Always => build(chat, &project, feature, &source, &notes),
		Answer::Refine => {
			chat.refining = Some(notes);
			chat.say("What should the plan do differently? Write it below and I'll add it.")
		},
		Answer::Save => {
			if chat.write(&project, "PLAN.md", markdown)? {
				chat.say("The plan is in `PLAN.md`. Nothing else changed.")?;
			}
			Ok(())
		},
		_ => chat.say("Not approved, so nothing changed. Ask for a plan again whenever you like."),
	}
}

/// Builds `feature` into `source`, step by step.
fn build(
	chat: &mut Chat,
	project: &Project,
	feature: &Feature,
	source: &str,
	notes: &[String],
) -> Told {
	let total = STEPS.len() + notes.len();
	chat.say("Approved. I'll start with the function.")?;
	if !chat.write(project, GREET, feature.added_to(source))? {
		return Ok(());
	}
	chat.todos(&phases(feature, 1, notes), format!("1/{total}"))?;
	let test = feature.test_path();
	if !chat.write(project, &test, feature.test())? {
		return Ok(());
	}
	let ran = chat.python(project, &test, "Running the new test")?;
	if ran.as_ref().is_some_and(|ran| !ran.ok) {
		return failed(chat);
	}
	chat.todos(&phases(feature, 2, notes), format!("2/{total}"))?;
	let old = project
		.read(README)
		.unwrap_or_else(|| format!("# {}\n", project.name()));
	if !chat.write(project, README, feature.noted_in(&old))? {
		return Ok(());
	}
	chat.todos(&phases(feature, 3, notes), format!("3/{total}"))?;
	let checked = if ran.is_some() {
		"its test passes"
	} else {
		"its test is written but not run, as you asked"
	};
	chat.say(&format!(
		"The plan is done: `{}` is in `{GREET}`, {checked}, and the README mentions it.",
		feature.name
	))
}

// ---------------------------------------------------------------- subagents

/// Two subagents review the project side by side.
fn subagents(chat: &mut Chat, project: &Project) -> Told {
	const CODE: usize = 0;
	const DOCS: usize = 1;
	chat.think(
		"The code and the README can be reviewed at the same time, so each gets a subagent. I wait \
		 for both and put their findings together.",
	)?;
	chat.say("I'm sending out two subagents. Tap one to follow what it does.")?;
	let now = Instant::now();
	let start = |name, task| Subagent {
		name,
		task,
		blocks: Vec::new(),
		doing: ("read", "Starting".to_owned()),
		tools: 0,
		since: now,
		took: None,
		stopped: false,
		seen: 0,
	};
	chat.agents = vec![
		start("CodeReview", "Review the Python code: names, types and edge cases"),
		start("DocsReview", "Review the README: does it say how to run and test the project?"),
	];
	for agent in [CODE, DOCS] {
		let task = chat.agents[agent].task;
		note(chat, agent, view::prose("task", task, false));
	}
	chat.label("Waiting on 2 agents");
	chat.call(Call::Task { agents: Vec::new() }, Stage::Running, None);
	chat.draw_task();

	let files = project.files();
	let source = project.read(GREET);
	let readme = project.read(README);
	chat.rest(700)?;
	look(chat, CODE, project, GREET, source.as_deref());
	chat.rest(600)?;
	look(chat, DOCS, project, README, readme.as_deref());
	chat.rest(1_100)?;
	let tested = files.iter().any(|file| file == TESTS);
	look(chat, CODE, project, TESTS, project.read(TESTS).as_deref());
	chat.rest(900)?;
	doing(chat, DOCS, "Comparing it with the files");
	chat.rest(1_200)?;

	let docs = review_docs(readme.as_deref(), tested);
	report(chat, DOCS, &docs);
	doing(chat, CODE, "Checking edge cases");
	chat.label("Waiting on CodeReview");
	chat.rest(1_600)?;
	let code = review_code(source.as_deref(), tested);
	report(chat, CODE, &code);
	chat.done(true);
	chat.say(&format!(
		"Both are back.\n\n**CodeReview**\n\n{code}\n\n**DocsReview**\n\n{docs}\n\nTell me to fix a \
		 failing test, add one, or write a README section, and I'll act on it."
	))
}

/// Adds `node` to subagent `agent`'s transcript.
fn note(chat: &mut Chat, agent: usize, node: tern_sdk::Node<super::Msg>) {
	let id = chat.next_id();
	let key = format!("a{id}");
	let node = view::reply(&key, &[node]);
	let block =
		Block { id, key, node, parts: Vec::new(), closed: true, text: String::new(), prompt: None };
	chat.agents[agent].blocks.push(block);
	chat.touch();
}

/// Subagent `agent` reads the project's file `path`, holding `text`.
fn look(chat: &mut Chat, agent: usize, project: &Project, path: &str, text: Option<&str>) {
	let id = chat.next_id();
	let card = Card {
		key:   format!("tool{id}"),
		call:  Call::Read {
			path:  project.shown(path),
			lines: text.map_or(0, |text| text.lines().count()),
		},
		stage: if text.is_some() {
			Stage::Done
		} else {
			Stage::Failed
		},
		href:  stencil_os::path::file_url(&project.root.join(path)),
		at:    super::chat::epoch(),
		took:  Some(0),
	};
	let block = Block {
		id,
		key: card.key.clone(),
		node: card.node(),
		parts: Vec::new(),
		closed: true,
		text: String::new(),
		prompt: None,
	};
	let agent = &mut chat.agents[agent];
	agent.blocks.push(block);
	agent.tools += 1;
	agent.doing = ("read", format!("Reading {path}"));
	chat.draw_task();
}

/// Subagent `agent` goes on to `what`.
fn doing(chat: &mut Chat, agent: usize, what: &str) {
	chat.agents[agent].doing = ("read", what.to_owned());
	chat.draw_task();
}

/// Subagent `agent` ends with `findings`.
fn report(chat: &mut Chat, agent: usize, findings: &str) {
	note(chat, agent, view::prose("findings", findings, false));
	let agent = &mut chat.agents[agent];
	agent.took = Some(ms(agent.since.elapsed()));
	agent.doing = ("done", "Reported back".to_owned());
	chat.draw_task();
}

/// What there is to say of the program.
fn review_code(source: Option<&str>, tested: bool) -> String {
	let Some(source) = source else {
		return format!("- There is no `{GREET}` to review.");
	};
	let mut findings = Vec::with_capacity(3);
	let functions = project::functions(source);
	let typed = source
		.lines()
		.filter(|line| line.starts_with("def "))
		.all(|line| line.contains("->"));
	findings.push(format!(
		"- `{GREET}` defines {} function{}, {}.",
		functions.len(),
		if functions.len() == 1 { "" } else { "s" },
		if typed {
			"with return types"
		} else {
			"not all with a return type"
		}
	));
	findings.push(if project::greets_blank(source) {
		"- A blank name is handled: it greets a friend.".to_owned()
	} else {
		"- A blank name is not handled: it ends up in the sentence as it is.".to_owned()
	});
	findings.push(if tested {
		format!("- `{TESTS}` covers `greet`.")
	} else {
		"- `greet` has no tests yet.".to_owned()
	});
	findings.join("\n")
}

/// What there is to say of the README.
fn review_docs(readme: Option<&str>, tested: bool) -> String {
	let Some(readme) = readme else {
		return format!("- There is no `{README}`.");
	};
	let says = |heading: &str, yes: &str, no: &str| {
		let has = readme.lines().any(|line| {
			line
				.trim_start_matches('#')
				.trim()
				.eq_ignore_ascii_case(heading)
		});
		format!("- {}", if has { yes } else { no })
	};
	let mut findings = vec![says(
		"Running it",
		"The README says how to run the program.",
		"The README has no section on running the program.",
	)];
	if tested {
		findings.push(says(
			"Testing",
			"It says how to run the tests.",
			"There are tests, but the README doesn't say how to run them.",
		));
	}
	findings.join("\n")
}
