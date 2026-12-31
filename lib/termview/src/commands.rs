//! Command blocks over the cells ([`Options::command_blocks`]): each shell
//! command reads with its output as one block, a hairline above its prompt
//! dividing it from the one before. The cells never change: output, its
//! selection, finding and folding stay the terminal's, and a program drawing
//! over the main screen runs as it would without them.
//!
//! Under the pointer, a block shows a toolbar at the right end of its
//! prompt's row, where a lens block has its own (which it keeps, this one
//! staying away): how the command ended and how long it ran, Copy command,
//! Copy output and, for output longer than the screen, Fold. What the shell
//! didn't report ([`stencil_term::CommandBlock`]) has no control there. While
//! the prompt is above the view, the toolbar stays at the view's top until
//! the next prompt pushes it out, led by the command itself once none of its
//! rows show: one line of it, cut in the middle, whole in its accessible
//! name, with a tooltip while the line leaves some of it out, a press
//! scrolling back to its prompt. Hosts reach the same actions without the
//! pointer ([`Grid::copy_command`], [`Grid::toggle_fold`]).
//!
//! DOM: `.tv-grid > div.tv-cmds > div.tv-cmd(.first)(.bare)(.gone) >
//! div.tv-cmd-bar`, holding `button.tv-cmd-line(.gone) > span`,
//! `span.tv-cmd-meta(.failed)` and `button.tv-cmd-btn × 3`.

use std::{borrow::Cow, sync::Arc};

use stencil_icons::{Icon, IconHandle};
use stencil_term::{CommandBlock, OutputFold, PromptBar, Screen};
use stencil_ui::{AttrValue, Document, EventKind, NodeId, Tag, css::Property as P};

use crate::{Grid, Length, Terminal, gfx, inline::duration, lend, px};

/// Most characters of a command its toolbar draws: more than the widest one
/// has room for.
const LINE_MAX: usize = 256;

/// Most characters and lines of a command its tooltip is given, so a pasted
/// script isn't laid out whole; the tooltip cuts what is too tall to show.
const TIP_MAX: (usize, usize) = (1200, 24);

/// What [`Grid::copy_command`] copies of a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandPart {
	/// The command line.
	Line,
	/// The whole text it printed, folded lines included.
	Output,
	/// The command line, then on the next line its [`CommandPart::Output`];
	/// the line alone when it printed nothing.
	Both,
}

/// What a block's button or a host's command ([`Grid::copy_command`],
/// [`Grid::copy_command_of`], [`Grid::toggle_fold`]) does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
	/// Copies the command line.
	CopyCommand,
	/// Copies the output's whole text, folded lines included.
	CopyOutput,
	/// Copies the command line and, under it, what
	/// [`Action::CopyOutput`] copies.
	CopyBoth,
	/// Folds the output, or unfolds it.
	Fold,
	/// Scrolls back to the command's prompt.
	Jump,
}

/// Where a block is drawn (px, viewport).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Place {
	/// The top of its prompt, bar included, or the view's if that is lower.
	top:    f32,
	/// Its height, down to the next prompt or the view's end.
	height: f32,
	/// How far below `top` its toolbar's row starts: its prompt's, or the
	/// view's top one once the prompt is above it.
	row:    f32,
}

/// What a block's toolbar shows; nothing of it for a bare prompt.
#[derive(Clone, Debug, Default, PartialEq)]
struct Bar {
	/// A command ran at the prompt, and there is something to show of it.
	ran:    bool,
	/// How it ended.
	meta:   String,
	/// It failed.
	failed: bool,
	/// Its command line can be copied.
	line:   bool,
	/// It printed something to copy.
	output: bool,
	/// Its output's fold, if it has or can have one.
	fold:   Option<OutputFold>,
}

