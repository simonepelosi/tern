//! A side question's note, in the roles of omp's `/btw` notes
//! (`omp.btw.note`): `btw` and the question over the answer, or folded to one
//! line (`omp.btw.note.folded`).

use tern_sdk::ui::{self, Actions, MenuItem, Node, Span};

use super::{Action, AsideAction};
use crate::{
	model::{Aside, AsideStatus},
	msg::Msg,
};

/// Something the note offers: a tool in its corner, and an entry of its
/// context and hold menus.
struct Tool {
	/// Its action name.
	act:    &'static str,
	/// Its icon.
	icon:   &'static str,
	/// Its name.
	label:  String,
	/// What it does.
	action: AsideAction,
}

impl Tool {
	/// What `aside`'s note offers.
	fn all(aside: &Aside) -> Vec<Self> {
		let mut tools = Vec::with_capacity(3);
		if !aside.answer.trim().is_empty() {
			tools.push(Self {
				act:    "btw-copy",
				icon:   "copy",
				label:  stencil_i18n::tr!("view_transcript.copy_reply").into_owned(),
				action: AsideAction::Copy,
			});
		}
		if aside.status == AsideStatus::Live {
			tools.push(Self {
				act:    "btw-stop",
				icon:   "stop",
				label:  stencil_i18n::tr!("view_dock.stop").into_owned(),
				action: AsideAction::Stop,
			});
		}
		if !aside.folded {
			tools.push(Self {
				act:    "btw-fold",
				icon:   "x",
				label:  stencil_i18n::tr!("view_btw.fold").into_owned(),
				action: AsideAction::Fold(true),
			});
		}
		tools
	}

	/// The menus offering `tools`.
	fn menus(tools: &[Self]) -> Actions {
		tools.iter().fold(Actions::new(), |actions, tool| {
			let item = MenuItem::new(tool.act, tool.label.as_str()).icon(tool.icon);
			actions.menu(item.clone()).hold(item)
		})
	}

	/// Its icon in the note `entry`'s corner.
	fn node(&self, entry: u64) -> Node<Msg> {
		ui::icon(self.icon)
			.key(self.act)
			.role("omp.btw.note.tool")
			.title(self.label.as_str())
			.aria(self.label.as_str())
			.actions(Actions::new().click(self.act))
			.on_click(Msg::Transcript(Action::Aside(entry, self.action)))
			.into()
	}
}

/// The note of `aside`, entry `entry`, keyed `key`.
pub fn node(aside: &Aside, entry: u64, key: &str) -> Node<Msg> {
	let tools = Tool::all(aside);
	let menus = Tool::menus(&tools);
	let tag = || Span::new("btw").style("accent");
	if aside.folded {
		let open = Msg::Transcript(Action::Aside(entry, AsideAction::Fold(false)));
		let row = ui::row()
			.key(key)
			.role("omp.btw.note.folded")
			.gap("sm")
			.align("center")
			.title(stencil_i18n::tr!("view_btw.show").into_owned())
			.actions(menus.click("btw-expand"))
			.on_click(open)
			.child(ui::icon("chev-r").key("chev"))
			.child(
				ui::text([tag(), Span::new("  "), Span::new(aside.question.as_str())])
					.key("topic")
					.role("omp.btw.note.topic")
					.truncate("end")
					.lines(1u32),
			);
		return tools
			.iter()
			.fold(row, |row, tool| {
				row.on_action(tool.act, Msg::Transcript(Action::Aside(entry, tool.action)))
			})
			.into();
	}
	let live = aside.status == AsideStatus::Live;
	let mut note = ui::col()
		.key(key)
		.role("omp.btw.note")
		.gap("sm")
		.actions(menus)
		.child(
			ui::row()
				.key("head")
				.role("omp.btw.note.head")
				.gap("sm")
				.align("start")
				.child(ui::text(tag()).key("tag").role("omp.btw.note.tag"))
				.child(
					ui::md(aside.question.as_str())
						.key("question")
						.role("omp.btw.note.question"),
				)
				.child(
					ui::row()
						.key("tools")
						.role("omp.btw.note.tools")
						.gap("xs")
						.align("center")
						.children(tools.iter().map(|tool| tool.node(entry))),
				),
		);
	for tool in &tools {
		note = note.on_action(tool.act, Msg::Transcript(Action::Aside(entry, tool.action)));
	}
	let answer = aside.answer.trim();
	if !answer.is_empty() {
		note = note.child(
			ui::col()
				.key("turn")
				.role("omp.btw.note.turn")
				.gap("sm")
				.child(ui::md(answer).key("answer").stream(live)),
		);
	}
	let status = |spans: Vec<Span>| {
		ui::text(spans)
			.key("status")
			.role("omp.btw.note.status")
			.wrap("word")
	};
	match &aside.status {
		AsideStatus::Live => {
			let doing = aside.call.as_ref().map_or_else(
				|| stencil_i18n::tr!("view_transcript.thinking"),
				|(_, title)| title.as_str().into(),
			);
			note = note.child(status(vec![
				Span::new("●").style("accent").fx("pulse"),
				Span::new(format!(" {doing}")).style("accent"),
			]));
		},
		AsideStatus::Done if answer.is_empty() => {
			let none = stencil_i18n::tr!("view_tools_generic.no_output").into_owned();
			note = note.child(status(vec![Span::new(none).style("muted")]));
		},
		AsideStatus::Done => {},
		AsideStatus::Stopped => {
			let stopped = stencil_i18n::tr!("view_transcript.interrupted").into_owned();
			note = note.child(status(vec![Span::new(stopped).style("muted")]));
		},
		AsideStatus::Failed(why) => {
			note = note.child(
				ui::text(Span::new(why.as_str()).style("error"))
					.key("error")
					.role("omp.btw.error")
					.wrap("word"),
			);
		},
	}
	note.into()
}
