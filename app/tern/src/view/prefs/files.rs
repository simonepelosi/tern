//! The Files & Editor page: how the Files pane lists and opens files, how file
//! blocks read text (Markdown, line numbers, wrapping), when they save, and
//! which editor "Open in editor" starts. These settings used to be spread
//! over General, Appearance and Git.

use stencil_kit::prefs::{self as kit, Steps, section, segmented, stepper, switch, text};
use stencil_ui::Document;

use super::TernPrefsModel;
use crate::{
	session::explorer::ViewMode,
	settings::{
		self, AutoSave, FilesSide, GitChangesSetting, LineNumberSetting, WhitespaceSetting,
		WrapIndentSetting, format_rulers, parse_rulers,
	},
	view::{
		commands::Command,
		keymap::{chord_label, command_label as key},
	},
};

/// The page's sections, by what the person is doing: finding files, reading
/// them, saving them, sending them elsewhere.
pub fn build(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	files_blocks(doc, prefs, model);
	opening(doc, prefs, model);
	reading(doc, prefs, model);
	ai(doc, prefs, model);
	saving(doc, prefs, model);
	language_servers(doc, prefs, model);
	#[cfg(desktop)]
	editor(doc, prefs, model);
}

/// `settings` without free-form text fields edited live while typing so
/// keystrokes never rebuild the page and drop focus.
pub fn discrete_lsp(
	settings: &crate::settings::lsp::LspSettings,
) -> crate::settings::lsp::LspSettings {
	crate::settings::lsp::LspSettings { custom_commands: String::new(), ..settings.clone() }
}

/// Language servers, their launch commands and the features they provide.
fn language_servers(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.files.lsp"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.lsp_enabled"),
		&stencil_i18n::tr!("prefs.files.lsp_enabled_hint"),
		|s| s.lsp.enabled,
		|s, v| s.lsp.enabled = v,
	);
	if model.settings.lsp.enabled {
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.lsp_completion"),
			&stencil_i18n::tr!("prefs.files.lsp_completion_hint"),
			|s| s.lsp.completion,
			|s, v| s.lsp.completion = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.lsp_hover"),
			&stencil_i18n::tr!("prefs.files.lsp_hover_hint"),
			|s| s.lsp.hover,
			|s, v| s.lsp.hover = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.lsp_signature_help"),
			&stencil_i18n::tr!("prefs.files.lsp_signature_help_hint"),
			|s| s.lsp.signature_help,
			|s, v| s.lsp.signature_help = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.lsp_inlay_hints"),
			&stencil_i18n::tr!("prefs.files.lsp_inlay_hints_hint"),
			|s| s.lsp.inlay_hints,
			|s, v| s.lsp.inlay_hints = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.lsp_semantic_tokens"),
			&stencil_i18n::tr!("prefs.files.lsp_semantic_tokens_hint"),
			|s| s.lsp.semantic_tokens,
			|s, v| s.lsp.semantic_tokens = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.lsp_diagnostics"),
			&stencil_i18n::tr!("prefs.files.lsp_diagnostics_hint"),
			|s| s.lsp.diagnostics,
			|s, v| s.lsp.diagnostics = v,
		);
		stepper(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.lsp_idle_timeout"),
			&stencil_i18n::tr!("prefs.files.lsp_idle_timeout_hint"),
			|s| i64::from(s.lsp.idle_timeout_secs),
			|s, v| s.lsp.idle_timeout_secs = u32::try_from(v).unwrap_or(0),
			Steps::new(0, i64::from(crate::settings::lsp::MAX_IDLE_TIMEOUT_SECS), 15)
				.unit(stencil_i18n::tr!("prefs.units.s"))
				.zero(stencil_i18n::tr!("prefs.zero.off")),
		);
		text(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.lsp_custom_commands"),
			&stencil_i18n::tr!("prefs.files.lsp_custom_commands_hint"),
			"rust=rust-analyzer; python=basedpyright-langserver --stdio",
			|s| s.lsp.custom_commands.clone(),
			|s, v| s.lsp.custom_commands = v,
		);
	}
}