impl Bar {
	/// The toolbar for `command`, or for a prompt no command ran at.
	fn of(command: Option<CommandBlock<'_>>) -> Self {
		let Some(command) = command else {
			return Self::default();
		};
		let took = command.duration_ms.map(duration);
		let (meta, failed) = match command.status {
			Some(status) if status != 0 => {
				let status = status.to_string();
				let ended = match took {
					Some(took) => {
						stencil_i18n::tr!("prompt.status_duration", status = status, duration = took)
					},
					None => status,
				};
				(format!("✕ {ended}"), true)
			},
			_ => (took.unwrap_or_default(), false),
		};
		Self {
			ran: !meta.is_empty() || command.line.is_some() || command.output.is_some(),
			meta,
			failed,
			line: command.line.is_some(),
			output: command.output.is_some(),
			fold: command.fold,
		}
	}
}

/// One block's elements, shown or kept for reuse.
struct Block {
	/// `.tv-cmd`.
	el:      NodeId,
	/// `.tv-cmd-line`, the command itself.
	title:   NodeId,
	/// Its text.
	text:    NodeId,
	/// The command as last shown there; `None` while it doesn't show.
	shown:   Option<Box<str>>,
	/// `.tv-cmd-meta`.
	meta:    NodeId,
	/// The Copy command button.
	line:    NodeId,
	/// The Copy output button.
	output:  NodeId,
	/// The Fold button.
	fold:    NodeId,
	/// The Fold button's icon.
	icon:    IconHandle,
	/// The absolute line of the prompt it stands for, `None` while hidden:
	/// a block keeps its elements, and the pointer over them, as it scrolls.
	prompt:  Option<u64>,
	/// The command to copy with its output, if its line is known.
	command: Option<Arc<PromptBar>>,
	/// Where it was last placed.
	place:   Option<Place>,
	/// The toolbar as last shown.
	bar:     Bar,
	/// Nothing to divide it from shows (`.first`): it is the content's first
	/// or starts above the view.
	first:   bool,
}

impl Block {
	/// Mounts a hidden block of grid `root` in `host`.
	fn mount(ui: &mut Document, host: NodeId, root: NodeId) -> Self {
		let el = ui.create(Tag::Div);
		ui.add_class(el, "tv-cmd");
		ui.add_class(el, "bare");
		ui.add_class(el, "gone");
		ui.append(host, el);
		let bar = ui.create(Tag::Div);
		ui.add_class(bar, "tv-cmd-bar");
		ui.set_attr(bar, "role", "toolbar");
		ui.set_attr(bar, "aria-label", stencil_i18n::tr!("command.toolbar"));
		// Tips open above the floating bar, never over the output below it.
		ui.set_attr(bar, "data-tip-clear", "bar");
		ui.set_attr(bar, "data-tip-side", "above");
		ui.append(el, bar);
		// The bar's presses are its own: none selects cells or takes the keys
		// off the grid.
		ui.on_event(bar, EventKind::PointerDown, |_, ev| {
			ev.stop();
			ev.keep_focus();
		});
		let title = ui.create(Tag::Button);
		ui.add_class(title, "tv-cmd-line");
		ui.add_class(title, "gone");
		ui.set_attr(title, "aria-description", stencil_i18n::tr!("command.jump"));
		ui.append(bar, title);
		ui.on_event(title, EventKind::Click, move |doc, ev| {
			ev.stop();
			act(doc, root, el, Action::Jump);
		});
		let text = ui.create(Tag::Span);
		ui.append(title, text);
		// Only a pointer's move brings up a tooltip, and by then the line is
		// laid out: whether it is cut is read here.
		ui.on_event(title, EventKind::PointerMove, move |doc, _| retip(doc, title, text));
		let meta = ui.create(Tag::Span);
		ui.add_class(meta, "tv-cmd-meta");
		ui.add_class(meta, "gone");
		ui.append(bar, meta);
		let button = |ui: &mut Document, icon: Icon, action: Action| {
			let button = ui.create(Tag::Button);
			ui.add_class(button, "tv-cmd-btn");
			ui.add_class(button, "gone");
			ui.append(bar, button);
			ui.on_event(button, EventKind::Click, move |doc, ev| {
				ev.stop();
				act(doc, root, el, action);
			});
			(button, IconHandle::mount(icon, ui, button))
		};
		let (line, _) = button(ui, Icon::Terminal, Action::CopyCommand);
		name(ui, line, &stencil_i18n::tr!("command.copy_command"));
		let (output, _) = button(ui, Icon::Copy, Action::CopyOutput);
		name(ui, output, &stencil_i18n::tr!("command.copy_output"));
		let (fold, icon) = button(ui, Icon::ValignMiddle, Action::Fold);
		Self {
			el,
			title,
			text,
			shown: None,
			meta,
			line,
			output,
			fold,
			icon,
			prompt: None,
			command: None,
			place: None,
			bar: Bar::default(),
			first: false,
		}
	}

