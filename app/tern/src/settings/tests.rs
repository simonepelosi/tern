use super::*;

/// Save a fixture edited from the file's current contents.
#[cfg(native)]
fn write(dir: &Path, changes: Value) -> io::Result<()> {
	let mut previous = Preferences::from(&Settings::load_from(dir));
	ui_state::save(dir, previous.update(changes))
}

#[cfg(native)]
#[test]
fn concurrent_writers_keep_both_edits_in_one_section() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join(FILE);
	std::fs::write(&path, br#"{"hibernate":{"future":7}}"#).unwrap();
	let mut a = Settings::load_from(dir.path());
	let mut b = a.clone();
	let mut first = Preferences::from(&a);
	let mut second = Preferences::from(&b);
	a.hibernate.idle_minutes = 90;
	b.hibernate.visible_idle_minutes = 120;
	let edits = first.update(a.changes().unwrap());
	let other = second.update(b.changes().unwrap());
	let start = std::sync::Arc::new(std::sync::Barrier::new(2));
	let peer = start.clone();
	let folder = dir.path().to_owned();
	let handle = stencil_thread::Builder::new("settings-test", stencil_thread::Qos::User)
		.spawn(move || {
			peer.wait();
			ui_state::save(&folder, other)
		})
		.unwrap();
	start.wait();
	ui_state::save(dir.path(), edits).unwrap();
	handle.join().unwrap().unwrap();
	let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
	assert_eq!(
		saved["hibernate"],
		serde_json::json!({"idle_minutes":90,"visible_idle_minutes":120,"future":7})
	);
}

#[test]
fn key_row_preserves_order_and_ignores_unknown_and_duplicate_keys() {
	let row =
		serde_json::json!({"key_row":["paste","ctrl","paste",null,"other","hide_keyboard","enter"]});
	let settings: Settings = serde_json::from_value(row).expect("a partial key row");
	assert_eq!(settings.key_row, [RowKey::Paste, RowKey::Ctrl, RowKey::HideKeyboard, RowKey::Enter]);
	assert_eq!(
		settings.changes().expect("settings diff"),
		serde_json::json!({"key_row":["paste","ctrl","hide_keyboard","enter"]})
	);
}

#[test]
fn key_row_missing_or_unusable_restores_the_built_in_keys() {
	for json in [r#"{}"#, r#"{"key_row":[]}"#, r#"{"key_row":["other"]}"#, r#"{"key_row":false}"#] {
		let settings: Settings = serde_json::from_str(json).expect("settings still load");
		assert_eq!(settings.key_row, RowKey::ALL);
		assert!(
			settings
				.changes()
				.expect("settings diff")
				.get("key_row")
				.is_none()
		);
	}
}

