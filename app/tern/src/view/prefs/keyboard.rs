//! Keyboard: on a touch client where the key row shows and its keys
//! ([`key_row`]), on macOS the Option and Ctrl/⌘ keys and Secure Keyboard
//! Entry, the global hotkeys, the quick terminal, whether input methods
//! compose in terminals and editors, then the preset the defaults come from
//! (another terminal's keys
//! over Tern's, and tmux's prefix), then every command and its shortcuts,
//! read off the keymap (`keymap::current`), by topic. Each row names the
//! action, when it applies and the name `settings.json`'s `keybinds` binds
//! it by, and shows its keys, the ones menus and tooltips show first; the
//! tab-by-number chords share one row.
//!
//! Rows edit their shortcuts ([`KeyEdit`]): a chord's × unbinds it, + records
//! a new one, or a sequence of them when the keys come one after another
//! (taking its keys from whatever ran them, which a toast names with an
//! Undo), Reset gives a changed row its defaults back. Every edit is a
//! `keybinds` entry (`keymap::bind`, `unbind`, `reset`) in effect at once;
//! "Restore all defaults" drops them all, back to the preset's.
//!
//! Under the phone shell the page is the key row and the input method
//! alone: a phone has no keys to bind.

use std::{
	borrow::Cow,
	collections::BTreeMap,
	mem::{Discriminant, discriminant},
	rc::Rc,
};

use smallvec::SmallVec;
use stencil_i18n::tr;
use stencil_kit::{
	Kbds, ToastLevel,
	prefs::{self as kit, KeyEdit, Steps, actions, keys, section, segmented, stepper, switch, text},
	toast_action,
};
use stencil_ui::{AttrValue, Document, Key, KeyPress, Modifiers, Shortcut, Tag, ui};
use tern_icons::Icon;

use super::{At, TernPrefsModel};
use crate::{
	layout::Dir,
	plugins::PluginKeys,
	settings::{
		Binding, DEFAULT_PREFIX, KeymapPreset, MAX_QUICK_DROP_OFFSET, OptionKey, QuickStyle, RowKey,
		Settings, ShowKeyRow,
	},
	view::{
		commands::Command,
		keymap::{self, Action, Keymap},
		keys::switches_markdown_view,
	},
};

/// The page's sections, in order.
const TOPICS: &[&str] = &[
	"topic_tabs_and_sessions",
	"topic_blocks_and_splits",
	"topic_scrollback_find_and_clipboard",
	"topic_window",
	"topic_typing",
	"topic_editor",
	"topic_databases",
	"topic_notebooks",
	#[cfg(native)]
	"topic_boards",
	"topic_canvases",
	"topic_disassembler",
	"topic_git",
];

/// What a row edits.
enum Target {
	/// One action's shortcuts.
	One(Action),
	/// Every `goto_tab:N`, a modifier set at a time.
	Tabs,
}

/// A chord a row shows and the bindings it stands for: one, or on the
/// tab-by-number row a whole digit row.
struct Chord {
	/// Its keycaps.
	caps:  Vec<Cow<'static, str>>,
	/// The bindings its × removes.
	binds: Vec<(Vec<Shortcut>, Action)>,
}

/// Commands by keymap name, shared by the shortcut rows and the rebind toast.
pub type PluginCommands = BTreeMap<Rc<str>, crate::plugins::Command>;

/// One topic section in the live keyboard shortcuts cheatsheet.
#[derive(Clone, Debug)]
pub struct ShortcutGroup {
	/// Localized section title.
	pub title: String,
	/// Bound shortcuts in this group, in display order.
	pub items: Vec<ShortcutItem>,
}

/// One bound shortcut entry in the live keyboard shortcuts cheatsheet.
#[derive(Clone, Debug)]
pub struct ShortcutItem {
	/// Human-readable command or action label.
	pub label:  String,
	/// Optional scope/context hint.
	pub hint:   String,
	/// Keymap action id (`settings.json` name) for search matching.
	pub action: String,
	/// Bound chords, each as a sequence of keycap labels (primary first).
	pub chords: Vec<Vec<Cow<'static, str>>>,
}

/// Returns live bound shortcuts grouped by topic, reflecting active presets,
/// user rebindings, and loaded plugins.
pub fn cheatsheet_groups(
	settings: &Settings,
	plugins: &PluginCommands,
	plugin_keys: &PluginKeys,
) -> Vec<ShortcutGroup> {
	let all = rows(settings, plugins, plugin_keys);
	let mut groups = Vec::new();
	for mine in all.chunk_by(|a, b| a.topic == b.topic) {
		let items: Vec<ShortcutItem> = mine
			.iter()
			.filter(|row| !row.chords.is_empty())
			.map(|row| {
				let hint = match &row.target {
					// The caps say which tabs (`⌘1–9`); only the tenth's own key
					// needs words.
					Target::Tabs => {
						let tenth = keymap::shown_label(&Action::Tab(9));
						let zero_based = row
							.chords
							.iter()
							.any(|c| c.caps.last().is_some_and(|cap| cap.as_ref() == "0–9"));
						if zero_based || tenth.is_empty() {
							String::new()
						} else {
							tr!("prefs.keyboard.tenth_tab", tenth = stencil_i18n::Arg::display(&tenth))
						}
					},
					Target::One(_) => row.hint.clone(),
				};
				ShortcutItem {
					label: row.label.clone(),
					hint,
					action: match &row.target {
						Target::One(action) => action.to_string(),
						Target::Tabs => String::from("goto_tab"),
					},
					chords: row.chords.iter().map(|c| c.caps.clone()).collect(),
				}
			})
			.collect();
		if items.is_empty() {
			continue;
		}
		groups.push(ShortcutGroup { title: topic_title(&mine[0].topic).into_owned(), items });
	}
	groups
}

/// Localized heading for `topic`.
fn topic_title(topic: &Topic) -> Cow<'_, str> {
	match topic {
		Topic::Plugin(group) => Cow::Borrowed(group.as_str()),
		Topic::Builtin(i) => match TOPICS[*i] {
			"topic_tabs_and_sessions" => {
				stencil_i18n::tr!("prefs.keyboard.topic_tabs_and_sessions")
			},
			"topic_blocks_and_splits" => {
				stencil_i18n::tr!("prefs.keyboard.topic_blocks_and_splits")
			},
			"topic_scrollback_find_and_clipboard" => {
				stencil_i18n::tr!("prefs.keyboard.topic_scrollback_find_and_clipboard")
			},
			"topic_window" => stencil_i18n::tr!("prefs.keyboard.topic_window"),
			"topic_typing" => stencil_i18n::tr!("prefs.keyboard.topic_typing"),
			"topic_editor" => stencil_i18n::tr!("prefs.keyboard.topic_editor"),
			"topic_databases" => stencil_i18n::tr!("prefs.keyboard.topic_databases"),
			"topic_notebooks" => stencil_i18n::tr!("prefs.keyboard.topic_notebooks"),
			"topic_boards" => stencil_i18n::tr!("prefs.keyboard.topic_boards"),
			"topic_canvases" => stencil_i18n::tr!("prefs.keyboard.topic_canvases"),
			"topic_disassembler" => tr!("prefs.disasm.title"),
			"topic_git" => stencil_i18n::tr!("prefs.keyboard.topic_git"),
			_ => unreachable!("unknown shortcut topic"),
		},
	}
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Topic {
	Builtin(usize),
	Plugin(String),
}

/// One shortcut row.
struct Row {
	/// Built-in section or localized plugin group.
	topic:   Topic,
	/// Order within the topic.
	order:   usize,
	/// What it does.
	label:   String,
	/// When it applies, and its keymap name.
	hint:    String,
	/// What its edits change.
	target:  Target,
	/// Its chords, the primary first.
	chords:  Vec<Chord>,
	/// Its shortcuts differ from the defaults.
	changed: bool,
}

