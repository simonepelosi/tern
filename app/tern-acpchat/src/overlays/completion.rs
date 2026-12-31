//! Completions for the composer (← Hermes `completion.tsx`): `/` at the
//! start of the draft lists local and agent commands; an `@token` lists the
//! working directory's files. A caret-anchored list (`omp.autocomplete`):
//! ↑/↓ move, Tab accepts, Enter accepts a row that changes the token (else
//! the draft is sent), Esc closes. Once the draft reads `/command ` and the
//! agent's command takes input, its `input.hint` shows as ghost text until
//! an argument is typed.

use std::path::Path;

use stencil_acp::acp;
use stencil_textbuf::trigger::{self, Start};
use tern_sdk::{Key, Node, ui};

use crate::{
	composer::Composer,
	files::Files,
	msg::Msg,
	overlay::{Action, item_key},
};

/// The completion list's key in `layer` (its events arrive as
/// `Msg::Overlay(KEY, …)`).
pub const KEY: &str = "complete";
/// The most rows offered.
const LIMIT: usize = 50;

/// A command the `/` list can offer, local or the agent's.
pub struct Command {
	/// The name typed after `/`.
	pub name:  String,
	/// What it does.
	pub about: String,
	/// Its icon.
	pub icon:  &'static str,
}

/// One row.
struct Row {
	/// What replaces the token.
	text:   String,
	/// What the row shows.
	label:  String,
	/// A dim second column.
	detail: Option<String>,
	/// Its icon.
	icon:   &'static str,
}

/// The composer's completion list.
#[derive(Default)]
pub struct Completion {
	/// The rows; empty while closed.
	rows:     Vec<Row>,
	/// The highlighted row.
	selected: usize,
	/// The text before the caret the rows answer.
	before:   String,
	/// Where an accepted row replaces the text before the caret (bytes).
	from:     usize,
	/// The query marked in the labels.
	query:    String,
	/// The text before the caret last looked at; `None` before the first.
	asked:    Option<String>,
	/// The input hint of the command the draft names, while no argument is
	/// typed.
	hint:     Option<String>,
}

/// The byte index of UTF-16 offset `at` in `text`.
fn byte_at(text: &str, at: usize) -> usize {
	let mut units = 0;
	for (i, c) in text.char_indices() {
		if units >= at {
			return i;
		}
		units += c.len_utf16();
	}
	text.len()
}

/// The UTF-16 length of `text`.
fn len16(text: &str) -> usize {
	text.encode_utf16().count()
}

/// The `input.hint` of the agent command `before` reads as `/name ` (one
/// space, no argument yet).
fn input_hint(before: &str, agent: &[acp::AvailableCommand]) -> Option<String> {
	let name = before.strip_circumfix('/', ' ')?;
	if name.is_empty() || name.contains(char::is_whitespace) {
		return None;
	}
	let command = agent.iter().find(|c| c.name == name)?;
	match command.input.as_ref()? {
		acp::AvailableCommandInput::Unstructured(input) => Some(input.hint.trim())
			.filter(|h| !h.is_empty())
			.map(str::to_owned),
		_ => None,
	}
}

impl Completion {
	/// Whether the list shows.
	pub const fn is_open(&self) -> bool {
		!self.rows.is_empty()
	}

	/// Looks again when the text before `composer`'s caret changed:
	/// `commands` for a leading `/`, the files of `cwd` for an `@token`.
	/// `agent` is the agent's command list: a draft reading `/name ` for one
	/// with `input.hint` ghosts the hint.
	pub fn update(
		&mut self,
		composer: &Composer,
		commands: &[Command],
		agent: &[acp::AvailableCommand],
		files: &mut Files,
		cwd: &Path,
	) {
		let before = &composer.text[..byte_at(&composer.text, composer.cursor)];
		if self.asked.as_deref() == Some(before) {
			return;
		}
		self.asked = Some(before.to_owned());
		self.rows.clear();
		self.selected = 0;
		self.hint = input_hint(before, agent);
		if before.contains('\n') {
			return;
		}
		if let Some(found) = trigger::find(before, before.len(), "/", Start::Line, None)
			&& found.range.start == 0
		{
			let mut query = found.query;
			let canonical;
			if let Some(skill) = query.strip_prefix("ck-")
				&& !commands.iter().any(|c| c.name.starts_with(query))
				&& commands.iter().any(|c| {
					c.name
						.strip_prefix("ck:")
						.is_some_and(|s| s.starts_with(skill))
				}) {
				canonical = format!("ck:{skill}");
				query = &canonical;
			}
			let ranked = stencil_textbuf::fuzzy::rank(commands.iter(), query, |c| c.name.as_str());
			self.rows = ranked
				.into_iter()
				.take(LIMIT)
				.map(|hit| Row {
					text:   format!("/{} ", hit.item.name),
					label:  hit.item.name.clone(),
					detail: (!hit.item.about.is_empty()).then(|| hit.item.about.clone()),
					icon:   hit.item.icon,
				})
				.collect();
			self.from = 0;
			query.clone_into(&mut self.query);
		} else {
			let Some(found) = trigger::find(before, before.len(), "@", Start::Token, None) else {
				return;
			};
			let start = found.range.start;
			let query = found.query;
			let ranked =
				stencil_textbuf::fuzzy::rank(files.list(cwd).iter(), query, |path| path.as_str());
			self.rows = ranked
				.into_iter()
				.take(LIMIT)
				.map(|hit| Row {
					text:   if hit.item.contains(char::is_whitespace)
						|| hit.item.contains(['\\', '\'', '"'])
					{
						format!("@'{}' ", hit.item.replace('\'', "'\\''"))
					} else {
						format!("@{} ", hit.item)
					},
					label:  hit.item.clone(),
					detail: None,
					icon:   if hit.item.ends_with('/') {
						"folder"
					} else {
						"file"
					},
				})
				.collect();
			self.from = start;
			query
				.rsplit('/')
				.next()
				.unwrap_or(query)
				.clone_into(&mut self.query);
		}
		before.clone_into(&mut self.before);
	}

