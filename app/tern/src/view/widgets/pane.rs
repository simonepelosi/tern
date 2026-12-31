//! What the focused pane's widgets say ([`Facts`]): its directory, branch,
//! last command, scrollback and grid size, or, for a focused image or 3D
//! model block, that file's facts in their places.
//!
//! The phone's top bar reads the same pane status ([`status`]).

use stencil_i18n::tr;

use super::Tern;
use crate::session::{Session, duration, place::Place};

/// The focused pane's status, as the pane widgets and the phone's top bar
/// say it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
	/// The focused pane (another pane's run state shows at once).
	pub pane:    u64,
	/// Working directory as the window names it.
	pub place:   Place,
	/// Its git summary.
	pub git:     Option<crate::gitinfo::Summary>,
	/// The running command.
	pub running: Option<String>,
	/// The pane is [busy](crate::session::Pane::busy).
	pub busy:    bool,
	/// The last command: status and duration.
	pub last:    Option<(i32, String)>,
	/// Scrollback lines.
	pub lines:   usize,
	/// Grid size.
	pub size:    (u16, u16),
}

/// The focused pane's status.
pub fn status(s: &Session) -> Status {
	s.focused().map_or_default(|p| Status {
		pane:    p.id,
		place:   s.place(p),
		git:     s.git_of(p.id).cloned(),
		running: p
			.commands
			.running
			.as_ref()
			.map(|r| r.line.clone())
			.filter(|l| !l.is_empty()),
		busy:    p.busy(),
		last:    p
			.commands
			.last
			.as_ref()
			.map(|l| (l.status, duration(l.took))),
		lines:   p.navigable().map_or_default(|t| t.screen().history_len()),
		size:    p
			.term
			.as_ref()
			.map_or_default(|t| (t.screen().cols(), t.screen().rows())),
	})
}

/// A line of text and its tooltip.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
	/// What shows.
	pub text:  String,
	/// The tooltip.
	pub title: String,
}

impl Line {
	/// `text` titled `title`.
	fn new(text: impl Into<String>, title: impl Into<String>) -> Self {
		Self { text: text.into(), title: title.into() }
	}
}

/// What the Last command widget says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Run {
	/// The command line, or how the last one ended (`✓ 412ms`).
	pub line: Line,
	/// `ok` or `bad` for an ended command.
	pub tone: Option<&'static str>,
	/// A command runs and works: the live dot shows.
	pub live: bool,
	/// Shows at once rather than morphing from what it said: a command
	/// starting, another pane's state, an image's readout.
	pub snap: bool,
}

/// What the pane widgets show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
	/// The pane they speak of.
	pub pane:  u64,
	/// The Directory widget's.
	pub cwd:   Line,
	/// The Branch widget's.
	pub git:   Option<crate::gitinfo::Summary>,
	/// The Last command widget's.
	pub run:   Run,
	/// The Scrollback widget's.
	pub lines: Line,
	/// The Grid size widget's.
	pub size:  Line,
}