/// Builds the page.
pub fn build(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	// The web client draws no key row: a phone's browser lays its keyboard
	// over the page's foot.
	if model.phone_client && cfg!(native) {
		key_row(doc, prefs, model);
	}
	if model.phone {
		if cfg!(native) {
			input_method(doc, prefs, model);
		}
		return;
	}
	if cfg!(target_os = "macos") {
		modifiers(doc, prefs, model);
		secure_input(doc, prefs, model);
	}
	if cfg!(any(target_os = "macos", windows)) {
		global_hotkeys(doc, prefs, model);
	}
	if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
		quick_terminal(doc, prefs, model);
	}
	// Browsers give a page no way to turn the input method off.
	if cfg!(native) {
		input_method(doc, prefs, model);
	}
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.keyboard.preset"));
	let labels = std::array::from_fn::<_, { KeymapPreset::ALL.len() }, _>(|i| {
		KeymapPreset::ALL[i].localized_label()
	});
	let presets = std::array::from_fn::<_, { KeymapPreset::ALL.len() }, _>(|i| {
		(KeymapPreset::ALL[i], labels[i].as_ref())
	});
	let ctl = segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.shortcuts"),
		&stencil_i18n::tr!("prefs.keyboard.another_terminal_s_default_keys_over_tern"),
		&presets,
		|s| s.keymap,
		|s, v| s.keymap = v,
	);
	if let Some(row) = doc.parent(ctl)
		&& let Some(q) = doc.attr(row, "data-q").and_then(AttrValue::text)
	{
		// Search finds the presets by name too.
		let q = format!("{q} {}", stencil_i18n::search_key(&labels.join(" ")));
		doc.set_attr(row, "data-q", q);
	}
	if model.settings.keymap == KeymapPreset::Tmux {
		let prefix = keymap::caps(&[keymap::prefix(&model.settings)]);
		let prefix = cap_refs(&prefix);
		let reset: fn(&mut Document, &mut TernPrefsModel, &()) = reset_prefix;
		let changed = model.settings.keymap_prefix != DEFAULT_PREFIX;
		let edit = KeyEdit {
			key:    (),
			remove: None,
			add:    set_prefix,
			reset:  changed.then_some(reset),
			then:   None,
		};
		keys::<TernPrefsModel, ()>(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.keyboard.prefix"),
			&stencil_i18n::tr!("prefs.keyboard.press_it_then_a_key_of_tmux"),
			"",
			&[prefix.as_slice()],
			edit,
		);
	}
	let ctl = actions(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.clear_all_shortcuts"),
		&stencil_i18n::tr!("prefs.keyboard.clear_all_shortcuts_hint"),
	);
	let btn = doc.create(Tag::Button);
	doc.append(ctl, btn);
	ui!(patch doc, btn =>
		<button class="btn sm tn-pf-clear-keys" on:click={move |doc: &mut Document, _| clear_all(doc, prefs)}>{stencil_i18n::tr!("prefs.keyboard.clear_all")}</button>
	);
	// The settings window heads a page with its name alone: what the lead
	// says about the rows below goes here.
	if prefs.wide(doc) {
		let hint = doc.create(Tag::P);
		doc.append(sec, hint);
		ui!(patch doc, hint =>
			<p class="tn-pf-hint">{stencil_i18n::tr!("prefs.keyboard.hover_a_command_below_records_a_shortcut", key = crate::view::keymap::chord_label("cmd"))}</p>
		);
	}
	if !model.settings.keybinds.is_empty() {
		let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.keyboard.your_changes"));
		let ctl = actions(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.keyboard.changed_shortcuts"),
			&stencil_i18n::tr!("prefs.keyboard.kept_as_keybinds_in_settings_json_over"),
		);
		let btn = doc.create(Tag::Button);
		doc.append(ctl, btn);
		ui!(patch doc, btn =>
			<button class="btn sm" on:click={move |doc: &mut Document, _| reset_all(doc, prefs)}><i:undo/>{stencil_i18n::tr!("prefs.keyboard.restore_all_defaults")}</button>
		);
	}
	pane_actions(doc, prefs, model);
	let rows = rows(&model.settings, &model.plugin_commands, &model.plugin_keys);
	for mine in rows.chunk_by(|a, b| a.topic == b.topic) {
		let title = topic_title(&mine[0].topic);
		let sec = section(doc, prefs, &title);
		for row in mine {
			let labels: SmallVec<[_; 4]> = row.chords.iter().map(|c| cap_refs(&c.caps)).collect();
			let chords: SmallVec<[_; 4]> = labels.iter().map(|c| c.as_slice()).collect();
			let reset: fn(&mut Document, &mut TernPrefsModel, &Rc<Row>) = reset;
			let edit = KeyEdit {
				key: Rc::clone(row),
				remove: Some(remove),
				add,
				reset: row.changed.then_some(reset),
				then: Some(spell),
			};
			// The keymap name (what `settings.json` binds by) stays findable
			// and on hover, out of the sentence.
			let name = match &row.target {
				Target::One(action) => action.to_string(),
				Target::Tabs => String::new(),
			};
			let ctl = keys::<TernPrefsModel, Rc<Row>>(
				doc, prefs, sec, &row.label, &row.hint, &name, &chords, edit,
			);
			if !name.is_empty()
				&& let Some(line) = doc.parent(ctl)
			{
				doc.set_attr(
					line,
					"title",
					stencil_i18n::tr!("prefs.keyboard.keymap_name", name = name.as_str()),
				);
			}
		}
	}
}

/// The labelled actions the plugin UI where focus was claims there
/// ([`tern_plugins::replica::ScopedAction`]), by category, read-only:
/// their keys are the plugin's, live only in that scope, and never enter
/// the keymap these pages edit.
fn pane_actions(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel) {
	let Some(focus) = model.scope.filter(|&f| doc.contains(f)) else {
		return;
	};
	let actions = tern_plugins::replica::ScopedAction::in_scope(doc, focus);
	let mut categories: Vec<&str> = Vec::new();
	for a in &actions {
		if !categories.contains(&a.category.as_str()) {
			categories.push(&a.category);
		}
	}
	let hint = tr!("prefs.keyboard.context_plugin");
	for category in categories {
		let title = if category.is_empty() {
			tr!("core.palette_group.plugins")
		} else {
			Cow::Borrowed(category)
		};
		let sec = section(doc, prefs, &title);
		for a in actions.iter().filter(|a| a.category == category) {
			let ctl = kit::row(doc, prefs, sec, &a.label, &hint);
			let keys = keymap::caps(std::slice::from_ref(&a.chord));
			let span = doc.create(Tag::Span);
			doc.append(ctl, span);
			ui!(patch doc, span => <span class="pf-chord"><Kbds keys={keys.as_slice()}/></span>);
		}
	}
}

/// Borrows a chord's labels for the kit's shortcut editor.
fn cap_refs<'a>(caps: &'a [Cow<'static, str>]) -> SmallVec<[&'a str; 8]> {
	caps.iter().map(Cow::as_ref).collect()
}

/// Modifiers (macOS): which Option keys are Alt, right Option as Control,
/// and Ctrl and ⌘ swapped back for a keyboard the system swaps them on.
fn modifiers(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.keyboard.modifiers"));
	let labels = std::array::from_fn::<_, { OptionKey::ALL.len() }, _>(|i| {
		OptionKey::ALL[i].localized_label()
	});
	let options = std::array::from_fn::<_, { OptionKey::ALL.len() }, _>(|i| {
		(OptionKey::ALL[i], labels[i].as_ref())
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.option_as_alt"),
		&stencil_i18n::tr!("prefs.keyboard.which_option_keys_send_alt_to_programs"),
		&options,
		|s| s.option_as_alt,
		|s, v| s.option_as_alt = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.right_option_as_control"),
		&stencil_i18n::tr!("prefs.keyboard.right_option_as_control_hint"),
		|s| s.right_option_as_ctrl,
		|s, v| s.right_option_as_ctrl = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.ctrl_and_swapped"),
		&stencil_i18n::tr!("prefs.keyboard.for_a_pc_keyboard_whose_ctrl_and"),
		|s| s.swap_ctrl_cmd,
		|s, v| s.swap_ctrl_cmd = v,
	);
}

/// A system-wide hotkey a Global hotkeys row records.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hotkey {
	/// Show and hide Tern ([`Settings::global_hotkey`]).
	Global,
	/// Show and hide the quick terminal ([`Settings::quick_hotkey`]).
	Quick,
}

impl Hotkey {
	/// How its setting spells it.
	const fn spelled(self, settings: &Settings) -> &String {
		match self {
			Self::Global => &settings.global_hotkey,
			Self::Quick => &settings.quick_hotkey,
		}
	}

	/// The setting it records into.
	const fn setting(self, settings: &mut Settings) -> &mut String {
		match self {
			Self::Global => &mut settings.global_hotkey,
			Self::Quick => &mut settings.quick_hotkey,
		}
	}

	/// The other row's hotkey, which may not take the same chord.
	const fn other(self) -> Self {
		match self {
			Self::Global => Self::Quick,
			Self::Quick => Self::Global,
		}
	}
}