	/// Draws the block at `place` with toolbar `bar`. Whether a button went
	/// with the keyboard's focus on it.
	fn show(&mut self, ui: &mut Document, place: Place, bar: Bar, first: bool) -> bool {
		if self.place != Some(place) {
			if self.place.is_none() {
				ui.remove_class(self.el, "gone");
			}
			ui.style(self.el)
				.set(P::Top, place.top)
				.set(P::Height, place.height)
				.var("--tv-cmd-row", Length::Px(place.row));
			self.place = Some(place);
		}
		if self.first != first {
			ui.toggle_class(self.el, "first", first);
			self.first = first;
		}
		if self.bar == bar {
			return false;
		}
		ui.toggle_class(self.el, "bare", !bar.ran);
		if self.bar.meta != bar.meta {
			ui.set_text(self.meta, &bar.meta);
		}
		ui.toggle_class(self.meta, "failed", bar.failed);
		let mut focused = false;
		for (el, shown) in [
			(self.meta, !bar.meta.is_empty()),
			(self.line, bar.line),
			(self.output, bar.output),
			(self.fold, bar.fold.is_some()),
		] {
			ui.toggle_class(el, "gone", !shown);
			focused |= !shown && ui.focused() == Some(el);
		}
		if let Some(fold) = bar.fold
			&& self.bar.fold != Some(fold)
		{
			let (icon, label) = match fold {
				OutputFold::Open => (Icon::ValignMiddle, stencil_i18n::tr!("command.fold")),
				OutputFold::Folded => (Icon::Unfold, stencil_i18n::tr!("command.unfold")),
			};
			self.icon.show(ui, icon);
			name(ui, self.fold, &label);
		}
		self.bar = bar;
		focused
	}

	/// Leads the toolbar with `command`, or with nothing. Kept as it is while
	/// the command stays the same, as it does scrolling through its output.
	/// Whether the command went with the keyboard's focus on it.
	fn lead(&mut self, ui: &mut Document, command: Option<&str>) -> bool {
		if self.shown.as_deref() == command {
			return false;
		}
		ui.toggle_class(self.title, "gone", command.is_none());
		if let Some(command) = command {
			let line = one_line(command);
			ui.set_text(self.text, &line);
			ui.set_attr(self.title, "title", "");
			ui.set_attr(self.title, "aria-label", command.to_owned());
			ui.set_state(self.title, Tip { short: line != command.trim(), shown: false });
		}
		self.shown = command.map(Into::into);
		command.is_none() && ui.focused() == Some(self.title)
	}

	/// Hides the block, its elements free for another. Whether one of them
	/// had the keyboard's focus.
	fn hide(&mut self, ui: &mut Document) -> bool {
		self.prompt = None;
		if self.place.take().is_none() {
			return false;
		}
		ui.add_class(self.el, "gone");
		ui.focused()
			.is_some_and(|at| ui.inclusive_ancestors(at).any(|n| n == self.el))
	}
}

