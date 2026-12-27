//! bash: every bash installed (the one on `PATH`, Homebrew's, and the
//! system's, which is 3.2 on macOS) hands its prompt to Tern from its first
//! prompt on, whatever prompt its `.bashrc` sets: the prompt is blank
//! columns, the bar and the prompt character are Tern's, and bash reports
//! only what the shell alone knows (status, duration, jobs, its variables).

use std::{
	path::{Path, PathBuf},
	time::Duration,
};

use stencil_term::{
	Config, Event, Prompt, PromptConfig, PromptStyle, ShellIntegration, ShellState, SpawnOptions,
	Terminal,
	prompt_bar::{BarLook, BarState, StyledRun},
};

use crate::support::{
	Home, PATIENCE, bars, columns, dump, fifo, live_bar, run, screen_text, wait_until, which,
};

/// Every bash there is to test, each binary once.
fn bashes() -> Vec<PathBuf> {
	let candidates =
		[which("bash"), Some("/opt/homebrew/bin/bash".into()), Some("/bin/bash".into())];
	let mut found: Vec<(PathBuf, PathBuf)> = Vec::new();
	for path in candidates.into_iter().flatten() {
		let Ok(real) = std::fs::canonicalize(&path) else {
			continue;
		};
		if !found.iter().any(|(_, known)| *known == real) {
			found.push((path, real));
		}
	}
	found.into_iter().map(|(path, _)| path).collect()
}

/// A home named after `test` and the bash it runs.
fn home_for(test: &str, bash: &Path) -> Home {
	Home::new(&format!("bash-{test}-{}", bash.to_string_lossy().replace('/', "_")))
}

/// `bash` in `cwd` with the native prompt in `style`, its home `home`. The
/// variables to report are what Tern's daemon would pass: here two of them,
/// of which `.bashrc` may set `NPP_SET` and leaves `NPP_UNSET` alone.
fn start(bash: &Path, home: &Home, cwd: &Path, style: PromptStyle) -> Terminal {
	start_with(bash, home, cwd, style, &[])
}

/// [`start`] with more of the environment the daemon passes. The
/// terminal drops the prompt's variables from a base environment (they
/// belong to the spawn, not to whatever Tern was started with), so they go
/// in as the spawn's own.
fn start_with(
	bash: &Path,
	home: &Home,
	cwd: &Path,
	style: PromptStyle,
	extra: &[(String, String)],
) -> Terminal {
	let mut env = vec![("TERN_PROMPT_ENV".to_owned(), "NPP_SET:NPP_UNSET:PATH".to_owned())];
	env.extend_from_slice(extra);
	spawn(bash, home, cwd, ShellIntegration::NativePrompt(style), &env)
}

/// `bash` in its home with the shell integration alone: the prompt is its
/// own, as `.bashrc` and its prompt commands set it.
fn start_plain(bash: &Path, home: &Home, env: &[(String, String)]) -> Terminal {
	spawn(bash, home, &home.dir, ShellIntegration::Enabled, env)
}

/// `bash` in `cwd`, its home `home`, with `integration` and the spawn's own
/// `env`.
fn spawn(
	bash: &Path,
	home: &Home,
	cwd: &Path,
	integration: ShellIntegration,
	env: &[(String, String)],
) -> Terminal {
	let mut base = home.env();
	// macOS's /bin/bash would say that zsh is the default shell now.
	base.push(("BASH_SILENCE_DEPRECATION_WARNING".to_owned(), "1".to_owned()));
	let program = bash.to_string_lossy();
	Terminal::spawn_with(
		SpawnOptions {
			program: &program,
			args: &[],
			launcher: &[],
			cwd,
			cols: 100,
			rows: 24,
			config: Config::default(),
			shell_integration: integration,
			base_env: Some(&base),
			env,
			resume: false,
		},
		stencil_thread::Wake::Noop,
	)
	.expect("spawn bash")
}

/// Writes the pane's control file as the daemon does: the style and the
/// columns its prompt takes, replaced in one rename.
fn set_control(path: &Path, style: PromptStyle) {
	let columns = columns(style).unwrap_or(0);
	let temp = path.with_extension("tmp");
	std::fs::write(&temp, format!("{}\t{columns}\n", style.name())).expect("write control file");
	std::fs::rename(&temp, path).expect("replace control file");
}