/// The global hotkeys (macOS, Windows): a chord each, recorded, that brings
/// Tern to the front from any app or hides it, and that shows or hides the
/// quick terminal (`super::super::windows`, `super::super::quick`).
fn global_hotkeys(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.keyboard.global_hotkeys"));
	let rows = [
		(
			Hotkey::Global,
			&stencil_i18n::tr!("prefs.keyboard.show_and_hide_tern"),
			&stencil_i18n::tr!("prefs.keyboard.from_any_app_brings_tern_to_the"),
		),
		(
			Hotkey::Quick,
			&stencil_i18n::tr!("prefs.keyboard.quick_terminal"),
			&stencil_i18n::tr!("prefs.keyboard.from_any_app_shows_the_quick_terminal"),
		),
	];
	for (hotkey, label, hint) in rows {
		let settings = &model.settings;
		let chord = keymap::hotkey_chord(settings, hotkey.spelled(settings)).and_then(Result::ok);
		let caps = chord.map_or_default(|chord| keymap::caps(&[chord]));
		let caps = cap_refs(&caps);
		let chords = (!caps.is_empty()).then_some(caps.as_slice());
		let edit = KeyEdit {
			key:    hotkey,
			remove: Some(clear_hotkey),
			add:    set_hotkey,
			reset:  None,
			then:   None,
		};
		keys::<TernPrefsModel, Hotkey>(doc, prefs, sec, label, hint, "", chords.as_slice(), edit);
	}
}

/// A global hotkey row's recorder: makes the chord that hotkey.
#[expect(clippy::trivially_copy_pass_by_ref, reason = "`KeyEdit::add`'s signature")]
fn set_hotkey(
	_: &mut Document,
	model: &mut TernPrefsModel,
	hotkey: &Hotkey,
	presses: &[KeyPress],
) -> Result<(), String> {
	let chord = presses
		.first()
		.and_then(Shortcut::recorded)
		.ok_or_else(String::new)?;
	if chord.tapped().is_some() {
		return Err(stencil_i18n::tr!("prefs.keyboard.the_hotkey_needs_a_key_not_a").into_owned());
	}
	let m = chord.mods;
	if !(m.secondary || m.alt || m.primary) {
		return Err(stencil_i18n::tr!("prefs.keyboard.hold_or_ctrl_alt_or_win_with").into_owned());
	}
	let spelled = keymap::spelled(std::slice::from_ref(&chord));
	let settings = &mut model.settings;
	let other = hotkey.other().spelled(settings);
	if keymap::hotkey_chord(settings, other).and_then(Result::ok) == Some(chord) {
		return Err(
			stencil_i18n::tr!("prefs.keyboard.the_other_global_hotkey_already_uses_it").into_owned(),
		);
	}
	*hotkey.setting(settings) = spelled;
	Ok(())
}

/// A global hotkey row's ×: no such hotkey.
#[expect(clippy::trivially_copy_pass_by_ref, reason = "`KeyEdit::remove`'s signature")]
fn clear_hotkey(_: &mut Document, model: &mut TernPrefsModel, hotkey: &Hotkey, _: usize) {
	hotkey.setting(&mut model.settings).clear();
}

/// The quick terminal (`super::super::quick`): its style, how much lower
/// Drop hangs, and whether it hides when it loses the focus. Linux has no
/// global hotkeys: there the desktop's own shortcut runs `tern quick`.
fn quick_terminal(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.keyboard.quick_terminal"));
	let labels = std::array::from_fn::<_, { QuickStyle::ALL.len() }, _>(|i| {
		QuickStyle::ALL[i].localized_label()
	});
	let styles = std::array::from_fn::<_, { QuickStyle::ALL.len() }, _>(|i| {
		(QuickStyle::ALL[i], labels[i].as_ref())
	});
	let how = if cfg!(target_os = "linux") {
		tr!("prefs.keyboard.quick_shortcut_linux")
	} else {
		tr!("prefs.keyboard.quick_shortcut")
	};
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.style"),
		&tr!("prefs.keyboard.quick_style_hint", how = how),
		&styles,
		|s| s.quick_style,
		|s, v| s.quick_style = v,
	);
	if model.settings.quick_style == QuickStyle::Drop {
		stepper(
			doc,
			prefs,
			model,
			sec,
			&tr!("prefs.keyboard.quick_drop_offset"),
			&tr!("prefs.keyboard.quick_drop_offset_hint"),
			|s| i64::from(s.quick_drop_offset),
			|s, v| s.quick_drop_offset = u16::try_from(v).unwrap_or(0),
			Steps::new(0, i64::from(MAX_QUICK_DROP_OFFSET), 4).unit(tr!("prefs.units.px")),
		);
	}
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.hide_when_it_loses_focus"),
		&stencil_i18n::tr!("prefs.keyboard.clicking_another_app_or_window_hides_the"),
		|s| s.quick_autohide,
		|s, v| s.quick_autohide = v,
	);
}

/// Touch clients: where the row shows, then the built-in row in screen order,
/// then any keys left off it. Custom chords and sequences have a strip of their
/// own.
fn key_row(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.keyboard.key_row"));
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.show_key_row"),
		&stencil_i18n::tr!("prefs.keyboard.show_key_row_hint"),
		&[
			(ShowKeyRow::Always, &stencil_i18n::tr!("prefs.pages.always")),
			(ShowKeyRow::Terminals, &stencil_i18n::tr!("prefs.keyboard.only_in_terminals")),
			(ShowKeyRow::Never, &stencil_i18n::tr!("prefs.pages.never")),
		],
		|s| s.show_key_row,
		|s, v| s.show_key_row = v,
	);
	let settings = &model.settings;
	let wrong: Vec<String> = settings
		.extra_keys
		.iter()
		.filter_map(|spelled| keymap::extra_key(settings, spelled).err())
		.collect();
	let mut hint = String::from(stencil_i18n::tr!("prefs.keyboard.keys_of_your_own_on_a_row"));
	if !wrong.is_empty() {
		hint.push_str(" Left off: ");
		hint.push_str(&wrong.join("; "));
		hint.push('.');
	}
	hint.push_str(" · extra_keys");
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.your_keys"),
		&hint,
		&stencil_i18n::tr!("prefs.keyboard.ctrl_b_ctrl_alt_delete"),
		|s| s.extra_keys.join(" "),
		|s, v| s.extra_keys = v.split_whitespace().map(str::to_owned).collect(),
	);
	let keys = &model.settings.key_row;
	let list = kit::EditableList::mount(doc, sec, RowKey::ALL.len(), "");
	let available = RowKey::ALL.iter().filter(|key| !keys.contains(key));
	for (i, &key) in keys.iter().chain(available).enumerate() {
		let row = list.row(doc, "pf-row-key");
		let name = crate::view::extrakeys::key_name(key);
		ui!(retain doc, row => <span>{name.clone()}</span>);
		let mut action = |icon: Icon, title: &str, edit: fn(&mut Vec<RowKey>, usize, RowKey)| {
			kit::EditableList::action(
				doc,
				row,
				icon,
				title,
				&format!("{title}: {name}"),
				move |doc| {
					super::with_model(doc, prefs, |model| edit(&mut model.settings.key_row, i, key));
					kit::refresh(doc, prefs);
					kit::save_with::<TernPrefsModel>(doc, prefs, At::Client);
				},
			);
		};
		if i >= keys.len() {
			action(Icon::Plus, &tr!("prefs.databases.add"), |keys, _, key| keys.push(key));
			continue;
		}
		if i > 0 {
			action(Icon::ChevUp, &tr!("prefs.databases.move_up"), |keys, i, _| keys.swap(i, i - 1));
		}
		if i + 1 < keys.len() {
			action(Icon::Chev, &tr!("prefs.databases.move_down"), |keys, i, _| keys.swap(i, i + 1));
		}
		if keys.len() > 1 {
			action(Icon::X, &tr!("prefs.databases.remove"), |keys, i, _| {
				keys.remove(i);
			});
		}
	}
}