/// The tooltip of a command button, as its title last had it.
struct Tip {
	/// The button's text leaves some of the command out, however wide it is.
	short: bool,
	/// The title holds the command.
	shown: bool,
}

/// Names icon button `el`, for its tooltip and assistive technology.
fn name(ui: &mut Document, el: NodeId, label: &str) {
	ui.set_attr(el, "title", label.to_owned());
	ui.set_attr(el, "aria-label", label.to_owned());
}

/// Titles command button `button` with its command while its line `text`
/// leaves some of it out, written only when that changes. With all of it
/// there the title is empty rather than gone, or the grid's own (a link
/// under the toolbar) would show.
fn retip(ui: &mut Document, button: NodeId, text: NodeId) {
	let room = ui.content_size(text).w + 0.5;
	let cut = ui
		.node(text)
		.layout()
		.inline
		.as_deref()
		.is_some_and(|inline| inline.paragraph.max_content > room);
	let Some(state) = ui.state_mut::<Tip>(button) else {
		return;
	};
	let show = cut || state.short;
	if std::mem::replace(&mut state.shown, show) == show {
		return;
	}
	let title = ui
		.attr(button, "aria-label")
		.filter(|_| show)
		.and_then(AttrValue::text)
		.map_or_default(|command| tip(&command));
	ui.set_attr(button, "title", title);
}

/// `command` on one line, each run of blanks and line ends a space: both its
/// ends when it is longer than [`LINE_MAX`], no character split.
fn one_line(command: &str) -> String {
	let mut line = String::with_capacity(command.len());
	for word in command.split_whitespace() {
		if !line.is_empty() {
			line.push(' ');
		}
		line.push_str(word);
	}
	let mut starts = xutf::grapheme_indices_str(&line).map(|(at, _)| at);
	if starts.clone().nth(LINE_MAX).is_none() {
		return line;
	}
	let half = LINE_MAX / 2;
	if let (Some(head), Some(tail)) = (starts.clone().nth(half), starts.nth_back(half - 1)) {
		line.replace_range(head..tail, "…");
	}
	line
}

/// `command` as a tooltip's text, cut at [`TIP_MAX`], no character split. Two
/// spaces there set off a shortcut: runs of them keep their width without
/// reading as one.
fn tip(command: &str) -> String {
	let (chars, lines) = TIP_MAX;
	let end = xutf::grapheme_indices_str(command)
		.nth(chars)
		.map_or(command.len(), |(at, _)| at);
	let head = &command[..end];
	let end = head
		.match_indices('\n')
		.nth(lines - 1)
		.map_or(end, |(at, _)| at);
	let shown = if end < command.len() {
		Cow::Owned(format!("{}…", &command[..end]))
	} else {
		Cow::Borrowed(command)
	};
	shown.replace("  ", " \u{a0}")
}

/// A block a draw wants.
struct Want<'a> {
	/// The absolute line of its prompt.
	prompt:  u64,
	/// Where it goes.
	place:   Place,
	/// [`Block::command`].
	command: Option<Arc<PromptBar>>,
	/// What its toolbar shows.
	bar:     Bar,
	/// The command to lead the toolbar with, all its rows above the view.
	lead:    Option<&'a str>,
	/// No divider shows above it.
	first:   bool,
}

/// The newest prompt above a view, kept between draws: a long output is
/// searched for its prompt once, then only the lines that scrolled in.
#[derive(Clone, Copy, Debug)]
struct Above {
	/// [`Screen::history_generation`] when it was searched.
	generation: u64,
	/// The absolute line searched up from.
	top:        u64,
	/// The absolute line of the newest prompt above `top`.
	prompt:     Option<u64>,
}