/// The starting view for new Files blocks, not the sidebar tree.
fn files_blocks(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	use stencil_i18n::tr;

	let sec = section(doc, prefs, &tr!("prefs.files.files_blocks"));
	segmented(
		doc,
		prefs,
		model,
		sec,
		&tr!("prefs.files.default_block_view"),
		"",
		&[
			(ViewMode::Grid, &tr!("files_carly.explorer.grid_view")),
			(ViewMode::List, &tr!("files_carly.explorer.list_view")),
			(ViewMode::Columns, &tr!("files_carly.explorer.columns_view")),
			(ViewMode::Gallery, &tr!("files_carly.explorer.gallery_view")),
		],
		|s| s.files.default_block_view,
		|s, v| s.files.default_block_view = v,
	);
}

/// Files pane: where it stands, what it lists and what a click does.
fn opening(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.files.files_pane"));
	// The phone's Files is a page of its own, with no side to stand on.
	if !model.phone {
		segmented(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.side"),
			&stencil_i18n::tr!("prefs.files.side_hint"),
			&[
				(FilesSide::Left, &stencil_i18n::tr!("prefs.files.side_left")),
				(FilesSide::Right, &stencil_i18n::tr!("prefs.files.side_right")),
			],
			|s| s.file_tree.side,
			|s, v| s.file_tree.side = v,
		);
	}
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.show_hidden_files"),
		&stencil_i18n::tr!(
			"prefs.pages.dotfiles_show_in_files_shortcut_there",
			shortcut = stencil_i18n::Arg::display(&(chord_label("cmd+shift+.")))
		),
		|s| s.file_tree.hidden,
		|s, v| s.file_tree.hidden = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.show_ignored_files"),
		&stencil_i18n::tr!("prefs.pages.what_git_ignores_shows_dimmed"),
		|s| s.file_tree.ignored,
		|s, v| s.file_tree.ignored = v,
	);
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.exclude_files"),
		&stencil_i18n::tr!("prefs.files.exclude_files_hint"),
		"AGENTS.md, *.log, .agent",
		|s| s.file_tree.exclude.join(", "),
		|s, v| s.file_tree.exclude = stencil_files::search::parse_globs(&v),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.search_ignored_files"),
		&stencil_i18n::tr!(
			"prefs.pages.the_filter_shortcut_also_looks_inside_node",
			shortcut = stencil_i18n::Arg::display(&(key(Command::Find, "cmd+f")))
		),
		|s| s.file_tree.search_ignored,
		|s, v| s.file_tree.search_ignored = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.compact_folders"),
		&stencil_i18n::tr!("prefs.pages.a_lone_subfolder_joins_its_parent_s"),
		|s| s.file_tree.compact,
		|s, v| s.file_tree.compact = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.view_tabs"),
		&stencil_i18n::tr!("prefs.pages.view_tabs_hint"),
		|s| s.file_tree.view_tabs,
		|s, v| s.file_tree.view_tabs = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.reveal_the_active_file"),
		&stencil_i18n::tr!("prefs.pages.files_follows_the_editor_block_you_work"),
		|s| s.file_tree.reveal,
		|s, v| s.file_tree.reveal = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.open_on_click"),
		&stencil_i18n::tr!("prefs.pages.a_click_previews_a_file_otherwise_double"),
		|s| s.file_tree.preview_click,
		|s, v| s.file_tree.preview_click = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.move_focus_into_files"),
		&stencil_i18n::tr!("prefs.pages.from_a_block_beside_files"),
		|s| s.focus_enters_files,
		|s, v| s.focus_enters_files = v,
	);
}

