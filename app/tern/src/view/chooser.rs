//! The chooser block: what a new tab or split opens while Settings ›
//! General › New tabs and splits open is Ask every time
//! ([`crate::settings::NewBlocks::Ask`]; `session::chooser`).
//!
//! It offers the blocks it can become ([`entries`]): the New tab button's
//! strip ([`super::addstrip::BLOCKS`], in its order and with its icons)
//! with the agent after the terminal and Carly after the rest, then the
//! block types the current host's plugins offer in the palette. A filter
//! field heads a grid of tiles, each numbered 1–9 in order while the
//! filter keeps it. Typing filters (name, command and keywords); ↑ ↓ move
//! the selection, ← → too while the field is empty; ↵ opens the selected
//! block and 1–9 the one its number marks; Esc clears the filter, then
//! closes the chooser as its header's ✕ does. A click on a tile opens its
//! block. The block opens where the chooser stands, in its directory on its
//! host, and takes its place
//! ([`crate::session::Session::await_choice`]). A note at the foot says
//! where to choose what new tabs and splits open, and opens Settings ›
//! General.
//!
//! The block registers its mount with the stage ([`FACTORY`]); its tiles
//! fill on its first sync, where the commands' availability can be read.

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_icons::AnyIcon;
use stencil_ui::{Document, Event, Key, NodeId, RetainedComponent, ScrollBlock, Tag, ui};
use tern_icons::Icon;

use super::{Tern, addstrip, block::Factory, commands::Command, guard, prefs};
use crate::session::file::Where;

const CHOOSER_SHEET: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/chooser.css");

/// The key for each numbered tile, in filtered order.
const NUMBERS: [&str; 9] = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];

/// What a tile opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
	/// A built-in block, through its command.
	Command(Command),
	/// A plugin block type (`plugin.block`) of the current host.
	Plugin(String),
}

/// A block type the chooser offers.
#[derive(Clone)]
pub struct Entry {
	/// Its name on the tile.
	pub name:   String,
	/// What else the filter matches: its command's label and keywords, or
	/// its plugin's name.
	pub words:  String,
	/// Its tooltip: the name with its command's keys, or its plugin.
	pub title:  String,
	/// Its icon.
	pub icon:   AnyIcon,
	/// What it opens.
	pub choice: Choice,
}

impl Entry {
	/// A built-in block opened by `command`, named `name`.
	fn command(name: &str, command: Command) -> Self {
		let keys = command.shortcut();
		let title = if keys.is_empty() {
			name.to_owned()
		} else {
			format!("{name}  {keys}")
		};
		let words = std::iter::once(command.label().into_owned())
			.chain(command.aliases())
			.collect::<Vec<_>>()
			.join(" ");
		Self {
			name: name.to_owned(),
			words,
			title,
			icon: command.icon().any(),
			choice: Choice::Command(command),
		}
	}

	/// Whether it matches every word of `query` (lowercase).
	fn matches(&self, query: &str) -> bool {
		let text = format!("{} {}", self.name, self.words).to_lowercase();
		query.split_whitespace().all(|word| text.contains(word))
	}
}

/// The block types a chooser offers now, in order.
///
/// First the terminal, the agent, the strip's other blocks and Carly, those
/// that can open here ([`Command::available`]); then each block type the
/// current host's Ready plugins offer in the palette.
pub fn entries(app: &Tern) -> Vec<Entry> {
	let strip: &[(&str, Command)] = &addstrip::BLOCKS;
	let (lead, rest) = strip.split_at(1);
	let builtin = lead
		.iter()
		.copied()
		.map(|(key, command)| (tr!(key), command))
		.chain([(tr!("stage.chooser.agent"), Command::NewAgentBlock)])
		.chain(rest.iter().map(|&(key, command)| (tr!(key), command)))
		.chain([(tr!("stage.chooser.carly"), Command::NewCarlyBlock)]);
	let mut out: Vec<Entry> = builtin
		.filter(|(_, command)| command.available(app))
		.map(|(name, command)| Entry::command(&name, command))
		.collect();
	out.extend(app.session.block_offers().map(|offer| Entry {
		name:   offer.title.to_owned(),
		words:  offer.plugin.to_owned(),
		title:  format!("{} · {}", offer.title, offer.plugin),
		icon:   offer.icon,
		choice: Choice::Plugin(offer.kind),
	}));
	out
}