/// Input method: whether input methods (IME) compose in terminals and in
/// file blocks' editors, and on Android whether the keyboard suggests words
/// to coding agents in terminals.
fn input_method(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.keyboard.input_method"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.in_terminals"),
		&stencil_i18n::tr!("prefs.keyboard.japanese_chinese_korean_and_other_input_methods"),
		|s| s.terminal_ime,
		|s, v| s.terminal_ime = v,
	);
	if cfg!(target_os = "android") {
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.keyboard.your_keyboards_autocorrect_in_agent_prompts"),
			&stencil_i18n::tr!("prefs.keyboard.the_keyboard_suggests_words_to_agents"),
			|s| s.agent_suggestions,
			|s, v| s.agent_suggestions = v,
		);
	}
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.in_editors"),
		&stencil_i18n::tr!("prefs.keyboard.the_same_in_file_blocks_code_text"),
		|s| s.editor_ime,
		|s, v| s.editor_ime = v,
	);
}

/// Secure Keyboard Entry (macOS): when other apps are kept from reading
/// the keys typed into Tern, and whether a badge says so.
fn secure_input(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.keyboard.secure_keyboard_entry"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.at_password_prompts"),
		&stencil_i18n::tr!("prefs.keyboard.while_the_focused_pane_waits_for_a"),
		|s| s.auto_secure_input,
		|s, v| s.auto_secure_input = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.always"),
		&stencil_i18n::tr!("prefs.keyboard.other_apps_can_t_read_what_you"),
		|s| s.secure_keyboard_entry,
		|s, v| s.secure_keyboard_entry = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.keyboard.show_a_lock"),
		&stencil_i18n::tr!("prefs.keyboard.a_lock_in_the_focused_pane_s"),
		|s| s.secure_input_indication,
		|s, v| s.secure_input_indication = v,
	);
}

/// A chord the recorder has so far, as keycaps (`⌃B`).
fn spell(press: &KeyPress) -> String {
	Shortcut::recorded(press).map_or_default(|chord| keymap::label(&keymap::caps(&[chord])))
}

/// The prefix row's recorder: makes the chord tmux's prefix.
#[expect(clippy::trivially_copy_pass_by_ref, reason = "`KeyEdit::add`'s signature")]
fn set_prefix(
	_: &mut Document,
	model: &mut TernPrefsModel,
	_: &(),
	presses: &[KeyPress],
) -> Result<(), String> {
	let chord = presses
		.first()
		.and_then(Shortcut::recorded)
		.ok_or_else(String::new)?;
	if chord.tapped().is_some() {
		return Err(stencil_i18n::tr!("prefs.keyboard.the_prefix_needs_a_key_not_a").into_owned());
	}
	bindable(&chord, false)?;
	let spelled = keymap::spelled(std::slice::from_ref(&chord));
	if spelled == model.settings.keymap_prefix {
		return Err(format!("{} is the prefix already", keymap::label(&keymap::caps(&[chord]))));
	}
	model.settings.keymap_prefix = spelled;
	Ok(())
}

/// The prefix row's Reset: tmux's ⌃B.
#[expect(clippy::trivially_copy_pass_by_ref, reason = "`KeyEdit::reset`'s signature")]
fn reset_prefix(_: &mut Document, model: &mut TernPrefsModel, _: &()) {
	model.settings.keymap_prefix = String::from(DEFAULT_PREFIX);
}

/// Whether Send to cloud is offered: builds with the `cloud` feature on a
/// desktop (`cfg(cloud)`, build.rs).
const fn cloud() -> bool {
	cfg!(cloud)
}

/// Whether the Workplane is offered: builds with the `workplane` feature on
/// a native target (`cfg(workplane)`, build.rs).
const fn workplane() -> bool {
	cfg!(workplane)
}

/// Every row, by topic and order: every action bound now or by default,
/// and every palette command.
fn rows(settings: &Settings, plugins: &PluginCommands, plugin_keys: &PluginKeys) -> Vec<Rc<Row>> {
	let keymap = keymap::current();
	let defaults = Keymap::defaults(settings, plugin_keys);
	let mut all: Vec<&Action> = Vec::new();
	let mut seen = ByAction::<()>::default();
	let commands: Vec<Action> = Command::ALL
		.into_iter()
		.map(Action::Run)
		.chain(keymap::SqliteChord::ALL.map(Action::Sqlite))
		.chain(keymap::NotebookChord::ALL.map(Action::Notebook))
		.chain(keymap::BoardChord::ALL.map(Action::Board))
		.chain(keymap::CanvasChord::all().into_iter().map(Action::Canvas))
		.chain(keymap::DisasmChord::ALL.map(Action::Disasm))
		.chain(plugins.keys().cloned().map(Action::Plugin))
		.collect();
	let bound = keymap.binds().iter().chain(defaults.binds());
	for action in bound.flat_map(|(_, actions)| actions).chain(&commands) {
		// Send to cloud, cloud environments and the Workplane only in builds
		// that offer them.
		let unsupported = match action {
			Action::Run(
				Command::SendToCloud | Command::CloudEnvironment | Command::SetUpCloudEnvironment,
			) => !cloud(),
			Action::Run(Command::NewWorkplane) => !workplane(),
			_ => false,
		};
		if !unsupported && seen.entry(action).1 {
			all.push(action);
		}
	}
	let (bound, by_default) = (ByAction::keys_of(&keymap), ByAction::keys_of(&defaults));
	let mut rows = Vec::new();
	let mut tabs: Vec<Chord> = Vec::new();
	let mut tabs_changed = false;
	for action in all {
		let (now, was) = (bound.get(action), by_default.get(action));
		let changed = now.len() != was.len() || now.iter().any(|s| !was.contains(s));
		if let Action::Tab(n) = action {
			tabs_changed |= changed;
			for &keys in now {
				let bind = (keys.to_vec(), action.clone());
				if let Some(chord) = tabs.iter_mut().find(|c| same_row(&c.binds[0].0, keys)) {
					chord.binds.push(bind);
				} else {
					let mut caps = keymap::caps(keys);
					let digit = caps.pop();
					// tmux numbers its windows from 0.
					caps.push(Cow::Borrowed(if *n == 0 && digit.as_deref() == Some("0") {
						"0–9"
					} else {
						"1–9"
					}));
					tabs.push(Chord { caps, binds: vec![bind] });
				}
			}
			continue;
		}
		let chords = now
			.iter()
			.map(|&keys| Chord {
				caps:  keymap::caps(keys),
				binds: vec![(keys.to_vec(), action.clone())],
			})
			.collect();
		let plugin = plugin_command(action, plugins);
		let (topic, order, hint) = if let Some(cmd) = plugin {
			let description = cmd.description.as_deref().filter(|s| !s.is_empty());
			let hint = if let Some(block) = &cmd.block {
				let scope =
					stencil_i18n::tr!("prefs.keyboard.context_plugin_block", block = block.as_str());
				match description {
					Some(text) => format!("{text} {scope}"),
					None => scope,
				}
			} else {
				description.map_or_else(|| hint(action, now), str::to_owned)
			};
			(Topic::Plugin(cmd.group.clone()), 0, hint)
		} else {
			let (topic, order) = place(action);
			(Topic::Builtin(topic), order, hint(action, now))
		};
		rows.push(Row {
			topic,
			order,
			label: label(action, plugin),
			hint,
			target: Target::One(action.clone()),
			chords,
			changed,
		});
	}
	let (topic, order) = place(&Action::Run(Command::NextTab));
	let tenth = keymap::shown_label(&Action::Tab(9));
	let tab_hint = if tenth.is_empty() {
		tr!("prefs.keyboard.bind_any_digit_hint").into_owned()
	} else {
		tr!("prefs.keyboard.bind_digit_hint", tenth = stencil_i18n::Arg::display(&tenth))
	};
	rows.push(Row {
		topic: Topic::Builtin(topic),
		order,
		label: stencil_i18n::tr!("prefs.keyboard.show_tab_by_number").into_owned(),
		hint: tab_hint,
		target: Target::Tabs,
		chords: tabs,
		changed: tabs_changed,
	});
	rows.sort_by(|a, b| (&a.topic, a.order).cmp(&(&b.topic, b.order)));
	rows.into_iter().map(Rc::new).collect()
}

/// Keep distinct built-in commands and plugin action names in separate buckets.
type Bucket<'a> = (Discriminant<Action>, Option<Discriminant<Command>>, Option<&'a str>);