/// Reading: how file blocks show text.
fn reading(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.files.reading"));
	let (min, max) = stencil_code::FONT_RANGE;
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.font_size"),
		&stencil_i18n::tr!("prefs.files.font_size_hint"),
		|s| i64::from(s.files.font_size),
		|s, v| s.files.font_size = u16::try_from(v).unwrap_or(settings::DEFAULT_FONT),
		Steps::new(i64::from(min), i64::from(max), 1).unit(stencil_i18n::tr!("prefs.units.px")),
	);
	let (min, max) = settings::CODE_LINE_HEIGHT;
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.line_height"),
		&stencil_i18n::tr!("prefs.files.line_height_hint"),
		|s| i64::from(s.files.line_height),
		|s, v| s.files.line_height = u16::try_from(v).unwrap_or(settings::CODE_LINE_HEIGHT.0),
		Steps::new(i64::from(min), i64::from(max), 5).unit(stencil_i18n::tr!("prefs.units.percent")),
	);
	if cfg!(target_os = "macos") {
		stepper(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.font_thicken"),
			&stencil_i18n::tr!("prefs.files.font_thicken_hint"),
			|s| i64::from(s.files.font_thicken),
			|s, v| s.files.font_thicken = u8::try_from(v).unwrap_or(u8::MAX),
			Steps::new(0, i64::from(u8::MAX), 15),
		);
	}
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.markdown_opens_as"),
		&stencil_i18n::tr!(
			"prefs.files.markdown_opens_as_hint",
			shortcut = stencil_i18n::Arg::display(&key(Command::ToggleSource, "cmd+e"))
		),
		&[
			(true, &stencil_i18n::tr!("prefs.files.rendered")),
			(false, &stencil_i18n::tr!("prefs.files.source")),
		],
		|s| s.files.markdown_rendered,
		|s, v| s.files.markdown_rendered = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.markdown_editing"),
		&stencil_i18n::tr!("prefs.files.markdown_editing_hint"),
		|s| s.files.markdown_editing,
		|s, v| s.files.markdown_editing = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.math_input"),
		&stencil_i18n::tr!("prefs.files.math_input_hint"),
		|s| s.files.math_input,
		|s, v| s.files.math_input = v,
	);
	if model.settings.files.math_input {
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.math_single_dollar"),
			&stencil_i18n::tr!("prefs.files.math_single_dollar_hint"),
			|s| s.files.math_single_dollar,
			|s, v| s.files.math_single_dollar = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.math_double_dollar"),
			&stencil_i18n::tr!("prefs.files.math_double_dollar_hint"),
			|s| s.files.math_double_dollar,
			|s, v| s.files.math_double_dollar = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.math_backslash_parens"),
			&stencil_i18n::tr!("prefs.files.math_backslash_parens_hint"),
			|s| s.files.math_backslash_parens,
			|s, v| s.files.math_backslash_parens = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.math_backslash_brackets"),
			&stencil_i18n::tr!("prefs.files.math_backslash_brackets_hint"),
			|s| s.files.math_backslash_brackets,
			|s, v| s.files.math_backslash_brackets = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.math_standalone_display"),
			&stencil_i18n::tr!("prefs.files.math_standalone_display_hint"),
			|s| s.files.math_standalone_display,
			|s, v| s.files.math_standalone_display = v,
		);
	}
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.line_numbers"),
		&stencil_i18n::tr!("prefs.files.line_numbers_hint"),
		&[
			(LineNumberSetting::Off, &LineNumberSetting::Off.label()),
			(LineNumberSetting::Absolute, &LineNumberSetting::Absolute.label()),
			(LineNumberSetting::Relative, &LineNumberSetting::Relative.label()),
			(LineNumberSetting::Hybrid, &LineNumberSetting::Hybrid.label()),
		],
		|s| s.files.effective_line_number_mode(),
		|s, v| {
			s.files.line_number_mode = v;
			s.files.line_numbers = v.is_on();
		},
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.font_ligatures"),
		&stencil_i18n::tr!("prefs.files.font_ligatures_hint"),
		|s| s.files.font_ligatures,
		|s, v| s.files.font_ligatures = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.minimap"),
		&stencil_i18n::tr!("prefs.files.minimap_hint"),
		|s| s.files.minimap,
		|s, v| s.files.minimap = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.whitespace"),
		&stencil_i18n::tr!("prefs.files.whitespace_hint"),
		&[
			(WhitespaceSetting::None, &WhitespaceSetting::None.label()),
			(WhitespaceSetting::Selection, &WhitespaceSetting::Selection.label()),
			(WhitespaceSetting::Boundary, &WhitespaceSetting::Boundary.label()),
			(WhitespaceSetting::Trailing, &WhitespaceSetting::Trailing.label()),
			(WhitespaceSetting::All, &WhitespaceSetting::All.label()),
		],
		|s| s.files.render_whitespace,
		|s, v| s.files.render_whitespace = v,
	);
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.rulers"),
		&stencil_i18n::tr!("prefs.files.rulers_hint"),
		&stencil_i18n::tr!("prefs.files.rulers_placeholder"),
		|s| format_rulers(&s.files.rulers),
		|s, v| s.files.rulers = parse_rulers(&v),
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.git_changes"),
		&stencil_i18n::tr!("prefs.files.git_changes_hint"),
		&[
			(GitChangesSetting::Full, &GitChangesSetting::Full.label()),
			(GitChangesSetting::Gutter, &GitChangesSetting::Gutter.label()),
			(GitChangesSetting::Off, &GitChangesSetting::Off.label()),
		],
		|s| s.files.git_changes,
		|s, v| s.files.set_git_changes(v),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.git_blame_inline"),
		&stencil_i18n::tr!("prefs.files.git_blame_inline_hint"),
		|s| s.files.git_blame_inline,
		|s, v| s.files.git_blame_inline = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.git_blame_gutter"),
		&stencil_i18n::tr!("prefs.files.git_blame_gutter_hint"),
		|s| s.files.git_blame_gutter,
		|s, v| s.files.git_blame_gutter = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.sticky_scroll"),
		&stencil_i18n::tr!("prefs.files.sticky_scroll_hint"),
		|s| s.files.sticky_scroll,
		|s, v| s.files.sticky_scroll = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.wrap_code"),
		&stencil_i18n::tr!(
			"prefs.files.wrap_code_hint",
			shortcut = stencil_i18n::Arg::display(&key(Command::ToggleWrap, "alt+z"))
		),
		|s| s.files.wrap_code,
		|s, v| s.files.wrap_code = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.wrap_prose"),
		&stencil_i18n::tr!("prefs.files.wrap_prose_hint"),
		|s| s.files.wrap_prose,
		|s, v| s.files.wrap_prose = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.wrap_indent"),
		&stencil_i18n::tr!("prefs.files.wrap_indent_hint"),
		&[
			(WrapIndentSetting::None, &stencil_i18n::tr!("prefs.files.whitespace_none")),
			(WrapIndentSetting::Same, &stencil_i18n::tr!("prefs.files.wrap_indent_same")),
			(WrapIndentSetting::Indent, &stencil_i18n::tr!("prefs.files.wrap_indent_extra")),
		],
		|s| s.files.wrap_indent,
		|s, v| s.files.wrap_indent = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.structured"),
		&stencil_i18n::tr!("prefs.files.structured_hint"),
		|s| s.files.structured,
		|s, v| s.files.structured = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.online"),
		&stencil_i18n::tr!("prefs.files.online_hint"),
		|s| s.files.online,
		|s, v| s.files.online = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.vim_mode"),
		&stencil_i18n::tr!("prefs.files.vim_mode_hint"),
		|s| s.files.vim_mode,
		|s, v| s.files.vim_mode = v,
	);
	#[cfg(desktop)]
	{
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.use_vimrc"),
			&stencil_i18n::tr!("prefs.files.use_vimrc_hint"),
			|s| s.files.use_vimrc,
			|s, v| s.files.use_vimrc = v,
		);
		text(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.vimrc_path"),
			&stencil_i18n::tr!("prefs.files.vimrc_path_hint"),
			if cfg!(windows) {
				"~/_vimrc"
			} else {
				"~/.vimrc"
			},
			|s| s.files.vimrc_path.clone(),
			|s, v| s.files.vimrc_path = v,
		);
	}
}