/// The row and text of the prompt the cursor waits on, when it starts below
/// row `after` (anywhere when `None`).
fn prompt_after(term: &Terminal, after: Option<u16>) -> Option<(u16, String)> {
	let (row, _) = term.screen().cursor_cell()?;
	(term.screen().prompt_mark(row) == Prompt::Start && after.is_none_or(|after| row > after))
		.then(|| (row, row_text(term, row)))
}

/// How many rows start a prompt (OSC 133;A) whose text starts with `prefix`.
fn marked_prompts(term: &Terminal, prefix: &str) -> usize {
	(0..term.screen().rows())
		.filter(|&row| {
			term.screen().prompt_mark(row) == Prompt::Start && row_text(term, row).starts_with(prefix)
		})
		.count()
}

/// The command lines the shell said it started (OSC 133;C) since the last
/// call.
fn started(term: &mut Terminal) -> Vec<String> {
	term
		.events()
		.into_iter()
		.filter_map(|event| match event {
			Event::CommandStarted { cmdline, .. } => Some(cmdline),
			_ => None,
		})
		.collect()
}

/// The shell state the live bar was drawn from.
fn live_state(term: &Terminal) -> Option<(u16, ShellState)> {
	let (row, row_bar) = live_bar(term)?;
	Some((row, row_bar.bar.shell_state()?.clone()))
}

/// Runs `line` and waits for the next prompt's state.
fn next_state(term: &mut Terminal, bash: &Path, line: &str) -> ShellState {
	let (row, _) = live_state(term).expect("a prompt is up");
	run(term, line);
	let up = wait_until(term, PATIENCE, |term| {
		term.screen().prompt_bar_up() && live_state(term).is_some_and(|(next, _)| next > row)
	});
	assert!(up, "{}: no prompt after {line:?}: {}", bash.display(), dump(term));
	live_state(term).unwrap().1
}

/// The text of visible row `row`.
fn row_text(term: &Terminal, row: u16) -> String {
	screen_text(term)
		.lines()
		.nth(usize::from(row))
		.unwrap_or_default()
		.to_owned()
}

/// The plain text of the live bar's left side, when it is a styled bar.
fn live_left(term: &Terminal) -> Option<String> {
	let (_, row_bar) = live_bar(term)?;
	let BarLook::Styled(styled) = &row_bar.bar.look else {
		return None;
	};
	Some(styled.left.iter().map(|entry| entry.plain()).collect())
}

/// The row of the live prompt and the run of the prefix Tern draws over its
/// blank columns that holds lean's prompt character (`❯`).
fn live_prompt_char(term: &Terminal) -> Option<(u16, StyledRun)> {
	let (row, row_bar) = live_bar(term)?;
	let run = row_bar
		.bar
		.prefix
		.0
		.iter()
		.find(|run| run.text.contains('❯'))?
		.clone();
	Some((row, run))
}

#[test]
fn bash_draws_a_live_bar_from_the_first_prompt_whatever_the_bashrc_sets() {
	for bash in bashes() {
		let home = home_for("first", &bash);
		// A prompt, and a theme's prompt command that sets another at every
		// prompt after doing something else (ending in `;`, as many do).
		home.write(
			".bashrc",
			"PS1='PLAIN> '\nPROMPT_COMMAND='echo ran >> ~/prompt-command.log; PS1=\"THEME> \";'\n",
		);
		let mut term = start(&bash, &home, &home.dir, PromptStyle::Lean);
		let drawn = wait_until(&mut term, PATIENCE, |term| live_prompt_char(term).is_some());
		assert!(drawn, "{}: {}", bash.display(), dump(&term));
		let (row, _) = live_prompt_char(&term).unwrap();
		// The prompt is Tern's alone: its row holds no text.
		assert_eq!(row_text(&term, row).trim(), "", "{}: {}", bash.display(), dump(&term));
		let text = screen_text(&term);
		assert!(
			!text.contains("PLAIN>") && !text.contains("THEME>"),
			"{}: {}",
			bash.display(),
			dump(&term)
		);
		assert!(
			home.dir.join("prompt-command.log").is_file(),
			"{}: the prompt command did not run",
			bash.display()
		);
	}
}