/// Values by action, for the hundreds of actions [`rows`] looks up:
/// [`Action`] has no `Hash`, so actions are bucketed by variant (a command by
/// its own) and compared whole only within a bucket.
#[derive(Default)]
struct ByAction<'a, T>(stencil_hash::HashMap<Bucket<'a>, Vec<(&'a Action, T)>>);

impl<'a, T: Default> ByAction<'a, T> {
	/// `action`'s value, made the first time, and whether it was.
	fn entry(&mut self, action: &'a Action) -> (&mut T, bool) {
		let list = self.0.entry(bucket(action)).or_default();
		let found = list.iter().position(|(a, _)| *a == action);
		let i = found.unwrap_or_else(|| {
			list.push((action, T::default()));
			list.len() - 1
		});
		(&mut list[i].1, found.is_none())
	}
}

impl<'a> ByAction<'a, Vec<&'a [Shortcut]>> {
	/// The keys `keymap` binds to each action, in its order
	/// ([`Keymap::keys`]), read in one pass.
	fn keys_of(keymap: &'a Keymap) -> Self {
		let mut by = Self::default();
		for (keys, actions) in keymap.binds() {
			for action in actions {
				let (list, _) = by.entry(action);
				if list.last() != Some(&keys.as_slice()) {
					list.push(keys);
				}
			}
		}
		by
	}

	/// The keys bound to `action`.
	fn get<'b>(&'b self, action: &'b Action) -> &'b [&'a [Shortcut]] {
		self
			.0
			.get(&bucket(action))
			.and_then(|list| list.iter().find(|(a, _)| *a == action))
			.map_or(&[], |(_, keys)| keys.as_slice())
	}
}

/// [`Bucket`] of `action`.
fn bucket(action: &Action) -> Bucket<'_> {
	let kind = discriminant(action);
	match action {
		Action::Run(command) => (kind, Some(discriminant(command)), None),
		Action::Plugin(name) => (kind, None, Some(name)),
		_ => (kind, None, None),
	}
}

/// Whether tab-by-number keys `a` and `b` share a row: the same chords
/// before the digit, and the digit's modifiers.
fn same_row(a: &[Shortcut], b: &[Shortcut]) -> bool {
	match (a.split_last(), b.split_last()) {
		(Some((a_digit, a_before)), Some((b_digit, b_before))) => {
			a_before == b_before && a_digit.mods == b_digit.mods
		},
		_ => false,
	}
}

/// A chord's ×: unbinds what it stands for.
fn remove(doc: &mut Document, model: &mut TernPrefsModel, row: &Rc<Row>, i: usize) {
	let Some(chord) = row.chords.get(i) else {
		return;
	};
	for (keys, action) in &chord.binds {
		keymap::unbind(&mut model.settings, keys, action);
	}
	let _ = keymap::apply(&model.settings, &model.plugin_keys);
	let keybinds = model.settings.keybinds.clone();
	crate::view::defer(doc, move |app| {
		app.session.settings.keybinds = keybinds;
		crate::view::keys::apply(app);
	});
}

/// Keys recorded on a row, one chord, a sequence or a modifier's taps:
/// binds them (on the tab-by-number row, the whole digit row after the
/// chords before the digit) and names what they ran before. A sequence's
/// first chord needs a modifier like any chord; the keys after it may be
/// bare. Taps go only with taps.
fn add(
	doc: &mut Document,
	model: &mut TernPrefsModel,
	row: &Rc<Row>,
	presses: &[KeyPress],
) -> Result<(), String> {
	let keys: Vec<Shortcut> = presses
		.iter()
		.map(Shortcut::recorded)
		.collect::<Option<_>>()
		.ok_or_else(String::new)?;
	let (Some(first), Some((last, before)), Some(press)) =
		(keys.first(), keys.split_last(), presses.last())
	else {
		return Err(String::new());
	};
	let scoped = matches!(&row.target, Target::One(action)
		if plugin_command(action, &model.plugin_commands).is_some_and(|cmd| cmd.block.is_some()));
	bindable(first, scoped)?;
	if keymap::mixed(&keys) {
		return Err(
			stencil_i18n::tr!("prefs.keyboard.a_modifier_tapped_alone_goes_only_with").into_owned(),
		);
	}
	let keymap = keymap::current();
	if scoped && !keymap.scoped_chord(&keys) {
		return Err(stencil_i18n::tr!("prefs.keyboard.scoped_needs_one_chord").into_owned());
	}
	let binds: Vec<(Vec<Shortcut>, Action)> = match &row.target {
		Target::One(action) => vec![(keys.clone(), action.clone())],
		Target::Tabs => digit_row(press)
			.ok_or_else(|| {
				stencil_i18n::tr!("prefs.keyboard.hold_modifiers_and_type_a_digit").into_owned()
			})?
			.into_iter()
			.enumerate()
			.map(|(n, key)| {
				let mut keys = before.to_vec();
				keys.push(Shortcut { key, mods: last.mods });
				(keys, Action::Tab(n))
			})
			.collect(),
	};
	let mut caps = keymap::caps(&keys);
	if matches!(row.target, Target::Tabs) {
		caps.pop();
		caps.push(Cow::Borrowed("1–9"));
	}
	let caps = keymap::label(&caps);
	if binds.iter().all(|(k, a)| keymap.get(k).contains(a)) {
		return Err(tr!("prefs.keyboard.shortcut_already_bound", caps = caps.as_str()));
	}
	let prev = model.settings.keybinds.clone();
	let mut taken: Vec<String> = Vec::new();
	for (keys, action) in &binds {
		for other in keymap::bind(&mut model.settings, keys, action) {
			let name = label(&other, plugin_command(&other, &model.plugin_commands));
			if !taken.contains(&name) {
				taken.push(name);
			}
		}
	}
	let _ = keymap::apply(&model.settings, &model.plugin_keys);
	let keybinds = model.settings.keybinds.clone();
	crate::view::defer(doc, move |app| {
		app.session.settings.keybinds = keybinds;
		crate::view::keys::apply(app);
	});
	if !taken.is_empty() {
		let prefs = model.prefs();
		toast_action(
			doc,
			ToastLevel::Info,
			&tr!("prefs.keyboard.shortcut_now_runs", caps = caps.as_str(), label = row.label.as_str()),
			&tr!("prefs.keyboard.replaces_shortcuts", shortcuts = taken.join(", ").as_str()),
			&stencil_i18n::tr!("prefs.keyboard.undo"),
			"",
			move |doc: &mut Document| restore(doc, prefs, prev.clone()),
		);
	}
	Ok(())
}

/// Whether `shortcut` can run a command without taking a key programs and
/// text fields need: characters (and Space) need ⌃, ⌥ or ⌘ outside a
/// plugin block; ↵, ⇥, ⌫, ⌦ and ⎋ need a modifier; other keys bind bare.
fn bindable(shortcut: &Shortcut, scoped: bool) -> Result<(), String> {
	let m = shortcut.mods;
	let chord = m.secondary || m.alt || m.primary;
	let ok = match shortcut.key {
		Key::Char(_) | Key::Space => scoped || chord,
		Key::Enter | Key::Tab | Key::Backspace | Key::Delete | Key::Escape => chord || m.shift,
		_ => true,
	};
	if ok {
		Ok(())
	} else {
		let caps = keymap::caps(std::slice::from_ref(shortcut));
		let held = |pick: fn(&mut Modifiers) -> &mut bool| {
			let mut mods = Modifiers::default();
			*pick(&mut mods) = true;
			keymap::modifier_label(mods)
		};
		Err(tr!(
			"prefs.keyboard.add_modifier",
			ctrl = stencil_i18n::Arg::display(&held(|m| &mut m.secondary)),
			alt = stencil_i18n::Arg::display(&held(|m| &mut m.alt)),
			primary = stencil_i18n::Arg::display(&held(|m| &mut m.primary)),
			key = stencil_i18n::Arg::display(&keymap::label(&caps))
		))
	}
}

/// The keys tabs 1–9 bind by for a press of a digit: the digit row's
/// physical keys where the press names its key (any layout), else the
/// digits typed; `None` for any other key.
fn digit_row(press: &KeyPress) -> Option<Vec<Key>> {
	let physical = |n: u8| {
		format!("digit_{n}")
			.parse::<Shortcut>()
			.expect("digit keys parse")
			.key
	};
	let code = press.physical.code;
	if (0..=9).any(|n| physical(n) == Key::Other(code)) {
		return Some((1..=9).map(physical).collect());
	}
	match Shortcut::recorded(press)?.key {
		Key::Char(c) if c.is_ascii_digit() => {
			Some((b'1'..=b'9').map(|d| Key::Char(char::from(d))).collect())
		},
		_ => None,
	}
}