/// The command blocks of one grid (see the module docs).
pub struct Commands {
	/// `.tv-cmds`, the blocks' host in `.tv-grid`.
	host:       NodeId,
	/// The blocks.
	blocks:     Vec<Block>,
	/// The host's clip height as last applied (px).
	clip:       Option<f32>,
	/// The prompt last found above the view.
	above:      Option<Above>,
	/// [`Screen::history_generation`] when the blocks were placed: the lines
	/// of their prompts are numbered as of then.
	generation: u64,
}

impl Commands {
	/// Mounts the host in `.tv-grid` (`body`), under the surface blocks
	/// (`surfaces`).
	pub fn mount(ui: &mut Document, body: NodeId, surfaces: NodeId) -> Self {
		let host = ui.create(Tag::Div);
		ui.add_class(host, "tv-cmds");
		ui.insert_before(body, host, Some(surfaces));
		Self { host, blocks: Vec::new(), clip: None, above: None, generation: 0 }
	}

	/// Unmounts the blocks. Whether one had the keyboard's focus, which is
	/// the grid's to take.
	#[must_use]
	pub fn unmount(mut self, ui: &mut Document) -> bool {
		let focused = self.hide(ui);
		ui.remove(self.host);
		focused
	}

	/// Hides every block (a reset grid), another screen's rows to come.
	/// Whether one had the keyboard's focus, which is the grid's to take.
	#[must_use]
	pub fn hide(&mut self, ui: &mut Document) -> bool {
		self.above = None;
		let mut focused = false;
		for block in &mut self.blocks {
			focused |= block.hide(ui);
		}
		focused
	}

	/// The range row of the newest prompt above range row `top`: that of the
	/// command whose output is there.
	fn above(&mut self, screen: &Screen, top: i64) -> Option<i64> {
		// The grid's rows change in place: read each time.
		if top > 0
			&& let Some(row) = screen.last_prompt(0..top)
		{
			return Some(row);
		}
		if screen.alt_screen() {
			return None;
		}
		let top = top.min(0);
		let pushed = screen.lines_pushed();
		let row = |abs: u64| abs.wrapping_sub(pushed).cast_signed();
		let end = screen.abs_row_at_range(top);
		// Still so when no line above either end was renumbered since and the
		// prompt is there, above this end too.
		let known = self.above.filter(|known| {
			screen.history_numbered_below(known.generation, known.top.min(end))
				&& known.prompt.is_none_or(|prompt| {
					let at = row(prompt);
					prompt < end && screen.prompt_rows(at..at + 1).next().is_some()
				})
		});
		let (from, older) = known.map_or((i64::MIN, None), |known| (row(known.top), known.prompt));
		let prompt = screen
			.last_prompt(from..top)
			.map(|row| screen.abs_row_at_range(row))
			.or(older);
		// Lines a resize left to rewrap later aren't searched yet.
		self.above = (!screen.has_deferred_reflow()).then_some(Above {
			generation: screen.history_generation(),
			top: end,
			prompt,
		});
		prompt.map(row)
	}

	/// Shows `wants`, each in the elements it had, else in free ones. Whether
	/// a control with the keyboard's focus went.
	fn place(&mut self, ui: &mut Document, root: NodeId, wants: Vec<Want<'_>>) -> bool {
		let mut focused = false;
		for block in &mut self.blocks {
			if !wants.iter().any(|want| Some(want.prompt) == block.prompt) {
				focused |= block.hide(ui);
			}
		}
		for want in wants {
			let i = self
				.blocks
				.iter()
				.position(|block| block.prompt == Some(want.prompt))
				.or_else(|| self.blocks.iter().position(|block| block.prompt.is_none()))
				.unwrap_or_else(|| {
					self.blocks.push(Block::mount(ui, self.host, root));
					self.blocks.len() - 1
				});
			let block = &mut self.blocks[i];
			block.prompt = Some(want.prompt);
			block.command = want.command;
			focused |= block.show(ui, want.place, want.bar, want.first);
			focused |= block.lead(ui, want.lead);
		}
		focused
	}
}