#[test]
fn bash_prints_as_many_blank_columns_as_every_preset_draws_over() {
	for bash in bashes() {
		for style in PromptStyle::ALL {
			let Some(columns) = columns(style) else {
				continue;
			};
			let home = home_for(&format!("preset-{}", style.name()), &bash);
			home.write(".bashrc", "PS1='PLAIN> '\n");
			let mut term = start(&bash, &home, &home.dir, style);
			// The cursor waits where the blank columns end, on the bar's row.
			let drawn = wait_until(&mut term, PATIENCE, |term| {
				live_bar(term)
					.is_some_and(|(row, _)| term.screen().cursor_cell() == Some((row, columns)))
			});
			assert!(
				drawn,
				"{} {}: cursor {:?}, {}",
				bash.display(),
				style.name(),
				term.screen().cursor_cell(),
				dump(&term)
			);
			let (row, _) = live_bar(&term).unwrap();
			assert_eq!(
				row_text(&term, row).trim(),
				"",
				"{} {}: {}",
				bash.display(),
				style.name(),
				dump(&term)
			);
			assert!(
				!screen_text(&term).contains("PLAIN>"),
				"{} {}: {}",
				bash.display(),
				style.name(),
				dump(&term)
			);
		}
	}
}

#[test]
fn bash_lean_shows_the_directory_it_reports() {
	for bash in bashes() {
		let home = home_for("dir", &bash);
		home.write("npp-project/.keep", "");
		let project = home.dir.join("npp-project");
		// The state is gathered whatever the user's aliases turn the
		// commands it could run into.
		let hostile = ["command", "builtin", "local", "printf", "read", "true", "mkdir", "kill"]
			.map(|name| format!("alias {name}='echo HOSTILE-{name}'\n"))
			.concat();
		home.write(".bashrc", &format!("PS1='PLAIN> '\n{hostile}"));
		let mut term = start(&bash, &home, &project, PromptStyle::Lean);
		let drawn = wait_until(&mut term, PATIENCE, |term| {
			live_left(term).is_some_and(|left| left.contains("npp-project"))
		});
		assert!(drawn, "{}: {:?}\n{}", bash.display(), live_left(&term), dump(&term));
		assert!(!screen_text(&term).contains("HOSTILE"), "{}: {}", bash.display(), dump(&term));
	}
}

#[test]
fn bash_reports_what_only_the_shell_knows() {
	for bash in bashes() {
		let home = home_for("state", &bash);
		home.write(".bashrc", "NPP_SET='a \"quoted\" \\ value'\n");
		let mut term = start(&bash, &home, &home.dir, PromptStyle::Lean);
		let first = wait_until(&mut term, PATIENCE, |term| live_state(term).is_some());
		assert!(first, "{}: {}", bash.display(), dump(&term));
		let (_, state) = live_state(&term).unwrap();
		let shown = format!("{}: {state:?}", bash.display());
		// Before any command: status 0, no duration.
		assert_eq!((state.status, state.duration_ms), (0, None), "{shown}");
		assert!(state.uid.is_some(), "{shown}");
		let home_dir = home.dir.to_string_lossy();
		assert_eq!(state.env.get("HOME").map(String::as_str), Some(&*home_dir), "{shown}");
		assert!(state.env.contains_key("PATH"), "{shown}");
		assert_eq!(
			state.env.get("NPP_SET").map(String::as_str),
			Some("a \"quoted\" \\ value"),
			"{shown}"
		);
		assert!(!state.env.contains_key("NPP_UNSET"), "{shown}");

		let state = next_state(&mut term, &bash, "false | true");
		let shown = format!("{}: {state:?}", bash.display());
		assert_eq!((state.status, state.pipestatus.as_slice()), (0, &[1, 0][..]), "{shown}");
		assert!(state.duration_ms.is_some(), "{shown}");

		let state = next_state(&mut term, &bash, "sleep 1.1 || sleep 1");
		let shown = format!("{}: {state:?}", bash.display());
		assert!(state.pipestatus.is_empty(), "{shown}");
		assert!(state.duration_ms.is_some_and(|ms| ms >= 1000), "{shown}");

		let state = next_state(&mut term, &bash, "false");
		assert_eq!(state.status, 1, "{}: {state:?}", bash.display());
		// An empty line runs nothing: the status stays, no duration.
		let state = next_state(&mut term, &bash, "");
		assert_eq!((state.status, state.duration_ms), (1, None), "{}: {state:?}", bash.display());

		let state = next_state(&mut term, &bash, "sleep 30 &");
		assert_eq!(state.jobs, 1, "{}: {state:?}", bash.display());
		let state = next_state(&mut term, &bash, "kill %1; wait");
		assert_eq!(state.jobs, 0, "{}: {state:?}", bash.display());

		// The variables that tell bash about the prompt are the shell's alone.
		next_state(
			&mut term,
			&bash,
			"sh -c 'echo CHILD-[${TERN_PROMPT_COLUMNS-}${TERN_PROMPT_ENV-}]'; echo \
			 SHELL-[${TERN_PROMPT_ENV-}]",
		);
		let text = screen_text(&term);
		assert!(
			text.contains("CHILD-[]") && text.contains("SHELL-[]"),
			"{}: {}",
			bash.display(),
			dump(&term)
		);
	}
}