/// A changed row's Reset: its actions' default shortcuts back.
fn reset(doc: &mut Document, model: &mut TernPrefsModel, row: &Rc<Row>) {
	let settings = &mut model.settings;
	match &row.target {
		Target::One(action) => keymap::reset(settings, action),
		Target::Tabs => {
			let now = keymap::current();
			let defaults = Keymap::defaults(settings, &model.plugin_keys);
			let mut tabs: Vec<&Action> = Vec::new();
			for action in now
				.binds()
				.iter()
				.chain(defaults.binds())
				.flat_map(|(_, a)| a)
			{
				if matches!(action, Action::Tab(_)) && !tabs.contains(&action) {
					tabs.push(action);
				}
			}
			for tab in tabs {
				keymap::reset(settings, tab);
			}
		},
	}
	let _ = keymap::apply(&model.settings, &model.plugin_keys);
	let keybinds = model.settings.keybinds.clone();
	crate::view::defer(doc, move |app| {
		app.session.settings.keybinds = keybinds;
		crate::view::keys::apply(app);
	});
}

/// "Restore all defaults": drops every `keybinds` entry, with an Undo.
fn reset_all(doc: &mut Document, prefs: kit::Prefs) {
	let before = super::with_model(doc, prefs, |m| std::mem::take(&mut m.settings.keybinds));
	restore(doc, prefs, BTreeMap::new());
	toast_action(
		doc,
		ToastLevel::Success,
		&stencil_i18n::tr!("prefs.keyboard.restored_the_default_shortcuts"),
		"settings.json",
		&stencil_i18n::tr!("prefs.keyboard.undo"),
		"",
		move |doc: &mut Document| restore(doc, prefs, before.clone()),
	);
}

/// "Clear all shortcuts": unbinds every key but the essentials
/// ([`keymap::clear_all`]), with an Undo.
fn clear_all(doc: &mut Document, prefs: kit::Prefs) {
	let (before, after) = super::with_model(doc, prefs, |m| {
		let before = m.settings.keybinds.clone();
		keymap::clear_all(&mut m.settings);
		(before, m.settings.keybinds.clone())
	});
	restore(doc, prefs, after);
	toast_action(
		doc,
		ToastLevel::Success,
		&stencil_i18n::tr!("prefs.keyboard.cleared_all_shortcuts"),
		&stencil_i18n::tr!("prefs.keyboard.cleared_all_shortcuts_detail"),
		&stencil_i18n::tr!("prefs.keyboard.undo"),
		"",
		move |doc: &mut Document| restore(doc, prefs, before.clone()),
	);
}

/// Puts `keybinds` in effect, saved, and rebuilds the page.
fn restore(doc: &mut Document, prefs: kit::Prefs, keybinds: BTreeMap<String, Binding>) {
	// An Undo toast outlives the sheet and its settings snapshot. Apply only
	// the shortcut edits to the live settings, after pending field saves.
	kit::flush(doc, prefs);
	crate::view::defer(doc, move |app| {
		app.session.settings.keybinds = keybinds;
		crate::view::keys::apply(app);
		app.session.save_settings();
		kit::refresh(&mut app.ui, prefs);
	});
}

/// A keymap name as words (`add_next_occurrence`: "Add next occurrence").
fn words(id: &str) -> String {
	let text = id.replace('_', " ");
	let mut chars = text.chars();
	chars
		.next()
		.map_or_default(|c| c.to_uppercase().chain(chars).collect())
}

fn plugin_command<'a>(
	action: &Action,
	plugins: &'a PluginCommands,
) -> Option<&'a crate::plugins::Command> {
	match action {
		Action::Plugin(name) => plugins.get(name),
		_ => None,
	}
}

/// The row's name, also used when another command takes its shortcut.
fn label(action: &Action, plugin: Option<&crate::plugins::Command>) -> String {
	let way = |d: &Dir| match d {
		Dir::Left => tr!("prefs.keyboard.direction_left"),
		Dir::Right => tr!("prefs.keyboard.direction_right"),
		Dir::Up => tr!("prefs.keyboard.direction_up"),
		Dir::Down => tr!("prefs.keyboard.direction_down"),
	};
	match action {
		Action::Run(command) => command.label().into_owned(),
		Action::Palette => stencil_i18n::tr!("prefs.keyboard.command_palette").into_owned(),
		Action::Tab(n) => tr!("prefs.keyboard.show_tab_number", n = n + 1),
		Action::LastTab => stencil_i18n::tr!("prefs.keyboard.show_the_last_tab").into_owned(),
		Action::Focus(d) => tr!("prefs.keyboard.focus_block_direction", direction = way(d)),
		Action::Resize(d) => tr!("prefs.keyboard.move_divider_direction", direction = way(d)),
		Action::FindStep(true) => stencil_i18n::tr!("prefs.keyboard.older_find_match").into_owned(),
		Action::FindStep(false) => stencil_i18n::tr!("prefs.keyboard.newer_find_match").into_owned(),
		Action::Edge(true) => stencil_i18n::tr!("prefs.keyboard.scroll_to_top").into_owned(),
		Action::Edge(false) => stencil_i18n::tr!("prefs.keyboard.scroll_to_bottom").into_owned(),
		Action::Send(bytes) => match &bytes[..] {
			b"\x01" => stencil_i18n::tr!("prefs.keyboard.line_start").into_owned(),
			b"\x05" => stencil_i18n::tr!("prefs.keyboard.line_end").into_owned(),
			b"\x15" => stencil_i18n::tr!("prefs.keyboard.delete_to_line_start").into_owned(),
			b"\x1bb" => stencil_i18n::tr!("prefs.keyboard.word_left").into_owned(),
			b"\x1bf" => stencil_i18n::tr!("prefs.keyboard.word_right").into_owned(),
			b"\x1b\r" => stencil_i18n::tr!(
				"prefs.keyboard.send_esc",
				shortcut = crate::view::keymap::chord_label("enter")
			),
			_ => stencil_i18n::tr!("prefs.keyboard.send_text").into_owned(),
		},
		Action::Edit(_) => {
			let name = action.to_string();
			words(name.trim_start_matches("edit."))
		},
		Action::Code(chord) => words(chord.id()),
		Action::Markdown(chord) => words(chord.id()),
		Action::Git(key) => words(key.id()),
		Action::Browser(key) => key.label().into_owned(),
		Action::Sqlite(chord) => chord.label().trim_end_matches('…').to_owned(),
		Action::Notebook(chord) => chord.label().trim_end_matches('…').to_owned(),
		Action::Board(chord) => chord.label().trim_end_matches('…').to_owned(),
		Action::Canvas(chord) => chord.label().trim_end_matches('…').to_owned(),
		Action::Disasm(chord) => chord.label().trim_end_matches('…').to_owned(),
		Action::Plugin(name) => plugin.map_or_else(|| name.to_string(), |cmd| cmd.title.clone()),
	}
}

/// When the row's `bound` keys apply, if not always: its hint (the keymap name
/// is on its tooltip and in its search words, not in the sentence).
fn hint(action: &Action, bound: &[&[Shortcut]]) -> String {
	let when = match action {
		Action::FindStep(_) => tr!("prefs.keyboard.context_find"),
		Action::Edge(_) => tr!("prefs.keyboard.context_block"),
		Action::Send(_) => tr!("prefs.keyboard.context_shell"),
		Action::Edit(_) => tr!("prefs.keyboard.context_text"),
		Action::Code(stencil_code::keys::Chord::Find(_) | stencil_code::keys::Chord::FindStep(_)) => {
			tr!("prefs.keyboard.context_code_and_markdown")
		},
		Action::Code(stencil_code::keys::Chord::UseSelection) => {
			let taken: Vec<String> = bound
				.iter()
				.filter(|keys| switches_markdown_view(keys))
				.map(|keys| keymap::label(&keymap::caps(keys)))
				.collect();
			if taken.is_empty() {
				tr!("prefs.keyboard.context_code_and_rendered_markdown")
			} else {
				tr!("prefs.keyboard.context_code_markdown_switches", keys = taken.join(", ")).into()
			}
		},
		Action::Code(_) => tr!("prefs.keyboard.context_code"),
		Action::Markdown(_) => tr!("prefs.keyboard.context_markdown"),
		Action::Git(_) => tr!("prefs.keyboard.context_git"),
		Action::Browser(_) => tr!("prefs.keyboard.context_browser"),
		Action::Sqlite(_) => tr!("prefs.keyboard.context_sqlite"),
		Action::Notebook(_) => tr!("prefs.keyboard.context_notebook"),
		Action::Board(_) => tr!("prefs.keyboard.context_board"),
		Action::Canvas(_) => tr!("prefs.keyboard.context_canvas"),
		Action::Disasm(_) => tr!("prefs.keyboard.in_disassembler"),
		Action::Plugin(_) => tr!("prefs.keyboard.context_plugin"),
		Action::Run(Command::KeepQuick) => tr!("prefs.keyboard.context_quick"),
		Action::Run(
			Command::SelectAll
			| Command::RecordPane
			| Command::HibernatePane
			| Command::WakePane
			| Command::ToggleKeepAwake,
		) => {
			tr!("prefs.keyboard.context_terminal")
		},
		Action::Run(Command::CopySessionLink) => tr!("prefs.keyboard.context_omp"),
		_ => Cow::Borrowed(""),
	};
	when.into_owned()
}