/// Places `grid`'s command blocks for the frame just drawn from `screen`.
pub fn sync(grid: &mut Grid, ui: &mut Document, screen: &Screen) {
	let Some(mut commands) = grid.commands.take() else {
		return;
	};
	let (layout, scroll, view_h) = (&grid.view.layout, grid.view.scroll, grid.view.view_h);
	let clip = px(view_h);
	if commands.clip.map(f32::to_bits) != Some(clip.to_bits()) {
		commands.clip = Some(clip);
		ui.style(commands.host).set(P::Height, clip);
	}
	let mut wants: Vec<Want<'_>> = Vec::new();
	// A surface owning the pane shows no shell rows.
	if screen.owning_anchor().is_none() {
		let (top, _) = layout.at(scroll);
		let (last, _) = layout.at(scroll + view_h);
		let mut shown = screen
			.prompt_rows(top..last + 1)
			.filter(|&row| !layout.hidden(row))
			.peekable();
		// The command whose output the view starts in, unless it starts on a
		// prompt.
		let above = if shown.peek() == Some(&top) {
			None
		} else {
			commands
				.above(screen, top)
				.filter(|&row| !layout.hidden(row))
		};
		for row in above.into_iter().chain(shown) {
			let at = layout.top(row) - scroll;
			if at >= view_h {
				break;
			}
			// A prompt above the view leaves its block at the view's top.
			let from = at.max(0.0);
			if let Some(above) = wants.last_mut() {
				above.place.height = px(from) - above.place.top;
			}
			let command = screen.command_at(row);
			// Only once its output's first row is at the view's top or above
			// it: until then rows of the command show below the toolbar.
			let lead = command.and_then(|command| {
				let output = command.output?;
				command
					.line
					.filter(|line| layout.y(output) - scroll < 0.5 && !line.trim().is_empty())
			});
			let bar = Bar::of(command);
			wants.push(Want {
				prompt: screen.abs_row_at_range(row),
				command: screen.command_bar(row).filter(|_| bar.line).cloned(),
				place: Place {
					top:    px(from),
					height: px(layout.total() - scroll).min(clip) - px(from),
					row:    px((layout.y(row) - scroll - from).max(0.0)),
				},
				bar,
				lead,
				first: at < 0.0 || row == layout.first || (screen.cleared() && row == 0),
			});
		}
		// The next prompt coming up takes the toolbar out of the view.
		if let Some(top) = wants.first_mut()
			&& top.place.top <= 0.0
		{
			top.place.row = top.place.row.min(top.place.height - px(layout.row_h));
		}
	}
	commands.generation = screen.history_generation();
	let focused = commands.place(ui, grid.root, wants);
	grid.commands = Some(commands);
	// Left on a control that no longer shows, the keyboard would press it
	// unseen.
	if focused {
		grid.focus(ui);
	}
}

/// A press of `action`'s button on block `el` of grid `root`.
fn act(doc: &mut Document, root: NodeId, el: NodeId, action: Action) {
	lend(doc, root, |grid, ui, term| {
		let prompt = grid
			.commands
			.as_ref()
			.and_then(|commands| commands.blocks.iter().find(|block| block.el == el)?.prompt);
		if let (Some(term), Some(prompt)) = (term, prompt) {
			grid.command_action(ui, term, prompt, action);
		}
	});
}

impl Grid {
	/// The block host commands act on: the last command in view at the live
	/// end, else the one at the view's top (where "previous prompt" puts it).
	/// `None` with [`Options::command_blocks`] off or no command in view.
	///
	/// [`Options::command_blocks`]: crate::Options::command_blocks
	fn command_block(&self) -> Option<&Block> {
		let ran = self
			.commands
			.as_ref()?
			.blocks
			.iter()
			.filter(|block| block.prompt.is_some() && block.bar.ran);
		if self.view.scroll >= self.tail() - 0.5 {
			ran.max_by_key(|block| block.prompt)
		} else {
			ran.min_by_key(|block| block.prompt)
		}
	}