#[test]
fn bash_colors_the_prompt_character_by_the_last_status() {
	for bash in bashes() {
		let home = home_for("status", &bash);
		// The user's `set -u` changes nothing.
		home.write(".bashrc", "set -u\n");
		let mut term = start(&bash, &home, &home.dir, PromptStyle::Lean);
		assert!(
			wait_until(&mut term, PATIENCE, |term| live_prompt_char(term).is_some()),
			"{}: {}",
			bash.display(),
			dump(&term)
		);
		let (first_row, ok) = live_prompt_char(&term).unwrap();
		// After a failure the character takes the error color.
		run(&mut term, "false");
		let failed = wait_until(&mut term, PATIENCE, |term| {
			live_prompt_char(term).is_some_and(|(row, run)| row > first_row && run.fg != ok.fg)
		});
		assert!(failed, "{}: {}", bash.display(), dump(&term));
		let (failed_row, error) = live_prompt_char(&term).unwrap();
		// An empty line runs nothing, so the status stays.
		run(&mut term, "");
		let kept = wait_until(&mut term, PATIENCE, |term| {
			live_prompt_char(term).is_some_and(|(row, run)| row > failed_row && run.fg == error.fg)
		});
		assert!(kept, "{}: {}", bash.display(), dump(&term));
		let (kept_row, _) = live_prompt_char(&term).unwrap();
		// The next success puts it back; TERN_PROMPT_COLUMNS is the shell's
		// alone, its commands never see it.
		run(&mut term, "echo SEEN-${TERN_PROMPT_COLUMNS:+set}-");
		let recovered = wait_until(&mut term, PATIENCE, |term| {
			live_prompt_char(term).is_some_and(|(row, run)| row > kept_row && run.fg == ok.fg)
		});
		assert!(recovered, "{}: {}", bash.display(), dump(&term));
		let text = screen_text(&term);
		assert!(
			text.contains("SEEN--") && !text.contains("unbound"),
			"{}: {}",
			bash.display(),
			dump(&term)
		);
	}
}