#[test]
fn show_key_row_reads_its_choices_and_defaults_alone_on_an_unknown_one() {
	for (word, choice) in [
		("always", ShowKeyRow::Always),
		("terminals", ShowKeyRow::Terminals),
		("never", ShowKeyRow::Never),
	] {
		let settings = Settings::parse(format!(r#"{{"show_key_row":"{word}"}}"#).as_bytes());
		assert_eq!(settings.show_key_row, choice);
	}
	for unknown in [r#""sometimes""#, "true", "null"] {
		let text = format!(r#"{{"show_key_row":{unknown},"key_row":["paste"],"font_size":17}}"#);
		let settings = Settings::parse(text.as_bytes());
		assert_eq!(settings.show_key_row, ShowKeyRow::Always, "{unknown}");
		assert_eq!(settings.key_row, [RowKey::Paste], "the settings beside it stay");
		assert_eq!(settings.font_size, 17);
	}
}

#[test]
fn hibernate_partial_override_and_clamp() {
	let defaults = HibernateSettings::default();
	let mut loaded: Settings =
		serde_json::from_str(r#"{"hibernate": {"idle_minutes": 0, "wake_on_type": false}}"#)
			.expect("json");
	assert_eq!(loaded.hibernate.enabled, defaults.enabled);
	assert_eq!(loaded.hibernate.visible_idle_minutes, defaults.visible_idle_minutes);
	assert_eq!(
		loaded.changes().expect("json"),
		serde_json::json!({"hibernate": {"idle_minutes": 0, "wake_on_type": false}})
	);

	loaded.hibernate.idle_minutes = u32::MAX;
	loaded.hibernate.min_rss_mb = u32::MAX;
	loaded.lsp.idle_timeout_secs = u32::MAX;
	loaded.clamp();
	assert_eq!(loaded.lsp.idle_timeout_secs, crate::settings::lsp::MAX_IDLE_TIMEOUT_SECS);
	assert_eq!(loaded.hibernate.idle_minutes, MAX_HIBERNATE_IDLE_MINUTES);
	assert_eq!(loaded.hibernate.min_rss_mb, MAX_HIBERNATE_RSS_MB);
	assert_eq!(loaded.hibernate.visible_idle_minutes, defaults.visible_idle_minutes);
}

#[test]
fn saves_only_values_off_their_defaults() {
	assert_eq!(Settings::default().changes().expect("json"), serde_json::json!({}));
	let mut settings = Settings { font_size: 15, right_option_as_ctrl: true, ..Settings::default() };
	settings.cursor.glide = 120;
	settings.sqlite.drop.quoted = false;
	settings.files.auto_save = AutoSave::AfterDelay(1200);
	settings.files.wrap_indent = WrapIndentSetting::Same;
	settings.files.markdown_editing = false;
	settings.prompt_parts.icons = Some(false);
	settings
		.keybinds
		.insert(String::from("ctrl+a"), Binding::One(String::from("new_tab")));
	let changes = settings.changes().expect("json");
	assert_eq!(
		changes,
		serde_json::json!({
			"font_size": 15,
			"right_option_as_ctrl": true,
			"cursor": {"glide": 120},
			"sqlite": {"drop": {"quoted": false}},
			"files": {
				"auto_save": {"after_delay": 1200},
				"wrap_indent": "same",
				"markdown_editing": false,
			},
			"prompt_parts": {"icons": false},
			"keybinds": {"ctrl+a": "new_tab"},
		})
	);
	assert_eq!(Settings::parse(changes.to_string().as_bytes()), settings);
}

#[cfg(native)]
#[test]
fn saved_default_files_view_does_not_override_a_restored_blocks_view() {
	use crate::session::{Pane, Session, attach::SavedPane, explorer::ViewMode, file::Where};

	let profile = tempfile::tempdir().unwrap();
	let dir = profile.path().to_path_buf();
	let mut session = Session::new(Settings::load_from(&dir), dir.clone(), true);
	let id = session.open_explorer(None, Where::Tab);
	session.update_explorer(id, |block| block.mode = ViewMode::List);
	let pane = session.pane(id).unwrap();
	let saved = serde_json::to_vec(&SavedPane::of(pane, id)).unwrap();

	session.settings.files.default_block_view = ViewMode::Columns;
	write(&dir, session.settings.changes().unwrap()).unwrap();
	assert_eq!(
		serde_json::from_slice::<Value>(&std::fs::read(dir.join(FILE)).unwrap()).unwrap(),
		serde_json::json!({"files": {"default_block_view": "columns"}}),
	);

	let mut reopened = Session::new(Settings::load_from(&dir), dir, true);
	let id = reopened.open_explorer(None, Where::Tab);
	assert_eq!(reopened.pane(id).and_then(Pane::explorer).unwrap().mode, ViewMode::Columns);

	let restored: SavedPane = serde_json::from_slice(&saved).unwrap();
	let pane = restored.pane(reopened.current_host(), id);
	assert_eq!(pane.explorer().unwrap().mode, ViewMode::List);
}

#[test]
fn vim_mode_does_not_opt_existing_users_into_reading_a_vimrc() {
	let mut settings = Settings::parse(br#"{"files":{"vim_mode":true}}"#);
	assert!(settings.files.vim_mode);
	assert!(!settings.files.use_vimrc);
	settings.files.vimrc_path = "~/dotfiles/vimrc".into();
	settings.files.use_vimrc = true;
	settings.files.vim_mode = false;
	let saved = settings.changes().unwrap();
	let restored = Settings::parse(saved.to_string().as_bytes());
	assert_eq!(restored.files, settings.files);
}

#[test]
fn background_round_trips_locally_and_rejects_a_bad_source_in_isolation() {
	let mut settings = Settings::parse(
		br#"{"background":{"source":{"folder":"Pictures/sky"},"interval":0,"opacity":180,
			"crossfade":false,"fade_ms":0}}"#,
	);
	let changes = settings.changes().expect("settings diff");
	assert_eq!(
		changes,
		serde_json::json!({"background": {
			"source": {"folder": "Pictures/sky"},
			"interval": 1, "opacity": 100, "crossfade": false, "fade_ms": 100
		}})
	);
	assert_eq!(Settings::parse(changes.to_string().as_bytes()), settings);
	assert!(!side::host_part(&settings).contains_key("background"));
	settings = Settings::parse(
		br#"{"background":{"source":{"unknown":"x"},"shuffle":false,"interval":999999,
			"fade_ms":999999}}"#,
	);
	assert_eq!(settings.background.source, None);
	assert!(!settings.background.shuffle);
	assert_eq!(settings.background.interval, BACKGROUND_INTERVAL_RANGE.1);
	assert_eq!(settings.background.fade_ms, BACKGROUND_FADE_MS_RANGE.1);
}

#[test]
fn app_icon_defaults_to_stencil_minimal_and_round_trips_locally() {
	assert_eq!(Settings::default().app_icon, AppIconStyle::StencilMinimal);
	assert_eq!(AppIconStyle::StencilMinimal.alternate_name(), None);
	let loaded = Settings::parse(br#"{"app_icon":"aurora-indigo"}"#);
	assert_eq!(loaded.app_icon, AppIconStyle::AuroraIndigo);
	let changes = loaded.changes().expect("settings diff");
	assert_eq!(changes, serde_json::json!({"app_icon": "aurora-indigo"}));
	assert_eq!(Settings::parse(changes.to_string().as_bytes()), loaded);
	assert!(
		!side::host_part(&loaded).contains_key("app_icon"),
		"app icon is a viewer-only preference"
	);
	assert_eq!(
		Settings::parse(br#"{"app_icon":"unknown-icon"}"#).app_icon,
		AppIconStyle::StencilMinimal
	);
	for style in AppIconStyle::ALL {
		if style != AppIconStyle::StencilMinimal {
			assert!(style.alternate_name().is_some(), "alternate icon name missing for {style:?}");
		}
	}
}

#[test]
fn a_background_file_survives_a_bad_sibling() {
	let input = br#"{"background":{"source":{"file":"~/Pictures/sky.gif"},"fade_ms":"slow"}}"#;
	let settings = Settings::parse(input);
	assert_eq!(
		settings.background.source,
		Some(BackgroundSource::File("~/Pictures/sky.gif".into()))
	);
	let mut changes = settings.changes().expect("settings diff");
	keep_unread(
		changes.as_object_mut().expect("settings"),
		Settings::values(input),
		&[],
		&Settings::default(),
	);
	assert_eq!(
		changes,
		serde_json::json!({"background":{"source":{"file":"~/Pictures/sky.gif"},"fade_ms":"slow"}})
	);
	assert_eq!(Settings::parse(changes.to_string().as_bytes()), settings);
}

#[test]
fn color_adjustments_bound_extremes_and_omit_neutral_values() {
	let mut settings = Settings::parse(
		br#"{"color_adjustments":{"brightness":-150,"luminance":25,"gamma":0,"vibrance":140}}"#,
	);
	let changes = settings.changes().unwrap();
	assert_eq!(
		changes,
		serde_json::json!({"color_adjustments":{"brightness":-100,"luminance":25,"gamma":50,"vibrance":100}})
	);
	assert_eq!(Settings::parse(changes.to_string().as_bytes()), settings);
	settings.color_adjustments = ColorAdjustments::default();
	assert_eq!(settings.changes().unwrap(), serde_json::json!({}));
}

#[test]
fn i18n_language_preference_round_trips_and_auto_is_omitted() {
	let settings = Settings::parse(br#"{"language":"pt-br"}"#);
	assert_eq!(settings.language.as_str(), "pt-BR");
	let changes = settings.changes().expect("json");
	assert_eq!(changes, serde_json::json!({"language": "pt-BR"}));
	assert_eq!(Settings::parse(changes.to_string().as_bytes()), settings);

	let auto = Settings::parse(br#"{"language":"auto"}"#);
	assert_eq!(auto.language, LanguagePref::Auto);
	assert_eq!(auto.changes().expect("json"), serde_json::json!({}));
}

#[test]
fn right_click_defaults_to_paste_and_round_trips_context_menu() {
	let defaults = Settings::default();
	assert_eq!(defaults.right_click, RightClick::Paste);
	assert!(
		defaults
			.changes()
			.expect("json")
			.get("right_click")
			.is_none()
	);

	let menu = Settings { right_click: RightClick::ContextMenu, ..Settings::default() };
	let changes = menu.changes().expect("json");
	assert_eq!(changes, serde_json::json!({"right_click": "context_menu"}));
	assert_eq!(Settings::parse(changes.to_string().as_bytes()), menu);
	assert_eq!(Settings::parse(br#"{"right_click":"paste"}"#).right_click, RightClick::Paste);
	assert_eq!(
		Settings::parse(br#"{"right_click":"copy_or_paste"}"#).right_click,
		RightClick::CopyOrPaste
	);
}

#[test]
fn browser_pinch_to_page_defaults_off_and_round_trips() {
	let defaults = Settings::default();
	assert!(!defaults.browser_pinch_to_page);
	assert!(
		defaults
			.changes()
			.expect("json")
			.get("browser_pinch_to_page")
			.is_none()
	);

	let enabled = Settings { browser_pinch_to_page: true, ..Settings::default() };
	let changes = enabled.changes().expect("json");
	assert_eq!(changes, serde_json::json!({"browser_pinch_to_page": true}));
	assert_eq!(Settings::parse(changes.to_string().as_bytes()), enabled);
}

#[test]
fn font_keys_move_both_sizes_and_keep_their_gap() {
	let mut s = Settings::default();
	s.zoom_font(16);
	assert_eq!((s.font_size, s.ui_size()), (16, 16), "the interface follows until set apart");
	s.set_font_size(18);
	assert_eq!((s.font_size, s.ui_size()), (18, 16), "the Font size alone");
	s.zoom_font(FONT_RANGE.1);
	assert_eq!((s.font_size, s.ui_size()), (FONT_RANGE.1, FONT_RANGE.1 - 2), "stops at the end");
	s.zoom_font(0);
	assert_eq!((s.font_size, s.ui_size()), (FONT_RANGE.0 + 2, FONT_RANGE.0), "and the start");
	s.reset_font();
	assert_eq!((s.font_size, s.ui_font_size), (DEFAULT_FONT, None));
}

#[test]
fn an_interface_size_set_apart_survives_a_reload() {
	// Even at the default: were it left out, it would follow the Font
	// size again.
	let settings =
		Settings { font_size: 16, ui_font_size: Some(DEFAULT_FONT), ..Settings::default() };
	let saved = settings.changes().expect("json").to_string();
	assert_eq!(Settings::parse(saved.as_bytes()).ui_size(), DEFAULT_FONT);
}

/// [`Settings::changes`] leaves out a section's fields at their defaults,
/// so every section must read a left-out field as [`Settings::default`]'s.
#[test]
fn every_section_reads_left_out_fields_as_the_defaults() {
	fn sections(value: &Value, path: &str, out: &mut Vec<String>) {
		let Some(fields) = value.as_object() else {
			return;
		};
		if !path.is_empty() {
			if !schema::is_section(path) {
				return;
			}
			out.push(path.to_owned());
		}
		for (key, field) in fields {
			let key = if path.is_empty() {
				key.clone()
			} else {
				format!("{path}.{key}")
			};
			sections(field, &key, out);
		}
	}
	let defaults = serde_json::to_value(Settings::default()).expect("json");
	let mut paths = Vec::new();
	sections(&defaults, "", &mut paths);
	for known in ["cursor", "prompt_parts", "files", "sqlite", "sqlite.drop", "carly", "agents"] {
		assert!(paths.iter().any(|path| path == known), "{known} in {paths:?}");
	}
	for path in paths {
		let mut tree = defaults.clone();
		*tree
			.pointer_mut(&format!("/{}", path.replace('.', "/")))
			.expect("section") = serde_json::json!({});
		let loaded: Settings =
			serde_json::from_value(tree).unwrap_or_else(|error| panic!("{path}: {error}"));
		assert_eq!(loaded, Settings::default(), "{path}");
	}
}

#[test]
fn load_drops_invalid_built_in_blank_and_duplicate_custom_agents() {
	let dir = std::env::temp_dir().join(format!("tern-settings-agents-{}", std::process::id()));
	std::fs::create_dir_all(&dir).expect("dir");
	let agent =
		|id: &str, command: &str| serde_json::json!({"id": id, "name": id, "command": command});
	let custom = [
		(agent("mine", "my-agent"), true),
		(agent("Mine", "x"), false),
		(agent("-mine", "x"), false),
		(agent(&"a".repeat(65), "x"), false),
		(agent("claude", "x"), false),
		(agent("blank", "  "), false),
		(agent("mine", "other"), false),
	];
	let json = serde_json::json!({
		"agents": {"custom": custom.iter().map(|(agent, _)| agent.clone()).collect::<Vec<_>>()}
	});
	std::fs::write(dir.join("settings.json"), json.to_string()).expect("write");
	let loaded = Settings::load_from(&dir);
	let _ = std::fs::remove_dir_all(&dir);
	let kept: Vec<_> = loaded
		.agents
		.custom
		.iter()
		.map(|agent| (agent.id.as_str(), agent.command.as_str()))
		.collect();
	assert_eq!(kept, [("mine", "my-agent")]);
	assert_eq!(custom.iter().filter(|(_, keep)| *keep).count(), kept.len());
}

#[test]
fn round_trips_defaults_missing_keys_and_clamps_the_font() {
	let dir = std::env::temp_dir().join(format!("tern-settings-{}", std::process::id()));
	let settings = Settings {
		theme: ThemePref::Dark,
		theme_light: Some(String::from("nord")),
		layout: Layout::Rail,
		font_size: 15,
		widgets: crate::widgets::classic(),
		overscroll: false,
		confirm_quit: false,
		native_prompt: false,
		prompt_style: PromptStyle::Starship,
		prompt_parts: Parts {
			palette: Some(stencil_term::prompt_bar::design::Palette::Nord),
			shape: stencil_term::PromptShape::Chips,
			char: stencil_term::prompt_bar::design::PromptChar::custom("»"),
			icons: Some(false),
			collapse: false,
			layout: Some(stencil_term::Layout {
				left:  vec![String::from("dir"), String::from("vcs")],
				right: vec![String::from("kubecontext")],
			}),
			..Parts::default()
		},
		msaa: Msaa::X4,
		keymap: KeymapPreset::Tmux,
		keymap_prefix: String::from("ctrl+a"),
		agent_placement: AgentPlacement::ReplaceIfAlone,
		reduce_motion: ReduceMotion::On,
		pointer_shape: PointerShape::Arrow,
		scrollbar: Scrollbar::Always,
		terminal_bidi: crate::settings::TerminalBidi::Always,
		..Settings::default()
	};
	let changes = settings.changes().expect("json");
	write(&dir, changes).expect("save");
	assert_eq!(Settings::load_from(&dir), settings);
	let saved = std::fs::read_to_string(dir.join(FILE)).expect("read");
	assert!(saved.contains(r#""prompt_style": "starship""#), "{saved}");
	assert!(saved.contains(r#""palette": "nord""#), "{saved}");
	assert!(saved.contains(r#""char": "custom:»""#), "{saved}");
	assert!(saved.contains(r#""msaa": "4x""#), "{saved}");
	assert!(saved.contains(r#""keymap": "tmux""#), "{saved}");
	assert!(saved.contains(r#""agent_placement": "replace_if_alone""#), "{saved}");
	assert!(saved.contains(r#""reduce_motion": "on""#), "{saved}");
	assert!(saved.contains(r#""pointer_shape": "arrow""#), "{saved}");
	assert!(saved.contains(r#""scrollbar": "always""#), "{saved}");
	assert!(saved.contains(r#""terminal_bidi": "always""#), "{saved}");
	assert_eq!(settings.prompt(), None);
	assert_eq!(settings.render_options().msaa, 4);
	std::fs::write(
		dir.join(FILE),
		br#"{"font_size": 400, "frames_queued": 0, "prompt_look": "native", "prompt_style": "bogus", "keymap": "zellij",
		"prompt_parts": {"palette": "blob", "fill": "text", "shape": "zigzag", "layout": ["dir"]},
		"keybinds": {"ctrl+a": "edit.select_all", "cmd+d": ["split_right", "new_tab"], "ctrl+b": []}}"#,
	)
	.expect("write");
	let loaded = Settings::load_from(&dir);
	let actions = |keys: &str| loaded.keybinds.get(keys).map(Binding::actions);
	assert_eq!(actions("ctrl+a"), Some(["edit.select_all".to_owned()].as_slice()));
	assert_eq!(actions("cmd+d"), Some(["split_right".to_owned(), "new_tab".to_owned()].as_slice()));
	assert_eq!(actions("ctrl+b"), Some([].as_slice()));
	assert_eq!(loaded.font_size, FONT_RANGE.1);
	assert_eq!(loaded.frames_queued, 1);
	assert_eq!(loaded.theme, ThemePref::System);
	assert_eq!(loaded.keymap, KeymapPreset::Tern);
	assert_eq!(loaded.prompt(), Some(PromptStyle::Imported));
	let parts = &loaded.prompt_parts;
	assert_eq!(parts.palette, None, "an unknown palette is the preset's");
	assert_eq!(parts.fill, Some(stencil_term::prompt_bar::design::Fill::Text));
	assert_eq!(parts.layout, None);
	assert!(parts.collapse);
	let odd: Settings = serde_json::from_str(r#"{"prompt_parts":"classic"}"#).expect("parse");
	assert_eq!(odd.prompt_parts, Parts::default());
	std::fs::write(dir.join(FILE), b"not json").expect("write");
	// Whether the relay is allowed is not known, so it is not.
	assert_eq!(Settings::load_from(&dir), Settings { relay: false, ..Settings::default() });
	let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn frame_rate_is_optional_and_independent_of_vsync() {
	assert_eq!(Settings::parse(br#"{"frame_rate":"60"}"#).frame_rate, FrameRate::Fps60);
	let unknown = Settings::parse(br#"{"frame_rate":"75","font_size":16}"#);
	assert_eq!(unknown.frame_rate, FrameRate::Display);
	assert_eq!(unknown.font_size, 16);
	let vsync_off = Settings::parse(br#"{"sync_to_display":false}"#);
	assert_eq!(vsync_off.frame_rate, FrameRate::Display);
	assert!(!vsync_off.render_options().vsync);
	assert!(vsync_off.changes().unwrap().get("frame_rate").is_none());
	for (frame_rate, expected) in
		FrameRate::ALL
			.into_iter()
			.zip([None, Some(120), Some(60), Some(30)])
	{
		let settings = Settings { frame_rate, ..Settings::default() };
		assert_eq!(settings.render_options().max_fps, expected);
	}
}

#[test]
fn an_unreadable_value_defaults_alone_and_saves_keep_what_did_not_read() {
	let dir = std::env::temp_dir().join(format!("tern-settings-unread-{}", std::process::id()));
	std::fs::create_dir_all(&dir).expect("dir");
	std::fs::write(
		dir.join(FILE),
		br#"{"tabs": "vertical", "widgets": [{"id": "cwd"}], "surface_wrap": false, "font_size": 15,
		"from_a_newer_tern": {"x": 1}, "cursor": {"glide": "fast", "blink": false}}"#,
	)
	.expect("write");
	let mut loaded = Settings::load_from(&dir);
	assert_eq!(loaded.tabs, TabOrientation::default());
	assert!(!loaded.widgets.is_empty() && !loaded.surface_wrap);
	assert_eq!(loaded.font_size, 15);
	assert_eq!((loaded.cursor.blink, loaded.cursor.glide), (false, 0));
	loaded.font_size = 16;
	loaded.widgets.clear();
	write(&dir, loaded.changes().expect("json")).expect("save");
	let saved: Value =
		serde_json::from_slice(&std::fs::read(dir.join(FILE)).expect("read")).expect("json");
	let _ = std::fs::remove_dir_all(&dir);
	assert_eq!(
		saved,
		serde_json::json!({
			"tabs": "vertical",
			"surface_wrap": false,
			"font_size": 16,
			"from_a_newer_tern": {"x": 1},
			"cursor": {"glide": "fast", "blink": false},
		})
	);
}

#[test]
fn removed_layout_names_and_null_widgets_load_leniently() {
	let loaded: Settings =
		serde_json::from_str(r#"{"layout":"Classic","font_size":15,"widgets":null}"#).expect("parse");
	assert_eq!(loaded.layout, Layout::default());
	assert_eq!(loaded.font_size, 15);
	assert!(loaded.widgets.is_empty());
	for name in ["Edge", "Strip", "bogus"] {
		let loaded: Settings =
			serde_json::from_str(&format!(r#"{{"layout":"{name}"}}"#)).expect("parse");
		assert_eq!(loaded.layout, Layout::Tiles, "{name}");
	}
	let loaded: Settings = serde_json::from_str(r#"{"layout":"Studio"}"#).expect("parse");
	assert_eq!(loaded.layout, Layout::Studio);
}

#[test]
fn a_shown_status_bar_migrates_to_the_classic_widgets_once() {
	let dir = std::env::temp_dir().join(format!("tern-settings-widgets-{}", std::process::id()));
	std::fs::create_dir_all(&dir).expect("dir");
	std::fs::write(dir.join(FILE), br#"{"status_bar": true}"#).expect("write");
	let mut loaded = Settings::load_from(&dir);
	assert_eq!(loaded.widgets, crate::widgets::classic());
	write(&dir, loaded.changes().expect("json")).expect("save");
	let saved: Value =
		serde_json::from_slice(&std::fs::read(dir.join(FILE)).expect("read")).expect("json");
	assert!(saved.get("widgets").is_some() && saved.get("status_bar").is_none(), "{saved}");
	loaded.widgets.clear();
	write(&dir, loaded.changes().expect("json")).expect("save");
	let emptied = Settings::load_from(&dir);
	std::fs::write(dir.join(FILE), br#"{"status_bar": true, "widgets": []}"#).expect("write");
	let both = Settings::load_from(&dir);
	let _ = std::fs::remove_dir_all(&dir);
	assert!(emptied.widgets.is_empty());
	assert!(both.widgets.is_empty());
}

#[test]
fn dimming_turned_off_stays_off_until_changed() {
	assert_eq!(Settings::parse(br#"{"dim_unfocused": true}"#).unfocused_dim, DEFAULT_DIM);
	assert_eq!(Settings::parse(br#"{"unfocused_dim": 90}"#).unfocused_dim, MAX_DIM);
	let both = br#"{"dim_unfocused": false, "unfocused_dim": 15}"#;
	assert_eq!(Settings::parse(both).unfocused_dim, 15);
	let dir = std::env::temp_dir().join(format!("tern-settings-dim-{}", std::process::id()));
	std::fs::create_dir_all(&dir).expect("dir");
	std::fs::write(dir.join(FILE), br#"{"dim_unfocused": false}"#).expect("write");
	let mut loaded = Settings::load_from(&dir);
	let off = loaded.unfocused_dim;
	// Back to the default, which a save leaves out: the retired key
	// must go with it, or the next load turns dimming off again.
	loaded.unfocused_dim = DEFAULT_DIM;
	write(&dir, loaded.changes().expect("json")).expect("save");
	let reset = Settings::load_from(&dir);
	let _ = std::fs::remove_dir_all(&dir);
	assert_eq!(off, 0);
	assert_eq!(reset.unfocused_dim, DEFAULT_DIM);
}

#[test]
fn a_bell_ripple_turned_on_becomes_full_ripples_once() {
	assert_eq!(Settings::parse(br#"{"bell_ripple": true}"#).ripples, Ripples::Full);
	assert_eq!(Settings::parse(br#"{"bell_ripple": false}"#).ripples, Ripples::Subtle);
	let both = br#"{"bell_ripple": true, "ripples": "off"}"#;
	assert_eq!(Settings::parse(both).ripples, Ripples::Off);
	let dir = std::env::temp_dir().join(format!("tern-settings-ripples-{}", std::process::id()));
	std::fs::create_dir_all(&dir).expect("dir");
	std::fs::write(dir.join(FILE), br#"{"bell_ripple": true}"#).expect("write");
	let mut loaded = Settings::load_from(&dir);
	let migrated = loaded.ripples;
	// Back to the default, which a save leaves out: the retired key must
	// go with it, or the next load turns Full on again.
	loaded.ripples = Ripples::default();
	write(&dir, loaded.changes().expect("json")).expect("save");
	let reset = Settings::load_from(&dir);
	let _ = std::fs::remove_dir_all(&dir);
	assert_eq!(migrated, Ripples::Full);
	assert_eq!(reset.ripples, Ripples::Subtle);
}

#[test]
fn kept_omp_look_names_become_their_themes() {
	let loaded = Settings::parse(br#"{"theme_dark": "dark-nord", "theme_light": "light"}"#);
	assert_eq!(loaded.theme_dark.as_deref(), Some("nord"));
	assert_eq!(loaded.theme_light.as_deref(), Some("classic"));
	// A light slot that kept a dark look keeps its theme: its light look.
	let crossed = Settings::parse(br#"{"theme_light": "dark-github"}"#);
	assert_eq!(crossed.theme_light.as_deref(), Some("github"));
}

#[test]
fn font_settings_round_trip_and_the_weight_clamps() {
	let settings = Settings {
		font_weight: 500,
		ui_font: String::from("Inter"),
		code_font: String::from("JetBrains Mono"),
		..Settings::default()
	};
	let json = serde_json::to_vec(&settings).expect("serialize");
	assert_eq!(Settings::parse(&json), settings);
	assert_eq!(Settings::parse(br#"{"font_weight": 2000}"#).font_weight, WEIGHT_RANGE.1);
	assert_eq!(Settings::parse(b"{}").font_weight, DEFAULT_WEIGHT);
}

#[test]
fn new_blocks_read_older_kinds_and_round_trip_ask() {
	assert_eq!(Settings::parse(b"{}").new_blocks, NewBlocks::Shell);
	assert_eq!(Settings::parse(br#"{"new_blocks": "Agent"}"#).new_blocks, NewBlocks::Agent);
	assert_eq!(Settings::parse(br#"{"new_blocks": "Shell"}"#).new_blocks, NewBlocks::Shell);
	let settings = Settings { new_blocks: NewBlocks::Ask, ..Settings::default() };
	let changes = settings.changes().expect("json");
	assert_eq!(changes, serde_json::json!({"new_blocks": "Ask"}));
	let json = serde_json::to_vec(&settings).expect("serialize");
	assert_eq!(Settings::parse(&json), settings);
	assert_eq!(
		Settings::parse(br#"{"new_blocks": "Sometimes", "font_size": 15}"#).new_blocks,
		NewBlocks::Shell,
		"an unknown word leaves just this setting at its default"
	);
}

#[test]
fn chat_autocorrect_defaults_on_and_round_trips_off() {
	assert!(Settings::default().chat_autocorrect);
	assert!(Settings::parse(b"{}").chat_autocorrect);
	let settings = Settings { chat_autocorrect: false, ..Settings::default() };
	let changes = settings.changes().expect("json");
	assert_eq!(changes, serde_json::json!({"chat_autocorrect": false}));
	let json = serde_json::to_vec(&settings).expect("serialize");
	assert_eq!(Settings::parse(&json), settings);
	assert!(!Settings::parse(br#"{"chat_autocorrect": false}"#).chat_autocorrect);
}

#[test]
fn agent_suggestions_are_opt_in() {
	assert!(!Settings::default().agent_suggestions);
	assert!(!Settings::parse(b"{}").agent_suggestions);
	let settings = Settings { agent_suggestions: true, ..Settings::default() };
	let changes = settings.changes().expect("json");
	assert_eq!(changes, serde_json::json!({"agent_suggestions": true}));
	assert_eq!(Settings::parse(br#"{"agent_suggestions": true}"#), settings);
}

#[test]
fn cell_adjustments_round_trip_and_load_leniently() {
	for (adjust, json) in [(CellAdjust::Px(-2), "-2"), (CellAdjust::Percent(12.5), r#""12.5%""#)] {
		let settings =
			Settings { adjust_cell_width: adjust, adjust_cell_height: adjust, ..Settings::default() };
		let saved = serde_json::to_string(&settings).expect("serialize");
		for key in ["adjust_cell_width", "adjust_cell_height"] {
			assert!(saved.contains(&format!(r#""{key}":{json}"#)), "{saved}");
		}
		assert_eq!(Settings::parse(saved.as_bytes()), settings);
	}
	let loaded = Settings::parse(br#"{"adjust_cell_width": "-7%", "font_size": 15}"#);
	assert_eq!(loaded.adjust_cell_width, CellAdjust::Percent(-7.0));
	for bad in [r#""tall""#, "2.5", "40000", "null"] {
		let loaded = Settings::parse(
			format!(r#"{{"adjust_cell_width": {bad}, "adjust_cell_height": {bad}, "font_size": 15}}"#)
				.as_bytes(),
		);
		assert_eq!(loaded.adjust_cell_width, CellAdjust::NONE, "{bad}");
		assert_eq!(loaded.adjust_cell_height, CellAdjust::NONE, "{bad}");
		assert_eq!(loaded.font_size, 15, "{bad}");
	}
}

#[test]
fn the_start_folder_resolves_under_home_and_falls_back_to_it() {
	let home = tempfile::tempdir().expect("home");
	let home = home.path();
	let code = home.join("code");
	std::fs::create_dir(&code).expect("code");
	std::fs::write(home.join("notes.txt"), "").expect("file");
	let absolute = code.to_string_lossy().into_owned();
	for (text, want) in [
		("", home.to_path_buf()),
		("  ", home.to_path_buf()),
		("~", home.to_path_buf()),
		("~/code", code.clone()),
		(" ~/code/ ", code.clone()),
		("code", code.clone()),
		(absolute.as_str(), code),
		("~/missing", home.to_path_buf()),
		("/nowhere/at/all", home.to_path_buf()),
		("~/notes.txt", home.to_path_buf()),
		("~code", home.to_path_buf()),
	] {
		assert_eq!(start_folder_in(text, home), want, "{text:?}");
	}
	let slashed = start_folder_in("~/code/", home);
	assert!(!slashed.to_string_lossy().ends_with('/'), "a prompt names it: {slashed:?}");
	let settings = Settings { start_folder: String::from("~/code"), ..Settings::default() };
	let changes = settings.changes().expect("json");
	assert_eq!(changes, serde_json::json!({"start_folder": "~/code"}));
	assert_eq!(Settings::parse(changes.to_string().as_bytes()), settings);
	assert_eq!(Settings::parse(b"{}").start_folder, "", "unset: home");
}

#[test]
fn the_shell_setting_starts_from_home_after_a_tilde() {
	let program = |shell: &str| Settings { shell: shell.to_owned(), ..Settings::default() };
	let nu = crate::session::home_dir().join(".local/bin/nu");
	assert_eq!(program(" ~/.local/bin/nu ").shell_program(), nu.to_string_lossy());
	assert_eq!(program("/opt/homebrew/bin/nu").shell_program(), "/opt/homebrew/bin/nu");
	assert_eq!(program("~nu").shell_program(), "~nu", "another user's home is not ours");
	assert_eq!(program("").shell_program(), crate::profile::shell());
}

/// The first-run question is answered once per machine, in a pane that
/// writes the answer straight to the file: a window that has not answered
/// must not erase it on its next save.
#[test]
fn a_first_run_answer_survives_a_save_that_has_not_answered() {
	let dir = std::env::temp_dir().join(format!("tern-settings-answer-{}", std::process::id()));
	std::fs::create_dir_all(&dir).expect("dir");
	std::fs::write(
		dir.join(FILE),
		br#"{"agents": {"auto_acp": true, "feedback_mcp": true}, "font_size": 15}"#,
	)
	.expect("write");
	let mut loaded = Settings::load_from(&dir);
	assert_eq!(loaded.agents.auto_acp, Some(true));
	assert!(loaded.agents.drafts_feedback());
	// A window that loaded before the answer, editing its own font: it has
	// no answer of its own to save.
	loaded.agents.auto_acp = None;
	loaded.agents.feedback_mcp = None;
	loaded.font_size = 16;
	write(&dir, loaded.changes().expect("json")).expect("save");
	let saved: Value =
		serde_json::from_slice(&std::fs::read(dir.join(FILE)).expect("read")).expect("json");
	let _ = std::fs::remove_dir_all(&dir);
	assert_eq!(saved["agents"]["auto_acp"], serde_json::json!(true));
	assert_eq!(saved["agents"]["feedback_mcp"], serde_json::json!(true));
	assert_eq!(saved["font_size"], serde_json::json!(16));
}

#[test]
fn old_fold_switches_carry_over_to_the_fold_switches() {
	let dir = std::env::temp_dir().join(format!("tern-settings-chat-{}", std::process::id()));
	std::fs::create_dir_all(&dir).expect("dir");
	let cases: &[(&str, bool, bool)] = &[
		("{}", true, false),
		(r#"{"surface_fold": true, "expand_thoughts": false}"#, true, true),
		(r#"{"surface_fold": false, "expand_thoughts": true}"#, false, false),
		(
			r#"{"surface_fold": true, "expand_thoughts": false, "surface_fold_work": false,
			"surface_fold_thinking": false}"#,
			false,
			false,
		),
	];
	for (text, work, thinking) in cases {
		std::fs::write(dir.join(FILE), text).expect("write");
		let loaded = Settings::load_from(&dir);
		assert_eq!(
			(loaded.surface_fold_work, loaded.surface_fold_thinking),
			(*work, *thinking),
			"{text}"
		);
	}
	let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(native)]
#[test]
fn local_state_migrates_without_moving_preferences_or_unknown_fields() {
	let dir = tempfile::tempdir().unwrap();
	let config = dir.path().join(FILE);
	let state = dir.path().join("state.json");
	std::fs::write(
		&config,
		br#"{
		"tabs_width": 294, "park_pile": 0.75, "font_size": 17,
		"file_tree": {"width": 321, "open": true, "hidden": false},
		"git": {"inspector_width": 410, "message_column_width": 540, "future": true},
		"sqlite": {"last_dir": "/data", "max_recent": 8}
	}"#,
	)
	.unwrap();
	std::fs::write(&state, br#"{"future":42,"font_size":22}"#).unwrap();
	let mut settings = Settings::load_from(dir.path());
	assert_eq!(settings.tabs_width, Some(294));
	assert_eq!(settings.font_size, 17);
	assert_eq!(settings.file_tree.width, 321);
	assert!(settings.file_tree.exclude.is_empty());
	assert!((settings.git.inspector_width - 410.0).abs() < f32::EPSILON);
	assert_eq!(settings.sqlite.last_dir, "/data");
	let json = |file: &Path| serde_json::from_slice::<Value>(&std::fs::read(file).unwrap()).unwrap();
	assert_eq!(
		json(&config),
		serde_json::json!({
			"font_size": 17, "file_tree": {"hidden": false}, "git": {"future": true},
			"sqlite": {"max_recent": 8}
		})
	);
	assert_eq!(json(&state)["git"]["message_column_width"], 540);
	assert_eq!(json(&state)["park_pile"], 0.75);
	let before = std::fs::read(&config).unwrap();
	settings.tabs_width = None;
	settings.file_tree.width = 352;
	write(dir.path(), settings.changes().unwrap()).unwrap();
	assert_eq!(std::fs::read(&config).unwrap(), before);
	assert_eq!(json(&state)["future"], 42);
	assert!(json(&state).get("tabs_width").is_none());
	assert_eq!(Settings::load_from(dir.path()), settings);
}

#[cfg(native)]
#[test]
fn import_dialog_choices_stay_in_the_state_file() {
	let dir = tempfile::tempdir().unwrap();
	let state = br#"{"sqlite":{"dialogs":{"csv_trim":false}}}"#;
	std::fs::write(dir.path().join("state.json"), state).unwrap();
	let mut settings = Settings::load_from(dir.path());
	assert!(!settings.sqlite.dialogs.csv_trim);
	settings.sqlite.dialogs.csv_header = false;
	write(dir.path(), settings.changes().unwrap()).unwrap();
	assert!(!dir.path().join(FILE).exists());
	assert_eq!(Settings::load_from(dir.path()), settings);
	// Back at its default, the choice leaves the state file.
	settings.sqlite.dialogs.csv_trim = true;
	write(dir.path(), settings.changes().unwrap()).unwrap();
	let reloaded = Settings::load_from(dir.path());
	assert!(reloaded.sqlite.dialogs.csv_trim);
	assert!(!reloaded.sqlite.dialogs.csv_header);
}

#[test]
fn toggling_git_changes_returns_to_the_quieter_view_last_used() {
	use GitChangesSetting::{Full, Gutter, Off};

	let dir = tempfile::tempdir().unwrap();
	let mut settings = Settings::default();
	let toggled = |settings: &mut Settings| {
		settings.files.toggle_git_changes();
		// Every step survives a restart.
		write(dir.path(), settings.changes().unwrap()).unwrap();
		*settings = Settings::load_from(dir.path());
		settings.files.git_changes
	};
	assert_eq!(toggled(&mut settings), Gutter, "nothing quieter was used yet");
	assert_eq!(toggled(&mut settings), Full);
	// Chosen in Settings, then left there too.
	settings.files.set_git_changes(Off);
	settings.files.set_git_changes(Full);
	assert_eq!(toggled(&mut settings), Off);
	assert_eq!(toggled(&mut settings), Full);
	assert_eq!(toggled(&mut settings), Off);
	// Written to `settings.json` or by a plugin, past the setter.
	settings.files.git_changes = Gutter;
	assert_eq!(toggled(&mut settings), Full);
	assert_eq!(toggled(&mut settings), Gutter);
}

#[cfg(unix)]
#[test]
fn local_state_changes_leave_a_linked_dotfile_untouched_after_migration() {
	let dir = tempfile::tempdir().unwrap();
	let config = dir.path().join(FILE);
	let target = dir.path().join("dotfile.json");
	std::os::unix::fs::symlink("dotfile.json", &config).unwrap();
	std::fs::write(&target, br#"{"tabs_width":290,"font_size":17}"#).unwrap();
	let mut settings = Settings::load_from(dir.path());
	assert_eq!(std::fs::read_link(&config).unwrap(), Path::new("dotfile.json"));
	assert_eq!(
		serde_json::from_slice::<Value>(&std::fs::read(&target).unwrap()).unwrap(),
		serde_json::json!({"font_size": 17})
	);
	let custom = "{ \"font_size\":17 }\n";
	std::fs::write(&target, custom).unwrap();
	settings.tabs_width = Some(370);
	write(dir.path(), settings.changes().unwrap()).unwrap();
	assert_eq!(std::fs::read_to_string(&target).unwrap(), custom);
	assert_eq!(Settings::load_from(dir.path()).tabs_width, Some(370));
}

#[cfg(native)]
#[test]
fn model_roles_keep_their_case_across_settings_saves() {
	let dir = tempfile::tempdir().unwrap();
	let mut settings = Settings::default();
	#[cfg(desktop)]
	{
		use crate::{
			session::Session,
			view::{Tern, prefs},
		};
		let mut app = Tern::new(Session::new(settings, dir.path().to_owned(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		prefs::open(&mut app, Some(prefs::Page::Files));
		app.render();
		// Settings › Files & Editor › Prediction model.
		let input = app.ui.query_all("input[placeholder='@smol']").unwrap()[0];
		app.ui.focus(input);
		app.ui
			.handle_input(stencil_ui::InputEvent::Text("@Prediction".into()));
		prefs::close(&mut app);
		settings = app.session.settings.clone();
	}
	#[cfg(not(desktop))]
	{
		settings.files.edit_prediction_model = "@Prediction".into();
	}
	settings.carly.model = "@Carly".into();
	write(dir.path(), settings.changes().unwrap()).unwrap();
	let saved = Settings::load_from(dir.path());
	assert_eq!(saved.files.edit_prediction_model, "@Prediction");
	assert_eq!(saved.carly.model(), "@Carly");
}

#[cfg(unix)]
#[test]
fn saving_creates_the_target_of_a_dangling_settings_link() {
	let dir = tempfile::tempdir().unwrap();
	let link = dir.path().join(FILE);
	std::os::unix::fs::symlink("dotfile.json", &link).unwrap();
	let settings = Settings { font_size: 17, ..Settings::default() };
	write(dir.path(), settings.changes().unwrap()).unwrap();
	assert_eq!(std::fs::read_link(link).unwrap(), Path::new("dotfile.json"));
	assert_eq!(Settings::load_from(dir.path()).font_size, 17);
}

#[cfg(unix)]
#[test]
fn saving_keeps_a_symlinked_file_a_link() {
	let root = std::env::temp_dir().join(format!("tern-settings-link-{}", std::process::id()));
	let dir = root.join("config");
	let dotfiles = root.join("dotfiles");
	std::fs::create_dir_all(&dir).expect("dir");
	std::fs::create_dir_all(&dotfiles).expect("dotfiles");
	let real = dotfiles.join(FILE);
	std::fs::write(&real, b"{}").expect("write");
	std::os::unix::fs::symlink(&real, dir.join(FILE)).expect("link");
	let settings = Settings { font_size: 17, ..Settings::default() };
	write(&dir, settings.changes().expect("json")).expect("save");
	assert!(
		std::fs::symlink_metadata(dir.join(FILE))
			.expect("meta")
			.file_type()
			.is_symlink()
	);
	assert!(
		std::fs::read_to_string(&real)
			.expect("read")
			.contains(r#""font_size": 17"#)
	);
	assert_eq!(Settings::load_from(&dir).font_size, 17);
	std::fs::remove_dir_all(&root).ok();
}

#[test]
fn hibernate_settings_route_host_and_viewer_sides() {
	use stencil_settings::Side;
	assert_eq!(side::of("hibernate.idle_minutes"), Some(Side::HOST));
	assert_eq!(side::of("hibernate.visible_idle_minutes"), Some(Side::HOST));
	assert_eq!(side::of("hibernate.min_rss_mb"), Some(Side::HOST));
	assert_eq!(side::of("hibernate.lazy_restore"), Some(Side::HOST));
	assert_eq!(side::of("hibernate.wake_on_type"), Some(Side::VIEWER));
	assert_eq!(side::of("hibernate.wake_on_focus"), Some(Side::VIEWER));
}

/// The relay setting fails closed, and what a dial reads is what the
/// settings screen loads.
#[test]
fn the_relay_is_on_without_a_say_and_off_when_the_file_cannot_tell() {
	let dir = tempfile::tempdir().expect("tmp");
	let file = dir.path().join(FILE);
	let relay = || {
		let loaded = Settings::load_from(dir.path()).relay;
		assert_eq!(Settings::saved_relay_in(dir.path()), loaded, "load and light read agree");
		loaded
	};
	assert!(relay(), "no file");
	for (text, on) in [
		(r#"{"font_size": 17}"#, true),
		(r#"{"relay": true}"#, true),
		(r#"{"relay": false}"#, false),
		(r#"{"relay": "false"}"#, false),
		(r#"{"relay": null}"#, false),
		(r#"{"relay": 1}"#, false),
		(r#"{"relay": true"#, false),
		("[]", false),
		("", false),
	] {
		std::fs::write(&file, text).expect("write");
		assert_eq!(relay(), on, "{text:?}");
	}
	// A directory where the file goes: it exists and reading it fails,
	// whoever runs the test.
	std::fs::remove_file(&file).expect("remove");
	std::fs::create_dir(&file).expect("dir");
	assert!(!relay(), "unreadable");
}