	/// Whether [`Grid::copy_command`] has `part` of a command to copy.
	pub fn has_command(&self, part: CommandPart) -> bool {
		self.command_block().is_some_and(|block| match part {
			CommandPart::Line | CommandPart::Both => block.bar.line,
			CommandPart::Output => block.bar.output,
		})
	}

	/// The command whose block is drawn at viewport `y`
	/// ([`Screen::command_bar`]). `None` where there is none, or its command
	/// line isn't known.
	pub fn command_under(&self, ui: &Document, y: f32) -> Option<Arc<PromptBar>> {
		let commands = self.commands.as_ref()?;
		let y = (y - ui.rect_now(commands.host).raw().y) / self.zoom(ui);
		commands
			.blocks
			.iter()
			.find(|block| {
				block
					.place
					.is_some_and(|place| (place.top..place.top + place.height).contains(&y))
			})?
			.command
			.clone()
	}

	/// Copies `part` of the command its block's toolbar would: the last one
	/// in view at the live end, the one at the view's top while scrolled
	/// back. False when there is none
	/// ([`Options::command_blocks`](crate::Options::command_blocks) off
	/// included).
	pub fn copy_command(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		part: CommandPart,
	) -> bool {
		let action = match part {
			CommandPart::Line => Action::CopyCommand,
			CommandPart::Output => Action::CopyOutput,
			CommandPart::Both => Action::CopyBoth,
		};
		self
			.command_block()
			.and_then(|block| block.prompt)
			.is_some_and(|prompt| self.command_action(ui, term, prompt, action))
	}

	/// Copies the line and output of `command` ([`Grid::command_under`]),
	/// wherever it is by now; false when it is gone.
	pub fn copy_command_of(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		command: &Arc<PromptBar>,
	) -> bool {
		// Lines renumbered since the blocks were placed, as by older ones
		// arriving above: they are placed anew for the number it has now.
		let generation = term.screen().history_generation();
		if self
			.commands
			.as_ref()
			.is_some_and(|commands| commands.generation != generation)
		{
			self.draw(ui, term);
		}
		term
			.screen()
			.prompt_of(command)
			.is_some_and(|prompt| self.command_action(ui, term, prompt, Action::CopyBoth))
	}

	/// Folds or unfolds the output of the command [`Grid::copy_command`]
	/// copies; false when it can't fold.
	pub(super) fn fold_command(&mut self, ui: &mut Document, term: &mut Terminal) -> bool {
		self
			.command_block()
			.filter(|block| block.bar.fold.is_some())
			.and_then(|block| block.prompt)
			.is_some_and(|prompt| self.command_action(ui, term, prompt, Action::Fold))
	}

	/// Does `action` to the command run at the prompt on absolute line
	/// `prompt`, as the blocks were last placed; false when there was nothing
	/// to do, or the line may be another's since.
	fn command_action(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		prompt: u64,
		action: Action,
	) -> bool {
		let screen = term.screen();
		if !self
			.commands
			.as_ref()
			.is_some_and(|commands| screen.history_numbered_below(commands.generation, prompt + 1))
		{
			return false;
		}
		let row = prompt.wrapping_sub(screen.lines_pushed()).cast_signed();
		let Some(command) = screen.command_at(row) else {
			return false;
		};
		let output = command.output.unwrap_or(row + 1);
		let text = match action {
			Action::Jump => {
				self.glide_to_prompt(ui, term, prompt);
				return true;
			},
			Action::CopyCommand => command.line.map(str::to_owned),
			Action::CopyOutput => screen.command_text(row),
			Action::CopyBoth => command.line.map(|line| match screen.command_text(row) {
				Some(output) => format!("{line}\n{output}"),
				None => line.to_owned(),
			}),
			Action::Fold => {
				let folded = term.screen_mut().toggle_command_fold(row).is_some();
				if folded {
					self.draw(ui, term);
				}
				return folded;
			},
		};
		let Some(text) = text else {
			return false;
		};
		ui.copy(text);
		self.flash_command(ui, prompt, (row, output), action);
		true
	}