#[test]
fn bash_keeps_the_bar_current_while_its_command_runs_and_sends_one_per_prompt() {
	for bash in bashes() {
		let home = home_for("count", &bash);
		let mut term = start(&bash, &home, &home.dir, PromptStyle::Lean);
		assert!(
			wait_until(&mut term, PATIENCE, |term| live_bar(term).is_some()),
			"{}: {}",
			bash.display(),
			dump(&term)
		);
		// The `read` runs until the test opens the gate (by its full path:
		// `cd /` runs first).
		let gate = home.dir.join("gate");
		fifo(&gate);
		let read = format!("read <'{}'", gate.display());
		let lines = ["true", "echo one", "false", "cd /", "", &read];
		for line in lines {
			let (row, _) = live_bar(&term).unwrap();
			let before = bars(&term).len();
			run(&mut term, line);
			if line.starts_with("read") {
				// While the command runs its prompt's bar stays current.
				let running = wait_until(&mut term, PATIENCE, |term| !term.screen().prompt_bar_up());
				assert!(running, "{}: {line:?} did not start: {}", bash.display(), dump(&term));
				assert_eq!(
					live_bar(&term).map(|(row, _)| row),
					Some(row),
					"{}: the bar left {line:?}: {}",
					bash.display(),
					dump(&term)
				);
				std::fs::write(&gate, "\n").expect("opens the gate");
			}
			// The next prompt's bar takes over; the earlier one collapses.
			let next = wait_until(&mut term, PATIENCE, |term| {
				bars(term).len() > before && term.screen().prompt_bar_up()
			});
			assert!(next, "{}: no prompt after {line:?}: {}", bash.display(), dump(&term));
			assert_eq!(
				term.screen().prompt_bar(row).map(|row_bar| row_bar.state),
				Some(BarState::Collapsed),
				"{}: after {line:?}: {}",
				bash.display(),
				dump(&term)
			);
		}
		// Nothing more arrives, and only the last prompt's bar is live.
		wait_until(&mut term, Duration::from_millis(500), |_| false);
		let all = bars(&term);
		assert_eq!(all.len(), lines.len() + 1, "{}: {}", bash.display(), dump(&term));
		let live: Vec<bool> = all.iter().map(|(_, row_bar)| row_bar.live()).collect();
		let mut expected = vec![false; lines.len()];
		expected.push(true);
		assert_eq!(live, expected, "{}: {}", bash.display(), dump(&term));
	}
}

#[test]
fn bash_follows_the_control_file_from_prompt_to_prompt() {
	for bash in bashes() {
		let home = home_for("control", &bash);
		home.write(".bashrc", "PS1='PLAIN> '\n");
		let control = home.dir.join("prompt-control");
		set_control(&control, PromptStyle::Lean);
		let extra = [("TERN_PROMPT_FILE".to_owned(), control.to_string_lossy().into_owned())];
		// Started as `imported`, the file says lean: the first prompt is
		// already native, two blank columns.
		let mut term = start_with(&bash, &home, &home.dir, PromptStyle::Imported, &extra);
		let native = |term: &Terminal, after: Option<u16>, columns: u16| {
			prompt_after(term, after).is_some_and(|(row, text)| {
				text.trim().is_empty() && term.screen().cursor_cell() == Some((row, columns))
			})
		};
		let first = wait_until(&mut term, PATIENCE, |term| native(term, None, 2));
		assert!(first, "{}: {}", bash.display(), dump(&term));
		let (row, _) = prompt_after(&term, None).unwrap();
		// `imported`: the user's own prompt, marked.
		set_control(&control, PromptStyle::Imported);
		run(&mut term, "true");
		let own = wait_until(&mut term, PATIENCE, |term| {
			prompt_after(term, Some(row)).is_some_and(|(_, text)| text.starts_with("PLAIN> "))
		});
		assert!(own, "{}: {}", bash.display(), dump(&term));
		let (row, _) = prompt_after(&term, None).unwrap();
		// Another preset, with its own width.
		set_control(&control, PromptStyle::Classic);
		let columns = columns(PromptStyle::Classic).unwrap();
		run(&mut term, "true");
		let classic = wait_until(&mut term, PATIENCE, |term| native(term, Some(row), columns));
		assert!(classic, "{}: {}", bash.display(), dump(&term));
		let (row, _) = prompt_after(&term, None).unwrap();
		// Without the file the spawn's style applies again.
		std::fs::remove_file(&control).expect("remove control file");
		run(&mut term, "true");
		let spawned = wait_until(&mut term, PATIENCE, |term| {
			prompt_after(term, Some(row)).is_some_and(|(_, text)| text.starts_with("PLAIN> "))
		});
		assert!(spawned, "{}: {}", bash.display(), dump(&term));
	}
}