/// AI & Edit Predictions: inline ghost-text completions and custom FIM
/// endpoint.
fn ai(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.files.ai"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.edit_predictions"),
		&stencil_i18n::tr!(
			"prefs.files.edit_predictions_hint",
			shortcut = stencil_i18n::Arg::display(&key(Command::TriggerEditPrediction, "alt+\\"))
		),
		|s| s.files.edit_predictions,
		|s, v| s.files.edit_predictions = v,
	);
	#[cfg(desktop)]
	{
		text(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.prediction_endpoint"),
			&stencil_i18n::tr!("prefs.files.prediction_endpoint_hint"),
			"http://localhost:11434/api/generate",
			|s| s.files.edit_prediction_endpoint.clone(),
			|s, v| s.files.edit_prediction_endpoint = v,
		);
		text(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.files.prediction_model"),
			&stencil_i18n::tr!("prefs.files.prediction_model_hint"),
			"@smol",
			|s| s.files.edit_prediction_model.clone(),
			|s, v| s.files.edit_prediction_model = v,
		);
	}
}

/// Saving: auto-save and its delay.
fn saving(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.saving"));
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.auto_save"),
		&stencil_i18n::tr!(
			"prefs.pages.file_blocks_save_without_shortcut_never_over",
			shortcut = stencil_i18n::Arg::display(&(key(Command::Save, "cmd+s")))
		),
		&[
			(AutoSaveKind::Off, &stencil_i18n::tr!("prefs.pages.off")),
			(AutoSaveKind::Delay, &stencil_i18n::tr!("prefs.pages.after_a_delay")),
			(AutoSaveKind::Focus, &stencil_i18n::tr!("prefs.pages.on_focus_change")),
		],
		|s| AutoSaveKind::of(s.files.auto_save),
		|s, v| s.files.auto_save = v.with(s.files.auto_save),
	);
	if let AutoSave::AfterDelay(_) = model.settings.files.auto_save {
		stepper(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.pages.delay"),
			&stencil_i18n::tr!("prefs.pages.how_long_after_typing_stops_a_file"),
			|s| match s.files.auto_save {
				AutoSave::AfterDelay(ms) => i64::from(ms),
				_ => i64::from(settings::AUTO_SAVE_MS),
			},
			|s, v| {
				s.files.auto_save =
					AutoSave::AfterDelay(u32::try_from(v).unwrap_or(settings::AUTO_SAVE_MS));
			},
			Steps::new(250, 10_000, 250).unit(stencil_i18n::tr!("prefs.units.ms")),
		);
	}
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.files.format_on_save"),
		&stencil_i18n::tr!("prefs.files.format_on_save_hint"),
		|s| s.files.format_on_save,
		|s, v| s.files.format_on_save = v,
	);
}