	/// Flashes what `action` copied of the command at `prompt`, its prompt
	/// and output starting on range rows `rows`: the prompt's rows, the
	/// output's or both, or the view's edge they are past.
	fn flash_command(
		&mut self,
		ui: &mut Document,
		prompt: u64,
		(row, output): (i64, i64),
		action: Action,
	) {
		let Some(commands) = &self.commands else {
			return;
		};
		let Some(place) = commands
			.blocks
			.iter()
			.find(|block| block.prompt == Some(prompt))
			.and_then(|block| block.place)
		else {
			return;
		};
		let view = &self.view;
		let y = |row| px((view.layout.y(row) - view.scroll).clamp(0.0, view.view_h));
		let (from, to) = match action {
			Action::CopyCommand => (y(row), y(output)),
			Action::CopyBoth => (y(row), place.top + place.height),
			_ => (y(output), place.top + place.height),
		};
		let from = from.min(px(view.view_h) - 1.0);
		let to = to.max(from + 1.0);
		let (host, zoom) = (ui.rect(commands.host).raw(), self.zoom(ui));
		let rect = gfx::Rect::new(host.x, host.y + from * zoom, host.w, (to - from) * zoom);
		self.flash_copied_at(ui, rect);
	}
}

#[cfg(test)]
mod tests {
	use super::{LINE_MAX, TIP_MAX, one_line, tip};

	/// Characters of one code point and of several.
	const UNITS: [&str; 5] = ["x", "語", "e\u{301}", "👩\u{200d}💻", "🇳🇱"];

	/// Up to [`LINE_MAX`] characters a command shows whole; past it, as many
	/// from each end, a character of several code points never split.
	#[test]
	fn a_long_command_keeps_whole_characters_from_both_ends() {
		let half = LINE_MAX / 2;
		for unit in UNITS {
			let whole = unit.repeat(LINE_MAX);
			assert_eq!(one_line(&whole), whole, "{unit} at the limit");
			let cut = format!("{}…{}", unit.repeat(half), unit.repeat(half));
			assert_eq!(one_line(&unit.repeat(LINE_MAX + 1)), cut, "{unit} one over");
			assert_eq!(one_line(&unit.repeat(5000)), cut, "one very long word of {unit}");
		}
		let ends = format!("first{}last", "x".repeat(LINE_MAX));
		let line = one_line(&ends);
		assert!(line.starts_with("first") && line.ends_with("last"), "{line}");
	}

	/// A tooltip cut short ends on a whole character, too.
	#[test]
	fn a_long_tooltip_ends_on_a_whole_character() {
		let (max, _) = TIP_MAX;
		for unit in UNITS {
			let whole = format!("{}{unit}", "x".repeat(max - 1));
			assert_eq!(tip(&whole), whole, "{unit} at the limit");
			assert_eq!(tip(&format!("{whole} --last")), format!("{whole}…"), "{unit} before the cut");
		}
	}

	/// Blanks count as the one space they show as.
	#[test]
	fn blanks_and_line_ends_show_as_one_space() {
		let gap = " \t\r\n".repeat(LINE_MAX);
		assert_eq!(one_line(&format!("{gap}make{gap}all{gap}")), "make all");
		assert_eq!(one_line(&gap), "");
		// 128 letters and the 127 spaces between them, then one more pair.
		let words = vec!["a"; LINE_MAX / 2].join(&gap);
		assert_eq!(one_line(&words), vec!["a"; LINE_MAX / 2].join(" "));
		let over = format!("{words}{gap}b");
		let line = one_line(&over);
		assert_eq!(line.chars().count(), LINE_MAX + 1);
		assert!(line.contains('…') && line.ends_with(" a b"), "{line}");
	}
}