#[test]
fn bash_reports_its_state_with_its_own_prompt_too() {
	// So that Tern can show any preset over it (a preview while the user
	// hovers a style in Settings).
	for bash in bashes() {
		let home = home_for("imported-state", &bash);
		home.write(".bashrc", "PS1='PLAIN> '\n");
		let mut term = start(&bash, &home, &home.dir, PromptStyle::Imported);
		let up = wait_until(&mut term, PATIENCE, |term| {
			prompt_after(term, None).is_some_and(|(_, text)| text.starts_with("PLAIN> "))
		});
		assert!(up, "{}: {}", bash.display(), dump(&term));
		run(&mut term, "false");
		let (row, _) = prompt_after(&term, None).unwrap();
		let again = wait_until(&mut term, PATIENCE, |term| {
			prompt_after(term, Some(row)).is_some_and(|(_, text)| text.starts_with("PLAIN> "))
		});
		assert!(again, "{}: {}", bash.display(), dump(&term));
		term
			.screen_mut()
			.set_prompt_config(PromptConfig { style: PromptStyle::Lean, ..PromptConfig::default() });
		let drawn = wait_until(&mut term, PATIENCE, |term| {
			live_state(term).is_some_and(|(_, state)| state.status == 1)
		});
		assert!(drawn, "{}: {:?} {}", bash.display(), live_state(&term), dump(&term));
	}
}

#[test]
fn bash_imported_draws_no_bar_but_marks_its_own_prompt() {
	for bash in bashes() {
		let home = home_for("imported", &bash);
		home.write(".bashrc", "PS1='PLAIN> '\n");
		let mut term = start(&bash, &home, &home.dir, PromptStyle::Imported);
		let marked = wait_until(&mut term, PATIENCE, |term| marked_prompts(term, "PLAIN>") == 1);
		assert!(marked, "{}: {}", bash.display(), dump(&term));
		run(&mut term, "true");
		let again = wait_until(&mut term, PATIENCE, |term| marked_prompts(term, "PLAIN>") == 2);
		assert!(again, "{}: {}", bash.display(), dump(&term));
		assert!(bars(&term).is_empty(), "{}: {}", bash.display(), dump(&term));
	}
}

#[test]
fn bash_marks_the_prompt_its_prompt_command_sets_at_every_prompt() {
	for bash in bashes() {
		let home = home_for("theme-marks", &bash);
		// A theme's prompt command: PS1 is new at every prompt, without the
		// marks the integration put into the one it found.
		home.write(".bashrc", "PROMPT_COMMAND='PS1=\"x\\$ \"'\n");
		let mut term = start_plain(&bash, &home, &[]);
		let marked = wait_until(&mut term, PATIENCE, |term| marked_prompts(term, "x$") == 1);
		assert!(marked, "{}: {}", bash.display(), dump(&term));
		run(&mut term, "true");
		let again = wait_until(&mut term, PATIENCE, |term| marked_prompts(term, "x$") == 2);
		assert!(again, "{}: {}", bash.display(), dump(&term));
	}
}

#[test]
fn bash_reports_the_line_typed_when_its_history_skips_it() {
	for bash in bashes() {
		let home = home_for("history", &bash);
		home.write(".bashrc", "PS1='PLAIN> '\nHISTCONTROL=ignorespace\n");
		let mut term = start_plain(&bash, &home, &[]);
		let up = wait_until(&mut term, PATIENCE, |term| prompt_after(term, None).is_some());
		assert!(up, "{}: {}", bash.display(), dump(&term));
		// Each line typed, and the command line bash reports for it.
		let lines = [
			("echo one", "echo one"),
			// Not recorded, for its leading blank: the last history entry is
			// still `echo one`.
			(" echo two", "echo two"),
			("HISTCONTROL=ignoreboth", "HISTCONTROL=ignoreboth"),
			("echo three | cat", "echo three | cat"),
			// Not recorded either, as a repeat: the last entry is the line.
			("echo three | cat", "echo three | cat"),
			(" echo four", "echo four"),
			("set +o history", "set +o history"),
			("echo five", "echo five"),
		];
		for (line, reported) in lines {
			let (row, _) = prompt_after(&term, None).expect("a prompt is up");
			run(&mut term, line);
			let next = wait_until(&mut term, PATIENCE, |term| prompt_after(term, Some(row)).is_some());
			assert!(next, "{}: no prompt after {line:?}: {}", bash.display(), dump(&term));
			assert_eq!(
				started(&mut term),
				[reported],
				"{}: after {line:?}: {}",
				bash.display(),
				dump(&term)
			);
		}
	}
}