/// Open in editor: the program "Open in <editor>" starts (also what Git
/// blocks open), this machine's.
#[cfg(desktop)]
fn editor(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.git.external_editor"));
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.git.editor"),
		&stencil_i18n::tr!("prefs.files.editor_hint"),
		&stencil_i18n::tr!("prefs.git.code_wait"),
		|s| s.git.external_editor.clone(),
		|s, v| s.git.external_editor = v,
	);
}

/// The auto-save choices the segmented control shows (the delay has its
/// own row).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoSaveKind {
	/// [`AutoSave::Off`].
	Off,
	/// [`AutoSave::AfterDelay`].
	Delay,
	/// [`AutoSave::OnFocusChange`].
	Focus,
}

impl AutoSaveKind {
	/// The choice `auto_save` is.
	const fn of(auto_save: AutoSave) -> Self {
		match auto_save {
			AutoSave::Off => Self::Off,
			AutoSave::AfterDelay(_) => Self::Delay,
			AutoSave::OnFocusChange => Self::Focus,
		}
	}

	/// This choice, keeping the delay `was` had.
	const fn with(self, was: AutoSave) -> AutoSave {
		match (self, was) {
			(Self::Off, _) => AutoSave::Off,
			(Self::Focus, _) => AutoSave::OnFocusChange,
			(Self::Delay, AutoSave::AfterDelay(ms)) => AutoSave::AfterDelay(ms),
			(Self::Delay, _) => AutoSave::AfterDelay(settings::AUTO_SAVE_MS),
		}
	}
}

#[cfg(all(test, native))]
mod tests {
	use crate::{
		session::Session,
		settings::Settings,
		view::{Tern, phone, prefs},
	};

	#[test]
	fn the_panes_side_is_offered_only_where_the_pane_can_show() {
		#[cfg(windows)]
		stencil_platform::set_app_identity(<Tern as stencil_window::App>::identity());
		for on_phone in [false, true] {
			let session = Session::new(Settings::default(), std::env::temp_dir(), true);
			let mut app = Tern::new(session);
			if on_phone {
				app.ui.set_viewport(390.0, 844.0, 3.0);
				phone::Script::Phone(None)
					.run(&mut app)
					.expect("the phone shell");
			}
			prefs::open(&mut app, Some(prefs::Page::Files));
			app.render();
			let text = app.ui.text_content(app.prefs.kit.target(&app.ui));
			let hidden_files = stencil_i18n::tr!("prefs.pages.show_hidden_files");
			let side = stencil_i18n::tr!("prefs.files.side");
			assert!(text.contains(hidden_files.as_ref()), "the page shows");
			assert_eq!(text.contains(side.as_ref()), !on_phone, "on a phone: {on_phone}");
		}
	}
}