/// The row's topic and its order there (editor rows keep keymap order).
fn place(action: &Action) -> (usize, usize) {
	let at = |c: Command| {
		Command::ALL
			.iter()
			.position(|&x| x == c)
			.unwrap_or(usize::MAX)
	};
	match action {
		Action::Palette | Action::Plugin(_) => (3, 0),
		Action::Tab(_) | Action::LastTab => (0, at(Command::NextTab)),
		Action::Focus(_) => (1, at(Command::PrevPane) + 1),
		Action::Resize(_) => (1, at(Command::Equalize)),
		Action::FindStep(_) => (2, at(Command::Find) + 1),
		// Under Inspect page, with the browser block's other keys.
		Action::Browser(_) => (1, at(Command::InspectPage) + 1),
		Action::Edge(_) => (2, at(Command::ScrollTop)),
		Action::Send(_) => (4, 0),
		Action::Edit(_) | Action::Code(_) | Action::Markdown(_) => (5, 0),
		Action::Sqlite(_) => (6, 0),
		Action::Notebook(_) => (7, 0),
		// After Notebooks.
		Action::Board(_) => (
			TOPICS
				.iter()
				.position(|&t| t == "topic_boards")
				.unwrap_or(7),
			0,
		),
		Action::Canvas(_) => (
			TOPICS
				.iter()
				.position(|&t| t == "topic_canvases")
				.unwrap_or(7),
			0,
		),
		Action::Disasm(_) => (
			TOPICS
				.iter()
				.position(|&t| t == "topic_disassembler")
				.unwrap_or(7),
			0,
		),
		Action::Git(_) => (TOPICS.iter().position(|&t| t == "topic_git").unwrap_or(9), 0),
		Action::Run(command) => (topic(*command), at(*command)),
	}
}