#[test]
fn bash_titles_the_window_with_the_whole_line_typed() {
	for bash in bashes() {
		let home = home_for("title", &bash);
		home.write(".bashrc", "PS1='PLAIN> '\n");
		let mut term = start_plain(&bash, &home, &[]);
		let up = wait_until(&mut term, PATIENCE, |term| prompt_after(term, None).is_some());
		assert!(up, "{}: {}", bash.display(), dump(&term));
		// The `read` runs until the test opens the gate.
		fifo(&home.dir.join("gate"));
		let line = "read <gate && true";
		run(&mut term, line);
		let titled = wait_until(&mut term, PATIENCE, |term| term.title() == line);
		assert!(titled, "{}: titled {:?}: {}", bash.display(), term.title(), dump(&term));
		std::fs::write(home.dir.join("gate"), "\n").expect("opens the gate");
	}
}

/// Tab after a history search keeps the line it found: the cursor rests at
/// the start of the match, so Tern's list (command names for the empty word
/// there) never opens, and readline's own completion has the key.
#[test]
fn bash_tab_after_a_history_search_keeps_the_found_line() {
	for bash in bashes() {
		let home = home_for("search-tab", &bash);
		home.write(".bashrc", "PS1='PLAIN> '\nhistory -s 'echo found-it'\n");
		let complete = [("TERN_COMPLETE".to_owned(), "1".to_owned())];
		let mut term = start_plain(&bash, &home, &complete);
		let up = wait_until(&mut term, PATIENCE, |term| prompt_after(term, None).is_some());
		assert!(up, "{}: {}", bash.display(), dump(&term));
		term.write(b"\x12echo f");
		let found = wait_until(&mut term, PATIENCE, |term| {
			screen_text(term).contains("search)`echo f': echo found-it")
		});
		assert!(found, "{}: {}", bash.display(), dump(&term));
		term.write(b"\t\r");
		let ran = wait_until(&mut term, PATIENCE, |term| {
			screen_text(term)
				.lines()
				.any(|line| line.trim_end() == "found-it")
		});
		assert!(ran, "{}: {}", bash.display(), dump(&term));
		let events = term.events();
		assert!(
			!events
				.iter()
				.any(|event| matches!(event, Event::Completion(_))),
			"{}: asked for a list: {}",
			bash.display(),
			dump(&term)
		);
		let reported: Vec<_> = events
			.into_iter()
			.filter_map(|event| match event {
				Event::CommandStarted { cmdline, .. } => Some(cmdline),
				_ => None,
			})
			.collect();
		assert!(
			matches!(reported.as_slice(), [line] if line.trim_end() == "echo found-it"),
			"{}: reported {reported:?}: {}",
			bash.display(),
			dump(&term)
		);
	}
}

#[test]
fn bash_completes_with_tab_whatever_its_version() {
	for bash in bashes() {
		let home = home_for("tab", &bash);
		home.write(".bashrc", "PS1='PLAIN> '\n");
		home.write("only-file", "its-contents\n");
		// Native completion, as the daemon asks for it: bash 4 and later give
		// it Tab, an older bash (macOS's 3.2) cannot and keeps readline's.
		let complete = [("TERN_COMPLETE".to_owned(), "1".to_owned())];
		let mut term = start_plain(&bash, &home, &complete);
		let up = wait_until(&mut term, PATIENCE, |term| prompt_after(term, None).is_some());
		assert!(up, "{}: {}", bash.display(), dump(&term));
		term.write(b"cat onl\t");
		let completed =
			wait_until(&mut term, PATIENCE, |term| screen_text(term).contains("cat only-file"));
		assert!(completed, "{}: {}", bash.display(), dump(&term));
		term.write(b"\r");
		let ran = wait_until(&mut term, PATIENCE, |term| screen_text(term).contains("its-contents"));
		assert!(ran, "{}: {}", bash.display(), dump(&term));
		// The key's own command is no command line: the one line run is.
		let reported = started(&mut term);
		assert!(
			matches!(reported.as_slice(), [line] if line.trim_end() == "cat only-file"),
			"{}: reported {reported:?}: {}",
			bash.display(),
			dump(&term)
		);
		assert!(
			!screen_text(&term).contains("cannot find keymap"),
			"{}: {}",
			bash.display(),
			dump(&term)
		);
	}
}