	/// Agents may advertise commands after the user has already typed `/`.
	pub fn commands_changed(&mut self) {
		if self.asked.as_deref().is_some_and(|s| s.starts_with('/')) {
			self.asked = None;
		}
	}

	/// Hides the list until the text before the caret changes.
	pub fn dismiss(&mut self) {
		self.rows.clear();
	}

	/// The text before the caret with row `i` accepted.
	fn applied(&self, i: usize) -> Option<String> {
		let row = self.rows.get(i)?;
		Some(format!("{}{}", &self.before[..self.from], row.text))
	}

	/// The dim suffix the highlighted row would add at the caret, or the
	/// command's input hint while its argument is still empty.
	pub fn ghost(&self, composer: &Composer) -> String {
		if composer.cursor != len16(&composer.text) {
			return String::new();
		}
		if !self.is_open()
			&& let Some(hint) = &self.hint
			&& self.asked.as_deref() == Some(composer.text.as_str())
		{
			return hint.clone();
		}
		self
			.applied(self.selected)
			.and_then(|next| next.strip_prefix(composer.text.as_str()).map(str::to_owned))
			.unwrap_or_default()
	}

	/// Keys while the list is open; whether the key was used.
	pub fn key_press(&mut self, key: &Key, composer: &mut Composer) -> bool {
		if !self.is_open() {
			return false;
		}
		let count = self.rows.len();
		if key.is("up") {
			self.selected = (self.selected + count - 1) % count;
			true
		} else if key.is("down") {
			self.selected = (self.selected + 1) % count;
			true
		} else if key.is("escape") {
			self.dismiss();
			true
		} else if key.is("tab") {
			self.accept(self.selected, composer)
		} else if key.is("enter") {
			// Enter on a row the draft already reads sends it.
			let changes = self
				.applied(self.selected)
				.is_some_and(|next| next.trim_end() != self.before.trim_end());
			if changes {
				self.accept(self.selected, composer)
			} else {
				self.dismiss();
				false
			}
		} else {
			false
		}
	}

	/// A click on the list: `Select` highlights a row, `Activate` accepts it.
	pub fn action(&mut self, action: &Action, composer: &mut Composer) {
		match action {
			Action::Select(item) => {
				if let Ok(i) = item_key(item).parse::<usize>() {
					self.selected = i;
				}
			},
			Action::Activate(item) => {
				if let Ok(i) = item_key(item).parse::<usize>() {
					self.accept(i, composer);
				}
			},
			_ => {},
		}
	}

	/// Replaces the text before the caret with row `i` accepted; false when
	/// the rows answer older text than the draft's.
	fn accept(&mut self, i: usize, composer: &mut Composer) -> bool {
		let before = &composer.text[..byte_at(&composer.text, composer.cursor)];
		if before != self.before {
			return false;
		}
		let Some(row) = self.rows.get(i) else {
			return false;
		};
		let from = len16(&self.before[..self.from]);
		composer.splice(from, composer.cursor, &row.text);
		self.dismiss();
		true
	}