/// Actions produced by or sent to [`ChooserPane`].
#[derive(Clone)]
enum ChooserAction {
	/// Filter query changed.
	Filter(String),
	/// Move selection forward (`true`) or back (`false`).
	Step(bool),
	/// Clear the filter query.
	Clear,
	/// Type a character into the filter field.
	Type(char),
	/// Open entry `usize`.
	Choose(usize),
	/// Close the chooser block.
	Close,
	/// Open Settings › General.
	OpenPrefs,
	/// Focus the filter field.
	Focus,
}

/// The first block sync supplies the available commands and plugin entries.
struct PaneProps {
	id:      u64,
	entries: Option<Vec<Entry>>,
}

/// Retained state of [`ChooserPane`].
struct PaneState {
	id:      u64,
	field:   Option<NodeId>,
	entries: Option<Vec<Entry>>,
	query:   String,
	shown:   Vec<usize>,
	at:      usize,
}

impl PaneState {
	/// The entry selected, if the filter keeps any.
	fn selected(&self) -> Option<usize> {
		self.shown.get(self.at).copied()
	}

	/// Recomputes `shown` from `query` and resets selection to the first item.
	fn refilter(&mut self) {
		let q = self.query.trim().to_lowercase();
		self.shown.clear();
		self.shown.extend(
			self
				.entries
				.as_deref()
				.unwrap_or_default()
				.iter()
				.enumerate()
				.filter_map(|(i, entry)| entry.matches(&q).then_some(i)),
		);
		self.at = 0;
	}
}

/// Retained DOM component for a chooser block.
struct ChooserPane;

impl RetainedComponent for ChooserPane {
	type Action = ChooserAction;
	type Props<'a> = PaneProps;
	type State = PaneState;

	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> =
		Some(("tn-chooser", &CHOOSER_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: PaneProps) -> (NodeId, PaneState) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		let mut state = PaneState {
			id:      props.id,
			field:   None,
			entries: props.entries,
			query:   String::new(),
			shown:   Vec::new(),
			at:      0,
		};
		state.refilter();
		(root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut PaneState, props: PaneProps) {
		state.entries = props.entries;
		state.refilter();
		reveal_selection(doc, root);
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut PaneState) {
		let id = state.id;
		let active = doc
			.use_context::<super::ActivePane>(root)
			.is_some_and(|pane| pane.id == Some(id));
		let phone = doc
			.use_context::<super::ShellMode>(root)
			.is_some_and(|mode| mode.phone);
		let list_id = format!("ch-{id}-list");
		let selected = state.selected();
		let active_id = selected.map(|i| tile_id(id, i));
		let field_ref = &mut state.field;
		let query = state.query.as_str();
		let shown = &state.shown;
		let entries = state.entries.as_deref().unwrap_or_default();
		let tiles = entries.iter().enumerate().map(|(i, entry)| {
			let position = shown.binary_search(&i).ok();
			let number = position.and_then(|p| NUMBERS.get(p).copied());
			(i, entry, position.is_some(), number)
		});

		ui!(patch doc, root =>
			<div class="tn-chooser" role="group" aria-label={tr!("stage.chooser.choose_a_block")}
				on:keydown={move |doc, ev| on_pane_key(doc, root, ev)}>
				<div class="ch-in">
					<h2 class="ch-title">{tr!("stage.chooser.open_a_block_here")}</h2>
					<label class="ch-search">
						<i:search/>
						<input ref={field_ref} class="ch-q" type="search"
							placeholder={tr!("stage.chooser.filter_block_types")}
							aria-label={tr!("stage.chooser.filter_block_types")}
							role="combobox" aria-expanded="true"
							aria-autocomplete="list"
							aria-controls={list_id.as_str()}
							aria-activedescendant={active_id}
							spellcheck="false" autocapitalize="off" autocomplete="off"
							value:sync={query}
							on:input={move |doc, ev| {
								let text = doc.input_value(ev.target).to_owned();
								doc.emit(ev.current, ChooserAction::Filter(text));
							}}/>
					</label>
					<div id={list_id} class="ch-list" role="listbox"
						aria-label={tr!("stage.chooser.block_types")}>
						for (i, entry, visible, number) in tiles, key = i {
							<button id={tile_id(id, i)} class="ch-item"
								class:off={!visible}
								class:on={selected == Some(i)}
								type="button" role="option"
								aria-selected={if selected == Some(i) { "true" } else { "false" }}
								aria-keyshortcuts={number.filter(|_| active && !phone)}
								tabindex="-1" title={entry.title.as_str()}
								on:click={ChooserAction::Choose(i)}>
								<span class="ch-icon" aria-hidden="true"><AnyIcon props={entry.icon}/></span>
								<span class="ch-name">{entry.name.as_str()}</span>
								<span class="kbd ch-key" aria-hidden="true">{number.unwrap_or_default()}</span>
							</button>
						}
					</div>
					<p class="ch-empty" class:on={shown.is_empty()}>{tr!("stage.chooser.no_block_type_matches")}</p>
					<p class="ch-note">
						{tr!("stage.chooser.settings_hint")}
						<button class="ch-link" type="button" on:click={ChooserAction::OpenPrefs}>
							{tr!("stage.chooser.settings_general")}
						</button>
					</p>
				</div>
			</div>
		);
	}

	fn action(
		doc: &mut Document,
		root: NodeId,
		state: &mut PaneState,
		action: &ChooserAction,
	) -> bool {
		let selected = state.selected();
		match action {
			ChooserAction::Filter(text) => {
				state.query.clone_from(text);
				state.refilter();
			},
			ChooserAction::Step(forward) => {
				let n = state.shown.len();
				if n > 0 {
					state.at = if *forward {
						(state.at + 1) % n
					} else {
						(state.at + n - 1) % n
					};
				}
			},
			ChooserAction::Clear => {
				state.query.clear();
				state.refilter();
			},
			ChooserAction::Type(c) => {
				state.query.push(*c);
				state.refilter();
				if let Some(field) = state.field {
					doc.focus(field);
				}
			},
			ChooserAction::Focus => {
				if let Some(field) = state.field {
					doc.focus(field);
				}
			},
			ChooserAction::Choose(_) | ChooserAction::Close | ChooserAction::OpenPrefs => {
				return false;
			},
		}
		if selected != state.selected() {
			reveal_selection(doc, root);
		}
		true
	}
}

/// Resolve the current option after the keyed patch; a later key may have
/// moved it again, or the filter may have removed the selection entirely.
fn reveal_selection(doc: &mut Document, root: NodeId) {
	doc.after_layout(root, move |doc| {
		if let Some(state) = doc.component_state::<ChooserPane>(root)
			&& let Some(i) = state.selected()
			&& let Some(tile) = doc.get_element_by_id(&tile_id(state.id, i))
		{
			doc.scroll_into_view(tile, ScrollBlock::Nearest);
		}
	});
}

/// A mounted chooser block.
pub struct ChooserView {
	/// `.tn-chooser` ([`ChooserPane`] root).
	root: NodeId,
}

impl ChooserView {
	/// Whether keyboard focus is in the block.
	pub fn holds_focus(&self, ui: &Document) -> bool {
		ui.focused_within(self.root).is_some()
	}

