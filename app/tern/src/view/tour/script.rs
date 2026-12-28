//! What the tour says and does, step by step.

use stencil_i18n::tr;

use super::{Act, Step};
use crate::view::commands::Command;

/// A step: its words, what it opens first, what it lights, what Next does
/// and what shows once that is done.
macro_rules! step {
	($title:literal, $text:literal, $first:expr, $at:expr, $act:expr, $until:expr) => {
		Step {
			title: || tr!($title),
			text:  || tr!($text),
			first: $first,
			at:    $at,
			act:   $act,
			until: $until,
		}
	};
}

/// The focused pane.
const PANE: &[&str] = &[".tn-pane.on"];
/// An agent chat's composer.
const COMPOSER: &str = ".tn-pane.on [data-composer-part=composer]";
/// The command, its question and all three permission choices.
const APPROVE: &str = ".tn-pane.on [data-role='omp.overlay.permission']";

/// The script.
pub(super) const STEPS: &[Step] = &[
	step!("tour.hello.title", "tour.hello.text", Act::Tell, &[], Act::Tell, None),
	step!(
		"tour.terminal.title",
		"tour.terminal.text",
		Act::Tell,
		PANE,
		Act::Type("cd ~/hello-tern && ls"),
		None
	),
	step!(
		"tour.run.title",
		"tour.run.text",
		Act::Tell,
		PANE,
		Act::Type("python3 src/greet.py"),
		None
	),
	step!(
		"tour.new.title",
		"tour.new.text",
		Act::Tell,
		&["#tn-ph-tools .ph-add"],
		Act::Tap,
		Some(".ps-tiles")
	),
	step!(
		"tour.agent.title",
		"tour.agent.text",
		Act::Tell,
		&["[data-key=agent]"],
		Act::Tap,
		Some(COMPOSER)
	),
	step!(
		"tour.ask.title",
		"tour.ask.text",
		Act::Tell,
		&[COMPOSER],
		Act::Say("Make the greeting friendlier"),
		Some(APPROVE)
	),
	step!("tour.approve.title", "tour.approve.text", Act::Tell, &[APPROVE], Act::Tell, None),
	step!(
		"tour.bell.title",
		"tour.bell.text",
		Act::Tell,
		&["#tn-ph-tools .tn-ib-badge"],
		Act::Tell,
		None
	),
	step!("tour.git.title", "tour.git.text", Act::Run(Command::NewGitBlock), PANE, Act::Tell, None),
	step!(
		"tour.files.title",
		"tour.files.text",
		Act::Run(Command::Files),
		&["#tn-files"],
		Act::Tell,
		None
	),
	step!(
		"tour.notes.title",
		"tour.notes.text",
		Act::Open("Notes/welcome.md"),
		PANE,
		Act::Tell,
		None
	),
	step!(
		"tour.database.title",
		"tour.database.text",
		Act::Open("Data/music.db"),
		PANE,
		Act::Tell,
		None
	),
	step!(
		"tour.notebook.title",
		"tour.notebook.text",
		Act::Open("Notebooks/tour.ipynb"),
		PANE,
		Act::Tell,
		None
	),
	step!(
		"tour.board.title",
		"tour.board.text",
		Act::Run(Command::NewBoardBlock),
		PANE,
		Act::Tell,
		None
	),
	step!(
		"tour.browser.title",
		"tour.browser.text",
		Act::Run(Command::NewBrowserBlock),
		PANE,
		Act::Tell,
		None
	),
	step!(
		"tour.canvas.title",
		"tour.canvas.text",
		Act::Run(Command::NewCanvasBlock),
		PANE,
		Act::Tell,
		None
	),
	step!(
		"tour.processes.title",
		"tour.processes.text",
		Act::Run(Command::NewTaskManagerBlock),
		PANE,
		Act::Tell,
		None
	),
	step!(
		"tour.drawer.title",
		"tour.drawer.text",
		Act::Tell,
		&["#tn-ph-menu"],
		Act::Tap,
		Some("#tn-drawer.tn-dw")
	),
	step!("tour.end.title", "tour.end.text", Act::Tell, &[], Act::Tell, None),
];