/// A command's topic.
const fn topic(command: Command) -> usize {
	match command {
		Command::NewTab
		| Command::NewWindow
		| Command::SwitchSession
		| Command::FindPane
		| Command::ShowRunning
		| Command::NewSession
		| Command::RenameSession
		| Command::SetSessionStartFolder
		| Command::LockSession
		| Command::CloseSession
		| Command::MoveSessionUp
		| Command::MoveSessionDown
		| Command::CollapseAllSessions
		| Command::ExpandAllSessions
		| Command::CloseTab
		| Command::ReopenClosedTab
		| Command::NextTab
		| Command::PrevTab
		| Command::NextTabAcross
		| Command::PrevTabAcross
		| Command::MoveTabRight
		| Command::MoveTabLeft
		| Command::Rename
		| Command::ShowPreviousTab
		| Command::TidyTabTitle
		| Command::CopySessionLink
		| Command::CopyTabId
		| Command::FocusTabs
		| Command::Peek
		| Command::MissionControl
		| Command::ToggleTabOrientation
		| Command::Tabs(_)
		| Command::GroupTabs(_)
		| Command::SortTabs(_)
		| Command::Sidebar
		| Command::SwitchHost
		| Command::AddRemoteHost
		| Command::TryDemo
		| Command::ConnectMobile
		| Command::NewSessionOnHost
		| Command::DisconnectHost
		| Command::ForgetHost
		| Command::SendToCloud
		| Command::CloudEnvironment
		| Command::SetUpCloudEnvironment => 0,
		Command::NewShellBlock
		| Command::ToggleTerminalGlimpse
		| Command::NewAgentBlock
		| Command::NewBrowserBlock
		| Command::NewTaskManagerBlock
		| Command::ProfileProcess
		| Command::NewBoardBlock
		| Command::OpenBoard
		| Command::OpenAsBoard
		| Command::NewCanvasBlock
		| Command::OpenCanvas
		| Command::NewWorkplane
		| Command::NewCarlyBlock
		| Command::NewGitBlock
		| Command::NewFilesBlock
		| Command::ReviewChanges
		| Command::NewDatabase
		| Command::NewMemoryDatabase
		| Command::OpenDatabase
		| Command::OpenDatabaseReadOnly
		| Command::OpenRecentDatabase
		| Command::OpenUrlInSplit
		| Command::FocusAddress
		| Command::InspectPage
		| Command::SplitRight
		| Command::SplitDown
		| Command::ClosePane
		| Command::Zoom
		| Command::BroadcastInput
		| Command::Equalize
		| Command::GrowPane
		| Command::ShrinkPane
		| Command::SizePane(_)
		| Command::NextPane
		| Command::PrevPane
		| Command::MovePane(_)
		| Command::MovePaneToTab
		| Command::MovePaneToSession
		| Command::CopyWorkingDirectory
		| Command::RecordPane
		| Command::HibernatePane
		| Command::WakePane
		| Command::ToggleKeepAwake
		| Command::Restart => 1,
		Command::Copy
		| Command::SelectAll
		| Command::Paste
		| Command::PasteSelection
		| Command::Find
		| Command::LineUp
		| Command::LineDown
		| Command::PageUp
		| Command::PageDown
		| Command::ScrollTop
		| Command::ScrollBottom
		| Command::PromptUp
		| Command::PromptDown
		| Command::ReplyStart
		| Command::ReplyWithSelection
		| Command::OpenScrollback
		| Command::CopyCommand
		| Command::CopyCommandOutput
		| Command::CopyCommandAndOutput
		| Command::FoldOutput
		| Command::Clear
		| Command::GotoDirectory
		| Command::InsertPath => 2,
		_ => 3,
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Key, KeyPress, Modifiers, Physical};

	use super::{AttrValue, Command, KeymapPreset, PluginKeys, Settings, TOPICS, digit_row, rows};

	#[test]
	fn settings_search_finds_the_shortcut_presets_by_name() {
		let session = crate::session::Session::new(Settings::default(), std::env::temp_dir(), true);
		let mut app = crate::view::Tern::new(session);
		crate::view::prefs::open(&mut app, Some(crate::view::prefs::Page::General));
		let label = stencil_i18n::search_key(&stencil_i18n::tr!("prefs.keyboard.shortcuts"));
		for preset in KeymapPreset::ALL {
			let name = preset.localized_label();
			stencil_kit::prefs::set_query(&mut app.ui, app.prefs.kit, &name);
			stencil_kit::prefs::sync(&mut app.ui, app.prefs.kit);
			let doc = &app.ui;
			let shown = doc.query_all(".pf-row").unwrap().into_iter().any(|row| {
				doc.attr(row, "hidden").is_none()
					&& doc
						.attr(row, "data-q")
						.and_then(AttrValue::text)
						.is_some_and(|q| q.starts_with(label.as_str()))
			});
			assert!(shown, "{name} finds the Shortcuts row");
		}
	}

	#[test]
	fn numbered_tabs_share_a_row_and_every_command_has_one() {
		let rows = rows(&Settings::default(), &super::PluginCommands::new(), &PluginKeys::default());
		#[cfg_attr(
			not(target_os = "macos"),
			expect(clippy::needless_collect, reason = "macOS indexes the rows below")
		)]
		let numbered: Vec<_> = rows
			.iter()
			.filter(|r| r.label.starts_with("Show tab"))
			.collect();
		assert_eq!(numbered.len(), 1, "one row for ⌘1…9 and ⌥1…9");
		// A Mac's own keys; a PC's read Ctrl in ⌘'s place.
		#[cfg(target_os = "macos")]
		{
			let caps: Vec<_> = numbered[0].chords.iter().map(|c| c.caps.clone()).collect();
			assert_eq!(caps, [vec!["⌘", "1–9"], vec!["⌥", "1–9"]]);
			assert_eq!(numbered[0].chords[0].binds.len(), 18, "⌘ by character and by position");
			let tab = rows
				.iter()
				.find(|r| r.label == "New tab")
				.expect("new tab row");
			assert_eq!(tab.chords[0].caps, ["⌘", "T"], "the chord menus show comes first");
		}
		// Unbound commands get a row to record a shortcut on.
		assert!(
			rows
				.iter()
				.any(|r| r.label == Command::SignOut.label() && r.chords.is_empty())
		);
		assert!(
			rows
				.iter()
				.all(|r| !r.changed && matches!(r.topic, super::Topic::Builtin(i) if i < TOPICS.len()))
		);
		// Send to cloud has a row only in builds that offer it.
		assert_eq!(
			rows.iter().any(|r| r.label == Command::SendToCloud.label()),
			super::cloud(),
			"the Send to cloud row follows cfg(cloud)"
		);
		assert_eq!(
			rows
				.iter()
				.any(|r| r.label == Command::NewWorkplane.label()),
			super::workplane(),
			"the New Workplane row follows cfg(workplane)"
		);
	}

	fn scoped_command() -> crate::plugins::Command {
		crate::plugins::Command {
			action:      "plugin.probe.next".into(),
			block:       Some("probe.view".into()),
			conditional: false,
			title:       "Next".into(),
			description: Some("Next change.".into()),
			group:       "Probe".into(),
			icon:        "puzzle".into(),
		}
	}

	#[test]
	fn scoped_plugin_recording_leaves_user_sequences_intact() {
		let mut app = crate::view::Tern::new(crate::session::Session::new(
			Settings::default(),
			std::env::temp_dir(),
			true,
		));
		let mut model = super::TernPrefsModel::default();
		let command = scoped_command();
		let name = command.action.clone();
		model.plugin_keys.actions.insert(name.clone());
		model
			.plugin_keys
			.scopes
			.insert(name.clone(), "probe.view".into());
		model.plugin_commands.insert(name.as_str().into(), command);
		model
			.settings
			.keybinds
			.insert("ctrl+g>g".into(), super::Binding::One("new_tab".into()));
		let before = model.settings.keybinds.clone();
		let _ = super::keymap::apply(&model.settings, &model.plugin_keys);
		let row = rows(&model.settings, &model.plugin_commands, &model.plugin_keys)
			.into_iter()
			.find(|row| matches!(&row.target, super::Target::One(super::Action::Plugin(_))))
			.expect("scoped row");
		let g = KeyPress::new(
			Key::Char('g'),
			stencil_ui::Held { ctrl: true, ..stencil_ui::Held::default() }
				.modifiers(model.settings.keyboard().keymap()),
		);
		let result = super::add(&mut app.ui, &mut model, &row, std::slice::from_ref(&g));
		assert_eq!(model.settings.keybinds, before);
		assert!(result.is_err());
		assert!(
			super::add(&mut app.ui, &mut model, &row, &[
				g,
				KeyPress::new(Key::Char('j'), Modifiers::default())
			])
			.is_err()
		);
		assert_eq!(model.settings.keybinds, before);
		let _ = super::keymap::apply(&Settings::default(), &PluginKeys::default());
	}

	#[test]
	fn scoped_plugin_shortcuts_name_their_block_and_allow_bare_characters() {
		let command = scoped_command();
		let commands = super::PluginCommands::from([(command.action.as_str().into(), command)]);
		let row = rows(&Settings::default(), &commands, &PluginKeys::default())
			.into_iter()
			.find(|row| matches!(&row.target, super::Target::One(super::Action::Plugin(_))))
			.expect("plugin command");
		assert_eq!(row.hint, "Next change. In probe.view blocks.");
		for key in [Key::Char('j'), Key::Space] {
			let chord = super::Shortcut { key, mods: Modifiers::default() };
			assert!(super::bindable(&chord, true).is_ok());
			assert!(super::bindable(&chord, false).is_err());
		}
	}

	#[test]
	fn plugin_shortcuts_reset_to_the_registered_keys_even_after_removal() {
		use super::{Action, Target, Topic, keymap};
		let mut settings = Settings::default();
		let plugin = crate::plugins::Command {
			action:      "plugin.board.open".into(),
			block:       None,
			conditional: false,
			title:       "会话看板".into(),
			description: Some("Browse conversations".into()),
			group:       "Board".into(),
			icon:        "puzzle".into(),
		};
		let bindings = PluginKeys {
			binds: vec![("ctrl+alt+shift+f8".into(), plugin.action.clone())],
			actions: std::iter::once(plugin.action.clone()).collect(),
			..PluginKeys::default()
		};
		let action = Action::Plugin(plugin.action.as_str().into());
		let commands = super::PluginCommands::from([(plugin.action.as_str().into(), plugin)]);
		let row = |settings: &Settings| {
			rows(settings, &commands, &bindings)
				.into_iter()
				.find(|row| matches!(&row.target, Target::One(a) if a == &action))
				.expect("registered command")
		};
		let _ = keymap::apply(&settings, &bindings);
		let initial = row(&settings);
		assert!(!initial.changed);
		assert_eq!(initial.label, "会话看板");
		assert_eq!(initial.hint, "Browse conversations");
		assert!(matches!(&initial.topic, Topic::Plugin(group) if group == "Board"));
		let keys = &initial.chords[0].binds[0].0;
		keymap::unbind(&mut settings, keys, &action);
		let _ = keymap::apply(&settings, &bindings);
		let removed = row(&settings);
		assert!(removed.changed && removed.chords.is_empty());
		keymap::reset(&mut settings, &action);
		let _ = keymap::apply(&settings, &bindings);
		assert!(settings.keybinds.is_empty());
		assert!(!row(&settings).changed);
		assert_eq!(keymap::current().get(keys), std::slice::from_ref(&action));

		let _ = keymap::bind(&mut settings, keys, &Action::Run(Command::NextTab));
		let _ = keymap::apply(&settings, &bindings);
		assert!(row(&settings).changed);
		keymap::reset(&mut settings, &action);
		let _ = keymap::apply(&settings, &bindings);
		assert_eq!(keymap::current().get(keys), [action]);
		let _ = keymap::apply(&settings, &PluginKeys::default());
	}

	#[test]
	fn use_selection_hint_names_only_the_shortcuts_that_switch_markdown_views() {
		use stencil_code::keys::Chord;
		use stencil_i18n::tr;

		use super::{Action, Target, keymap};

		let plugins = PluginKeys::default();
		let action = Action::Code(Chord::UseSelection);
		let mut settings = Settings::default();
		let hint = |settings: &Settings| {
			let _ = keymap::apply(settings, &plugins);
			rows(settings, &super::PluginCommands::new(), &plugins)
				.into_iter()
				.find(|row| matches!(&row.target, Target::One(a) if *a == action))
				.expect("Use selection for find row")
				.hint
				.clone()
		};
		let _ = keymap::apply(&settings, &plugins);
		let default = keymap::current()
			.keys(&action)
			.next()
			.expect("a default shortcut")
			.to_vec();
		let shared = tr!(
			"prefs.keyboard.context_code_markdown_switches",
			keys = keymap::label(&keymap::caps(&default))
		);
		let everywhere = tr!("prefs.keyboard.context_code_and_rendered_markdown");
		assert_eq!(hint(&settings), shared);

		let f6: stencil_ui::Shortcut = "f6".parse().expect("parses");
		let _ = keymap::bind(&mut settings, &[f6], &action);
		assert_eq!(hint(&settings), shared, "the default still switches views beside F6");

		keymap::unbind(&mut settings, &default, &action);
		assert_eq!(hint(&settings), everywhere, "F6 alone runs in rendered Markdown");
		let _ = keymap::apply(&Settings::default(), &plugins);
	}

	#[test]
	fn tabs_bind_by_the_digit_rows_position_where_the_key_is_known() {
		let cmd = Modifiers { primary: true, ..Modifiers::default() };
		// AZERTY: the key types `&` alone, its position is digit 1.
		let azerty = KeyPress {
			key:      Key::Char('&'),
			mods:     cmd,
			physical: Physical { code: stencil_ui::Code::Digit1, unshifted: Some('&') },
		};
		let keys = digit_row(&azerty).expect("a digit key");
		assert_eq!(
			keys[0],
			"digit_1"
				.parse::<stencil_ui::Shortcut>()
				.expect("parses")
				.key
		);
		let typed = digit_row(&KeyPress::new(Key::Char('4'), cmd)).expect("a digit");
		assert_eq!(typed[8], Key::Char('9'));
		assert!(digit_row(&KeyPress::new(Key::Char('a'), cmd)).is_none());
	}
}