	/// Gives the filter field keyboard focus.
	pub fn focus(&self, ui: &mut Document) {
		ui.emit(self.root, ChooserAction::Focus);
	}
}

/// Tile `i` of chooser `id`'s element id.
fn tile_id(id: u64, i: usize) -> String {
	format!("ch-{id}-{i}")
}

/// The chooser block's stage registration.
pub(super) static FACTORY: Factory = Factory {
	accepts: |_, pane| pane.is_chooser(),
	prepare: None,
	mount:   |mut cx| {
		cx.chrome(Icon::Plus, "chooser");
		Box::new(mount(cx.ui, cx.slots.body, cx.pane.id))
	},
	sync:    Some(fill),
	detach:  None,
	focus:   Some(|app, id| {
		super::block::take_keys(app, id, ChooserView::holds_focus, ChooserView::focus);
	}),
	fit:     None,
	head:    None,
	phone:   None,
};

/// Mounts chooser block `id`'s view in `body`; [`fill`] adds its tiles.
fn mount(ui: &mut Document, body: NodeId, id: u64) -> ChooserView {
	let root = ui.mount_component::<ChooserPane>(body, PaneProps { id, entries: None });
	ui.on_action::<ChooserAction>(root, move |doc, action| match action {
		ChooserAction::Choose(entry) => {
			let entry = *entry;
			crate::view::defer(doc, move |app| choose(app, id, entry));
			true
		},
		ChooserAction::Close => {
			crate::view::defer(doc, move |app| {
				guard::close(app, guard::Target::Pane(id));
				app.render();
			});
			true
		},
		ChooserAction::OpenPrefs => {
			crate::view::defer(doc, move |app| prefs::open(app, Some(prefs::Page::General)));
			true
		},
		_ => false,
	});
	ChooserView { root }
}

/// Gives chooser block `id` its tiles, once: the blocks it can become
/// ([`entries`]).
fn fill(app: &mut Tern, id: u64) {
	let Some(view) = app.stage.registered::<ChooserView>(id) else {
		return;
	};
	if app
		.ui
		.component_state::<ChooserPane>(view.root)
		.is_some_and(|s| s.entries.is_none())
	{
		let props = PaneProps { id, entries: Some(entries(app)) };
		app.ui.patch_component::<ChooserPane>(view.root, props);
	}
}

/// Keys in the block (see the module docs). Chords (⌘, ⌃, ⌥) go on to
/// the window's shortcuts.
fn on_pane_key(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let Some(key) = ev.key else {
		return;
	};
	let m = ev.mods;
	if m.primary || m.secondary || m.alt {
		return;
	}
	let Some(state) = doc.component_state::<ChooserPane>(root) else {
		return;
	};
	let in_field = state.field == Some(ev.target);
	let typed = !state.query.is_empty();
	let selected = state.selected();
	let numbered = |n: usize| state.shown.get(n).copied();
	let act = match key {
		Key::Down => Some(ChooserAction::Step(true)),
		Key::Up => Some(ChooserAction::Step(false)),
		Key::Right if !typed => Some(ChooserAction::Step(true)),
		Key::Left if !typed => Some(ChooserAction::Step(false)),
		// On the Settings link, ↵ follows it.
		Key::Enter if in_field => {
			ev.prevent();
			ev.stop();
			if let Some(entry) = selected {
				doc.emit(root, ChooserAction::Choose(entry));
			}
			return;
		},
		Key::Char(c @ '1'..='9') if !m.shift => {
			ev.prevent();
			ev.stop();
			if let Some(entry) = c
				.to_digit(10)
				.and_then(|d| usize::try_from(d).ok())
				.and_then(|d| numbered(d - 1))
			{
				doc.emit(root, ChooserAction::Choose(entry));
			}
			return;
		},
		Key::Escape if typed => Some(ChooserAction::Clear),
		Key::Escape => Some(ChooserAction::Close),
		// Typing elsewhere in the block (the Settings link) goes on in the
		// field.
		Key::Char(c) if !in_field && !c.is_control() && c != ' ' => Some(ChooserAction::Type(c)),
		_ => None,
	};
	if let Some(act) = act {
		ev.prevent();
		ev.stop();
		doc.emit(root, act);
	}
}

/// Opens chooser `id`'s entry `entry` in its place.
fn choose(app: &mut Tern, id: u64, entry: usize) {
	let Some(choice) = app
		.stage
		.registered::<ChooserView>(id)
		.and_then(|v| app.ui.component_state::<ChooserPane>(v.root))
		.and_then(|s| s.entries.as_ref()?.get(entry))
		.map(|e| e.choice.clone())
	else {
		return;
	};
	tracing::debug!(pane = id, ?choice, "block chosen");
	app.session.await_choice(id);
	match choice {
		Choice::Command(command) => command.run(app),
		Choice::Plugin(kind) => {
			let host = app.session.current_host();
			app.session
				.routed_plugin_block(host, &kind, Vec::new(), None, Where::Beside);
		},
	}
	app.session.settle_choice();
	app.render();
}

/// What chooser block `id` offers, for `read`: the block types the filter
/// keeps, the selected one and the filter.
pub fn read(app: &Tern, id: u64) -> Value {
	let Some((state, entries)) = app
		.stage
		.registered::<ChooserView>(id)
		.and_then(|view| app.ui.component_state::<ChooserPane>(view.root))
		.and_then(|state| Some((state, state.entries.as_deref()?)))
	else {
		let choices: Vec<String> = entries(app).into_iter().map(|e| e.name).collect();
		return json!({ "title": crate::session::chooser::TITLE, "choices": choices });
	};
	let choices: Vec<&str> = state
		.shown
		.iter()
		.map(|&i| entries[i].name.as_str())
		.collect();
	let selected = state.selected().map(|i| entries[i].name.as_str());
	json!({ "title": crate::session::chooser::TITLE, "choices": choices,
		"selected": selected, "query": state.query.as_str() })
}