/// The pane widgets' facts now; `was`: the last ones shown (the same
/// pane's command line morphs into how it ended).
pub fn facts(app: &Tern, was: Option<&Facts>) -> Facts {
	if let Some(view) = app.session.focus_id().and_then(|id| {
		app.stage
			.registered::<stencil_editor::FileHandle>(id)
			.and_then(|handle| handle.view(&app.ui))
			.map(|v| (id, v))
	}) {
		let (id, view) = view;
		if let Some(image) = view.image_facts(&app.ui) {
			return image_facts(&app.ui, id, &image);
		}
		if let Some(model) = view.model_facts(&app.ui) {
			return model_facts(id, &model);
		}
	}
	let s = status(&app.session);
	let snap = s.running.is_some() || was.is_none_or(|was| was.pane != s.pane);
	let (tone, line) = match (&s.running, &s.last) {
		(Some(line), _) => (None, Line::new(line.clone(), line.clone())),
		(None, Some((0, took))) => (
			Some("ok"),
			Line::new(
				format!("✓ {took}"),
				tr!("widgets.pane.last_command_finished_in", took = stencil_i18n::Arg::display(&took),),
			),
		),
		(None, Some((status, took))) => (
			Some("bad"),
			Line::new(
				format!("✗ {status} · {took}"),
				tr!(
					"widgets.pane.last_command_failed_with_after",
					status = stencil_i18n::Arg::display(&status),
					took = stencil_i18n::Arg::display(&took),
				),
			),
		),
		(None, None) => (None, Line::default()),
	};
	let lines = match s.lines {
		0 => String::new(),
		1 => tr!("widgets.pane.label_1_line").into_owned(),
		n => tr!("widgets.pane.lines", n = stencil_i18n::Arg::display(&n)),
	};
	let size = if s.size.0 > 0 {
		format!("{}×{}", s.size.0, s.size.1)
	} else {
		String::new()
	};
	Facts {
		pane:  s.pane,
		cwd:   Line::new(s.place.label.clone(), s.place.path.clone()),
		git:   s.git,
		run:   Run { line, tone, live: s.running.is_some() && s.busy, snap },
		lines: Line::new(lines, tr!("widgets.cards_lines.scrollback")),
		size:  Line::new(size, tr!("widgets.pane.columns_by_rows")),
	}
}

/// An image block's facts: format and file size, the pixel under the
/// pointer (or the frame), dimensions and zoom.
fn image_facts(doc: &stencil_ui::Document, pane: u64, facts: &stencil_editor::ImageFacts) -> Facts {
	let (text, title) = match (facts.readout(), facts.frame) {
		(Some(readout), _) => {
			let chord: stencil_ui::Shortcut = "shift+cmd+c".parse().expect("image chord parses");
			let press = stencil_ui::KeyPress::new(chord.key, chord.mods);
			let title = if crate::view::keys::kept_in_file(doc, doc.root(), &press) {
				tr!("widgets.pane.pixel_under_pointer_plain")
			} else {
				let shortcut = crate::view::keymap::label(&crate::view::keymap::caps(&[chord]));
				tr!("widgets.pane.pixel_under_pointer", shortcut = shortcut).into()
			};
			(readout, title)
		},
		(None, Some((at, of))) => (
			tr!(
				"widgets.pane.frame",
				at = stencil_i18n::Arg::display(&at),
				of = stencil_i18n::Arg::display(&of),
			),
			tr!("widgets.pane.image_frame"),
		),
		(None, None) => (String::new(), std::borrow::Cow::Borrowed("")),
	};
	Facts {
		pane,
		cwd: Line::new(
			format!("{} · {}", facts.kind(), stencil_editor::human_size(facts.bytes)),
			tr!("widgets.pane.format_and_size"),
		),
		git: None,
		// The readout follows the pointer: it never morphs.
		run: Run { line: Line::new(text, title), tone: None, live: false, snap: true },
		lines: Line::new(
			format!("{} × {}", facts.width, facts.height),
			tr!("widgets.pane.dimensions"),
		),
		size: Line::new(format!("{:.0}%", facts.zoom), tr!("widgets.screen.zoom")),
	}
}

/// A 3D model block's facts: format and file size, its vertices and what it
/// draws.
fn model_facts(pane: u64, facts: &stencil_editor::ModelFacts) -> Facts {
	let kind = if facts.format.is_empty() {
		tr!("widgets.pane.model_3d")
	} else {
		std::borrow::Cow::Borrowed(facts.format)
	};
	let (lines, size) = if facts.format.is_empty() {
		(Line::default(), Line::default())
	} else {
		(
			Line::new(facts.vertex_count(), tr!("widgets.pane.vertices")),
			Line::new(facts.primitives(), tr!("widgets.pane.primitives")),
		)
	};
	Facts {
		pane,
		cwd: Line::new(
			format!("{kind} · {}", stencil_editor::human_size(facts.bytes)),
			tr!("widgets.pane.format_and_size"),
		),
		git: None,
		run: Run::default(),
		lines,
		size,
	}
}