	/// The list's overlay for `layer`, anchored at `input`'s caret (none
	/// while closed).
	pub fn node(&self, input: &str) -> Option<Node<Msg>> {
		if !self.is_open() {
			return None;
		}
		let list_id = format!("layer.{KEY}.select.list");
		let msg = |action: Action| Msg::Overlay(KEY.to_owned(), action);
		let rows = self.rows.iter().enumerate().map(|(i, r)| {
			let mut item = ui::item(r.label.as_str()).key(i).icon(r.icon);
			if let Some(detail) = &r.detail {
				item = item.detail(ui::span(detail.as_str()).style("dim"));
			}
			item
		});
		Some(
			ui::overlay()
				.anchor(ui::Anchor::Caret(input.to_owned()))
				.key(KEY)
				.role("omp.autocomplete")
				.child(
					ui::col().key("select").role("omp.select").child(
						ui::list()
							.key("list")
							.max_lines(8)
							.filter(self.query.as_str())
							.empty(if self.from > 0 {
								stencil_i18n::tr!("overlays_completion.no_files").into_owned()
							} else {
								stencil_i18n::tr!("overlays_completion.no_commands").into_owned()
							})
							.selected(format!("{list_id}.{}", self.selected))
							.on_select(move |item| msg(Action::Select(item.to_owned())))
							.on_activate(move |item| msg(Action::Activate(item.to_owned())))
							.children(rows),
					),
				)
				.into(),
		)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::history::History;

	/// A composer reading `text`, the caret at its end.
	fn composer(text: &str) -> Composer {
		let mut composer = Composer::new(History::default());
		composer.set(text, None);
		composer
	}

	/// The agent's `/review <file>` and plain `/compact`.
	fn agent() -> Vec<acp::AvailableCommand> {
		vec![
			acp::AvailableCommand::new("review", "Review a file").input(
				acp::AvailableCommandInput::Unstructured(acp::UnstructuredCommandInput::new(
					"file to review",
				)),
			),
			acp::AvailableCommand::new("compact", "Compact the context"),
		]
	}

	/// The ghost text after `text` is looked at.
	fn ghost(text: &str) -> String {
		let mut completion = Completion::default();
		let composer = composer(text);
		let commands = [Command {
			name:  "review".to_owned(),
			about: "Review a file".to_owned(),
			icon:  "action",
		}];
		completion.update(&composer, &commands, &agent(), &mut Files::default(), Path::new("/"));
		completion.ghost(&composer)
	}

	#[test]
	fn a_chosen_command_ghosts_its_input_hint_until_an_argument_is_typed() {
		assert_eq!(ghost("/review "), "file to review");
		assert_eq!(ghost("/review a"), "");
		assert_eq!(ghost("/compact "), "", "no input, no hint");
		assert_eq!(ghost("/review"), " ", "the list's own ghost while typing the name");
	}

	#[test]
	fn a_dashed_skill_name_finds_its_namespaced_command_and_late_commands_reopen_the_list() {
		let mut completion = Completion::default();
		let composer = composer("/ck-co");
		completion.update(&composer, &[], &[], &mut Files::default(), Path::new("/"));
		assert!(!completion.is_open(), "the agent listed nothing yet");
		let commands = [
			Command { name: "ck:cook".to_owned(), about: "Cook".to_owned(), icon: "action" },
			Command { name: "cost".to_owned(), about: String::new(), icon: "action" },
		];
		completion.commands_changed();
		completion.update(&composer, &commands, &[], &mut Files::default(), Path::new("/"));
		assert_eq!(completion.rows.first().map(|r| r.label.as_str()), Some("ck:cook"));
	}

	#[test]
	fn accepting_a_file_with_spaces_mentions_only_the_selected_file() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		std::fs::write(root.join("a.mp3"), b"audio").unwrap();
		std::fs::write(root.join("a.mp3 notes.pdf"), b"%PDF").unwrap();
		let mut composer = composer("see @notes");
		let mut completion = Completion::default();
		completion.update(&composer, &[], &[], &mut Files::default(), root);
		assert!(completion.key_press(&Key::named("tab"), &mut composer));
		let prompt =
			crate::prompt::build(&composer.text, root, Vec::new(), &acp::PromptCapabilities::new());
		assert!(matches!(prompt.media.as_slice(), [file] if file.name == "a.mp3 notes.pdf"));
	}

	#[test]
	fn accepting_the_row_leads_to_the_hint() {
		let mut completion = Completion::default();
		let mut composer = composer("/rev");
		let commands = [Command {
			name:  "review".to_owned(),
			about: "Review a file".to_owned(),
			icon:  "action",
		}];
		let agent = agent();
		completion.update(&composer, &commands, &agent, &mut Files::default(), Path::new("/"));
		assert!(completion.key_press(&Key::named("tab"), &mut composer));
		assert_eq!(composer.text, "/review ");
		completion.update(&composer, &commands, &agent, &mut Files::default(), Path::new("/"));
		assert_eq!(completion.ghost(&composer), "file to review");
	}
}
