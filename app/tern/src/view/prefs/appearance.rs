//! Appearance: the theme gallery, backgrounds, text (fonts, line height,
//! cell width, snapping text to pixels, thickening), the cursor's motion,
//! interface style, panes (headers and the widget bar: what a pane says
//! about itself, the same in every layout) and the chat style.
//!
//! Each appearance keeps a theme of its own. The gallery shows one
//! appearance's looks as tiles (their background, text and swatch colors):
//! the wanted appearance's, or the other's once the Themes row's ☾ / ☀
//! switch over it chose that ([`slot_switch`]; its hint names the look kept
//! for each). Hovering or arrowing onto
//! a tile previews it on the whole window (as the theme picker does,
//! [`super::super::theme_picker::shown`]), the settings window's dim
//! lifting meanwhile; leaving the gallery restores the current theme; a
//! click or ⏎ keeps it as its appearance's theme. A mouse press
//! held on a tile peeks instead ([`hold_down`]): the settings window goes
//! see-through until let go, the panes behind it whole in that theme, and
//! the release keeps nothing.
//! A finger previews nothing: its press may start a pan through the
//! gallery, so it moves no focus and the tap alone keeps the theme.
//! While Tern follows omp's choice the section says so, naming the omp
//! profile it reads; once a theme is kept here, a button goes back to
//! following omp.
//!
//! On the phone ([`super::super::phone`]) the page leads with a specimen
//! pinned on top as the page scrolls: a slice of the app (a prompt with
//! `git log`, an omp reply, the composer) in the kept theme's colors. Under
//! it the System / Light / Dark segment, with icons, then the Themes switch
//! (Dark and Light, each with its count of looks) and the looks of the
//! appearance it shows as full-width rows: Following omp, then the themes
//! kept lately this session (Recent, [`Look`]), then the rest. A tap keeps
//! a theme at once; a long press peeks at it: the sheet fades away to show
//! the window itself in that theme, scaled to a card, with Use and Copy
//! name under it, until a choice or a press elsewhere. Styles of the window
//! the phone shell doesn't have (layout, material, tabs, title bar, the
//! widget bar, the mouse pointer) are left out there.

use std::{borrow::Cow, collections::BTreeMap};

use serde_json::{Value, json};
use stencil_color::Rgba;
use stencil_i18n::tr;
use stencil_kit::{
	FontKind, FontPicker, Menu, MenuItem,
	caret::{CaretShape, Pulse, Trail},
	cell::CellAdjust,
	focus::{self, Axis},
	prefs::{
		self, Get, Set, Steps, actions, row, section, segmented, stack, stepper, stepper_input,
		switch, switch_input, text,
	},
};
use stencil_math::Vec2;
use stencil_termview::FONT_RANGE;
use stencil_ui::{
	Document, Event, EventKind, InlineStyle, Key, NodeId, PointerButton, ScrollBlock, Tag,
	css::{Length, Property as P},
	ui,
};
use tern_icons::Icon;
use tern_surface::{ChatWidth, view::TAB_WIDTH};

use super::{
	super::touch::{self, Haptic},
	TernPrefsModel, kit,
};
#[cfg(native)]
use crate::settings::AppIconStyle;
#[cfg(desktop)]
use crate::settings::{BACKGROUND_FADE_MS_RANGE, BACKGROUND_INTERVAL_RANGE, BackgroundSource};
use crate::{
	profile::{Face, FontStyle},
	settings::{
		ComposerText, DEFAULT_BLUR, DEFAULT_GLASS_FROST, DEFAULT_PADDING, DEFAULT_WEIGHT, Density,
		DiffLayout, FIXED_BLUR, Headings, Layout, MAX_BLUR, MAX_CURSOR_GLIDE, MAX_DIM, MAX_GAP,
		MAX_PADDING, MarkdownColors, Material, PaneHeaders, PileScope, PointerShape, ProgramSettings,
		ReduceMotion, Ripples, Settings, TAB_WIDTH_RANGE, TabGrouping, TabOrientation, TabSorting,
		ThemePref, WEIGHT_RANGE, WelcomeIntro,
	},
	view::{Tern, commands::Command, keymap},
	widgets,
};

/// The gallery's tiles per row as laid out (`prefs.css`: three, four in a
/// wide window), for ↑↓: the tiles sharing the first one's row.
fn columns(doc: &mut Document, tiles: &[NodeId]) -> usize {
	let Some(&first) = tiles.first() else {
		return 1;
	};
	let y = doc.rect(first).raw().y;
	tiles
		.iter()
		.take_while(|&&t| (doc.rect(t).raw().y - y).abs() < 0.5)
		.count()
		.max(1)
}

/// The pickers of the grid's and code's families (Font, its styles, Code
/// font): fixed-pitch families first, each field a family list.
const GRID_FONTS: FontPicker = FontPicker { kind: FontKind::Mono, list: true };

/// The font sizes beside the Font and UI font fields: whole px, the number
/// alone.
const SIZES: Steps = Steps::new(FONT_RANGE.0 as i64, FONT_RANGE.1 as i64, 1);

/// The strengths Thicken text steps through.
const THICKEN: Steps = Steps::new(0, u8::MAX as i64, 15);

/// Builds the page.
pub fn build(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let phone = model.phone;
	let sec = if phone {
		phone_head(doc, prefs, model)
	} else {
		// Light, dark or the system's sits with the themes; the fonts and the
		// text's rendering follow under Text (as on the phone), so no heading
		// repeats the page's.
		let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.appearance.theme"));
		appearance(doc, prefs, model, sec);
		gallery(doc, prefs, model, sec);
		follow(doc, prefs, model, sec);
		#[cfg(desktop)]
		{
			import_row(doc, prefs, model, sec);
			background(doc, prefs, model);
		}
		#[cfg(native)]
		if model.app_icon_supported {
			app_icon_section(doc, prefs, model);
		}
		section(doc, prefs, &stencil_i18n::tr!("prefs.appearance.text"))
	};
	font(doc, prefs, model, sec);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.font_weight"),
		&stencil_i18n::tr!("prefs.appearance.the_terminal_grid_s_text_weight_bold"),
		|s| i64::from(s.font_weight),
		|s, v| s.font_weight = u16::try_from(v).unwrap_or(DEFAULT_WEIGHT),
		Steps::new(i64::from(WEIGHT_RANGE.0), i64::from(WEIGHT_RANGE.1), 100),
	);
	prefs::font(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.code_font"),
		&stencil_i18n::tr!("prefs.appearance.monospace_text_outside_the_grid_editors_and"),
		&stencil_i18n::tr!("prefs.appearance.ioskeley_mono_term"),
		GRID_FONTS,
		|s| s.code_font.clone(),
		|s, v| s.code_font = v,
	);
	let ctl = prefs::font(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.ui_font"),
		&stencil_i18n::tr!("prefs.appearance.the_interface_s_family_or_several_in"),
		"Geist",
		FontPicker { kind: FontKind::Text, list: true },
		|s| s.ui_font.clone(),
		|s, v| s.ui_font = v,
	);
	stepper_input(
		doc,
		prefs,
		model,
		ctl,
		&stencil_i18n::tr!("prefs.appearance.ui_font_size"),
		|s| i64::from(s.ui_size()),
		|s, v| s.ui_font_size = Some(size(v)),
		SIZES,
	);
	line_height(doc, prefs, model, sec);
	cell_width(doc, prefs, model, sec);
	padding(doc, prefs, model, sec);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.snap_text_to_pixels"),
		&stencil_i18n::tr!("prefs.appearance.draws_every_letter_on_whole_pixels_as"),
		|s| s.snap_text,
		|s, v| s.snap_text = v,
	);
	// CoreText's font smoothing is what thickens.
	if cfg!(target_os = "macos") {
		thicken(doc, prefs, model, sec);
	}
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.ripples"),
		&stencil_i18n::tr!("prefs.appearance.how_terminals_ripple_when_files_are"),
		&[
			(Ripples::Off, &stencil_i18n::tr!("prefs.pages.off")),
			(Ripples::Subtle, &stencil_i18n::tr!("prefs.appearance.subtle")),
			(Ripples::Full, &stencil_i18n::tr!("prefs.appearance.full")),
		],
		|s| s.ripples,
		|s, v| s.ripples = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.reduce_motion"),
		&stencil_i18n::tr!("prefs.appearance.system_follows_your_system_s_reduce_motion"),
		&[
			(ReduceMotion::System, &stencil_i18n::tr!("prefs.pages.system")),
			(ReduceMotion::On, &stencil_i18n::tr!("prefs.pages.on")),
			(ReduceMotion::Off, &stencil_i18n::tr!("prefs.pages.off")),
		],
		|s| s.reduce_motion,
		|s, v| s.reduce_motion = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.crt_power_off"),
		&stencil_i18n::tr!("prefs.appearance.closing_the_window_s_session_switches_it"),
		|s| s.crt_power_off,
		|s, v| s.crt_power_off = v,
	);

	cursor(doc, prefs, model, phone);
	crate::view::colors::settings(doc, prefs, model.settings.color_adjustments);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.appearance.interface_style"));
	// The phone shell has no layout, window material, tab bar or title bar
	// of its own to style.
	if !phone {
		window_style(doc, prefs, model, sec);
	}
	if model.android {
		switch(
			doc,
			prefs,
			model,
			sec,
			&tr!("prefs.appearance.desktop_when_unfolded"),
			&tr!("prefs.appearance.show_split_panes_on_the_inner_screen"),
			|s| s.desktop_when_unfolded,
			|s, v| s.desktop_when_unfolded = v,
		);
	}
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.glass_frost"),
		&stencil_i18n::tr!("prefs.appearance.how_much_menus_popovers_and_the_palette"),
		|s| i64::from(s.glass_frost),
		|s, v| s.glass_frost = u8::try_from(v).unwrap_or(DEFAULT_GLASS_FROST),
		Steps::new(0, 100, 5).unit(stencil_i18n::tr!("prefs.units.percent")),
	);
	let labels =
		std::array::from_fn::<_, { Density::ALL.len() }, _>(|i| Density::ALL[i].localized_label());
	let densities = std::array::from_fn::<_, { Density::ALL.len() }, _>(|i| {
		(Density::ALL[i], labels[i].as_ref())
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.density"),
		&stencil_i18n::tr!("prefs.appearance.blocks_flush_against_each_other_or_each"),
		&densities,
		|s| s.density,
		|s, v| s.density = v,
	);
	// The phone shell lays its panes and tabs out on its own.
	if !phone {
		stepper(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.appearance.pane_gap"),
			&stencil_i18n::tr!("prefs.appearance.how_far_apart_pane_cards_stand"),
			|s| i64::from(s.gaps(Some(s.layout)).pane),
			|s, v| s.pane_gap = u8::try_from(v).ok(),
			Steps::new(0, i64::from(MAX_GAP), 1).unit(stencil_i18n::tr!("prefs.units.px")),
		);
		stepper(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.appearance.edge_gap"),
			&stencil_i18n::tr!("prefs.appearance.how_far_pane_cards_sit_inside_the"),
			|s| i64::from(s.gaps(Some(s.layout)).edge),
			|s, v| s.edge_gap = u8::try_from(v).ok(),
			Steps::new(0, i64::from(MAX_GAP), 1).unit(stencil_i18n::tr!("prefs.units.px")),
		);
		window_tabs(doc, prefs, model, sec);
	}
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.program_icons"),
		&stencil_i18n::tr!("prefs.appearance.icons_in_place_of_programs_own_on"),
		&stencil_i18n::tr!("prefs.appearance.codex_provider_openai"),
		|s| icons_typed(&s.program_icons),
		|s, v| s.program_icons = icons_read(&v),
	);

	// What a pane says about itself, the same in every layout: its
	// directory and branch have one home — the widget bar while it holds the
	// Directory widget, else the pane headers.
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.appearance.panes"));
	let labels = std::array::from_fn::<_, { PaneHeaders::ALL.len() }, _>(|i| {
		PaneHeaders::ALL[i].localized_label()
	});
	let heads = std::array::from_fn::<_, { PaneHeaders::ALL.len() }, _>(|i| {
		(PaneHeaders::ALL[i], labels[i].as_ref())
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.pane_headers"),
		&stencil_i18n::tr!("prefs.appearance.the_pane_s_title_with_its_split"),
		&heads,
		|s| s.pane_headers,
		|s, v| s.pane_headers = v,
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.dim_unfocused_panes"),
		&stencil_i18n::tr!("prefs.appearance.how_far_panes_and_blocks_without_focus"),
		|s| i64::from(s.unfocused_dim),
		|s, v| s.unfocused_dim = u8::try_from(v).unwrap_or(MAX_DIM),
		Steps::new(0, i64::from(MAX_DIM), 5)
			.unit(stencil_i18n::tr!("prefs.units.percent"))
			.zero(stencil_i18n::tr!("prefs.zero.off")),
	);
	// The phone shell has no pile.
	if !phone {
		let labels = PileScope::ALL.map(PileScope::localized_label);
		let scopes = std::array::from_fn::<_, { PileScope::ALL.len() }, _>(|i| {
			(PileScope::ALL[i], labels[i].as_ref())
		});
		segmented(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.appearance.show_parked_panes"),
			&stencil_i18n::tr!("prefs.appearance.show_parked_panes_hint"),
			&scopes,
			|s| s.park_pile_scope,
			|s, v| s.park_pile_scope = v,
		);
	}
	if model.has_widget_bar {
		let ctl = actions(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.appearance.widgets"),
			&stencil_i18n::tr!("prefs.appearance.widgets_along_the_window_s_foot_the"),
		);
		let btn = doc.create(Tag::Button);
		doc.append(ctl, btn);
		ui!(patch doc, btn =>
			<button class="btn sm" on:click={|doc: &mut Document, _| {
				crate::view::defer(doc, |app| {
					super::close(app);
					crate::view::widgets::edit(app);
				});
			}}><i:sliders/>{stencil_i18n::tr!("prefs.appearance.edit_widgets")}</button>
		);
		let looks: Vec<(widgets::Look, &str)> =
			widgets::Look::ALL.iter().map(|&l| (l, l.label())).collect();
		segmented(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.appearance.widget_bar_style"),
			&stencil_i18n::tr!("prefs.appearance.how_the_bar_sets_its_widgets_apart"),
			&looks,
			|s| s.widget_look,
			|s, v| s.widget_look = v,
		);
	}
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.tmux_status_line"),
		&stencil_i18n::tr!("prefs.appearance.draw_the_status_line_of_tmux_running"),
		|s| s.tmux_status,
		|s, v| s.tmux_status = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.balance_splits"),
		&stencil_i18n::tr!("prefs.appearance.balance_splits_hint"),
		|s| s.balance_splits,
		|s, v| s.balance_splits = v,
	);

	programs(doc, prefs, model);
}

/// The App icon section: visual grid of Tern's built-in app icons, Stencil
/// Minimal first, with neutral-plate selection and instant live switching.
#[cfg(native)]
fn app_icon_section(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel) {
	let label = tr!("prefs.appearance.app_icon");
	let sec = section(doc, prefs, &label);
	let grid = doc.create(Tag::Div);
	doc.append(sec, grid);
	ui!(patch doc, grid =>
		<div class="tn-ic" role="radiogroup" aria-label={label.clone()}
			on:keydown={move |doc: &mut Document, ev: &mut Event| icon_gallery_key(doc, prefs, ev)}/>
	);
	let chosen = model.settings.app_icon;
	for style in AppIconStyle::ALL {
		let on = style == chosen;
		let name = style.label();
		let mut thumb = NodeId::default();
		let tile = doc.create(Tag::Button);
		doc.append(grid, tile);
		ui!(patch doc, tile =>
			<button class="tn-ic-t" class:on={on} role="radio"
				aria-checked={on.to_string()} aria-label={name} data-icon={style.slug()}
				on:click={move |doc: &mut Document, _| pick_app_icon(doc, prefs, style)}>
				<span ref={&mut thumb} class="tn-ic-img" aria-hidden="true"/>
				<span class="tn-ic-n"><span class="nm">{name}</span><i:check/></span>
			</button>
		);
		crate::view::app_icon::paint_preview(doc, thumb, style);
	}
	focus::rove(doc, grid);
}

/// Updates the mounted App icon picker's model and checked tile to `style`
/// without saving (used when an asynchronous platform switch is rejected).
#[cfg(native)]
pub(crate) fn sync_app_icon(doc: &mut Document, prefs: kit::Prefs, style: AppIconStyle) {
	super::with_model(doc, prefs, |m| {
		m.settings.app_icon = style;
	});
	check_app_icon(doc, prefs, style);
}

/// Checks `style`'s tile in the mounted App icon picker, if it shows.
#[cfg(native)]
fn check_app_icon(doc: &mut Document, prefs: kit::Prefs, style: AppIconStyle) {
	let page = prefs.doc(doc);
	if let Some(grid) = find(doc, page, "tn-ic") {
		let want = style.slug();
		for tile in doc.children(grid).to_vec() {
			let on = doc
				.attr(tile, "data-icon")
				.and_then(|v| v.text())
				.is_some_and(|slug| slug == want);
			doc.toggle_class(tile, "on", on);
			doc.set_attr(tile, "aria-checked", on.to_string());
		}
		focus::rove(doc, grid);
	}
}

/// Persists `style`, updates the icon picker's checked tile in place, and
/// switches the host's Dock / taskbar / Home Screen icon immediately.
#[cfg(native)]
fn pick_app_icon(doc: &mut Document, prefs: kit::Prefs, style: AppIconStyle) {
	let changed = super::with_model(doc, prefs, |m| {
		let changed = m.settings.app_icon != style;
		m.settings.app_icon = style;
		changed
	});
	check_app_icon(doc, prefs, style);
	if !changed {
		return;
	}
	crate::view::defer(doc, move |app| {
		app.session.settings.app_icon = style;
		app.session.save_settings();
		touch::haptic(app, Haptic::Selection);
		app.render();
	});
}

/// Arrow-key navigation across the app icon picker grid: moves the roving
/// Tab stop with focus (`focus::rove_to`), and Space/Enter selects the
/// focused tile.
#[cfg(native)]
fn icon_gallery_key(doc: &mut Document, prefs: kit::Prefs, ev: &mut Event) {
	if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
		return;
	}
	let Some(tile) = doc.focused().filter(|&n| doc.has_class(n, "tn-ic-t")) else {
		return;
	};
	let Some(grid) = doc.parent(tile) else {
		return;
	};
	let items = doc.children(grid).to_vec();
	let Some(at) = items.iter().position(|&t| t == tile) else {
		return;
	};
	let to = match ev.key {
		Some(Key::Left) => at.checked_sub(1),
		Some(Key::Right) => Some(at + 1),
		Some(Key::Up) => at.checked_sub(columns(doc, &items)),
		Some(Key::Down) => Some(at + columns(doc, &items)),
		Some(Key::Home) => Some(0),
		Some(Key::End) => items.len().checked_sub(1),
		Some(Key::Enter | Key::Space | Key::Char(' ')) => {
			ev.prevent();
			ev.stop();
			if let Some(style) = items
				.get(at)
				.and_then(|&t| doc.attr(t, "data-icon"))
				.and_then(|v| v.text())
				.and_then(|slug| AppIconStyle::ALL.into_iter().find(|s| s.slug() == slug))
			{
				pick_app_icon(doc, prefs, style);
			}
			return;
		},
		_ => return,
	};
	let next = to.and_then(|i| items.get(i)).copied();
	if next.is_none() && matches!(ev.key, Some(Key::Up | Key::Down)) {
		return;
	}
	ev.prevent();
	ev.stop();
	if let Some(next) = next {
		focus::rove_to(doc, grid, next);
		focus::focus(doc, next);
	}
}

/// The Appearance row: light, dark, or following the system; returns its
/// control slot.
fn appearance(
	doc: &mut Document,
	prefs: kit::Prefs,
	model: &mut TernPrefsModel,
	sec: NodeId,
) -> NodeId {
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.appearance"),
		&stencil_i18n::tr!("prefs.appearance.light_dark_or_following_the_system"),
		&[
			(ThemePref::System, &ThemePref::System.localized_label()),
			(ThemePref::Light, &ThemePref::Light.localized_label()),
			(ThemePref::Dark, &ThemePref::Dark.localized_label()),
		],
		|s| s.theme,
		|s, v| s.theme = v,
	)
}

#[cfg(desktop)]
fn background(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &tr!("prefs.background.title"));
	let source = model.settings.background.source.as_ref();
	let path = source.map_or("", BackgroundSource::path).to_owned();
	let ctl = super::path_row(
		doc,
		prefs,
		sec,
		&tr!("prefs.background.source"),
		&tr!("prefs.background.hint"),
	);
	crate::view::defer(doc, move |app| {
		if app.ui.contains(ctl) {
			background_picker(app, prefs, ctl, path);
		}
	});
	let Some(source) = source else {
		return;
	};
	let slides = matches!(source, BackgroundSource::Folder(_));
	stepper(
		doc,
		prefs,
		model,
		sec,
		&tr!("prefs.appearance.opacity"),
		&tr!("prefs.background.opacity_hint"),
		|s| i64::from(s.background.opacity),
		|s, v| s.background.opacity = u8::try_from(v).unwrap_or(100),
		Steps::new(0, 100, 5).unit(tr!("prefs.units.percent")),
	);
	if slides {
		let (min, max) = BACKGROUND_INTERVAL_RANGE;
		super::number(
			doc,
			prefs,
			model,
			sec,
			&tr!("prefs.background.interval"),
			&tr!("prefs.background.interval_hint"),
			|s| s.background.interval,
			|s, v| s.background.interval = v,
			min,
			max,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&tr!("prefs.background.shuffle"),
			&tr!("prefs.background.shuffle_hint"),
			|s| s.background.shuffle,
			|s, v| s.background.shuffle = v,
		);
		switch(
			doc,
			prefs,
			model,
			sec,
			&tr!("prefs.background.crossfade"),
			&tr!("prefs.background.crossfade_hint"),
			|s| s.background.crossfade,
			|s, v| s.background.crossfade = v,
		);
		if model.settings.background.crossfade {
			let (min, max) = BACKGROUND_FADE_MS_RANGE;
			stepper(
				doc,
				prefs,
				model,
				sec,
				&tr!("prefs.background.duration"),
				&tr!("prefs.background.duration_hint"),
				|s| i64::from(s.background.fade_ms),
				|s, v| s.background.fade_ms = u32::try_from(v).unwrap_or(BACKGROUND_FADE_MS_RANGE.1),
				Steps::new(i64::from(min), i64::from(max), 100).unit(tr!("prefs.units.ms")),
			);
		}
	}
}

#[cfg(desktop)]
fn background_preview(doc: &mut Document, node: NodeId, text: &str) {
	let path = (!text.trim().is_empty())
		.then(|| crate::view::git::pathpick::expand(text, Some(&crate::session::home_dir())));
	crate::view::explorer::local_thumbnail(doc, node, path.as_deref(), None);
}

/// Opening a directory in the completion list is navigation, not a request
/// to start a slideshow. Commit the finished path on Apply or Enter.
#[cfg(desktop)]
fn background_picker(app: &mut Tern, prefs: kit::Prefs, ctl: NodeId, path: String) {
	use crate::view::git::pathpick;

	let apply = app.ui.create(Tag::Button);
	let clear = app.ui.create(Tag::Button);
	let preview = app.ui.create(Tag::Div);
	app.ui.add_class(ctl, "tn-bg-picker");
	app.ui.add_class(preview, "tn-bg-preview");
	let empty = path.is_empty();
	let opts = pathpick::Opts {
		value:       &path,
		placeholder: "~/Pictures/",
		kind:        pathpick::Kind::File,
		inline:      false,
		source:      crate::browse::Source::Local,
		on_change:   std::rc::Rc::new(move |app, text| {
			pathpick::cancel_local(&mut app.ui, prefs.root());
			background_preview(&mut app.ui, preview, text);
			let changed = super::with_model(&app.ui, prefs, |m| {
				m.settings
					.background
					.source
					.as_ref()
					.map_or("", BackgroundSource::path)
					!= text.trim()
			});
			app.ui.set_attr(apply, "hidden", !changed);
			app.ui.set_attr(clear, "hidden", changed || empty);
		}),
	};
	let input = super::mount_path(app, ctl, &opts);
	let doc = &mut app.ui;
	pathpick::thumbnails(doc, input);
	doc.set_attr(input, "aria-label", tr!("prefs.background.source"));
	doc.append(ctl, apply);
	doc.append(ctl, clear);
	doc.append(ctl, preview);
	background_preview(doc, preview, &path);
	ui!(patch doc, apply =>
		<button class="btn sm" hidden={true} on:click={move |doc: &mut Document, _| {
			apply_background(doc, prefs, input);
		}}>{tr!("prefs.git.apply")}</button>
	);
	ui!(patch doc, clear =>
		<button class="btn sm" hidden={empty} on:click={move |doc: &mut Document, _| {
			set_background(doc, prefs, None);
		}}>{tr!("prefs.hosts.clear")}</button>
	);
	doc.on_event(ctl, EventKind::KeyDown, move |doc, ev| {
		if ev.target == input && ev.key == Some(Key::Enter) {
			ev.prevent();
			ev.stop();
			apply_background(doc, prefs, input);
		}
	});
}

#[cfg(desktop)]
fn apply_background(doc: &mut Document, prefs: kit::Prefs, input: NodeId) {
	use crate::view::git::pathpick;

	let text = doc.input_value(input).trim();
	if text.is_empty() {
		set_background(doc, prefs, None);
		return;
	}
	let text = text.to_owned();
	let previous = super::with_model(doc, prefs, |m| m.settings.background.source.clone());
	// The sheet root outlives the field: Apply still counts if the user
	// closes Settings or switches pages before the filesystem answers.
	let started = pathpick::read_local(
		doc,
		prefs.root(),
		move || {
			let source = if pathpick::expand(&text, Some(&crate::session::home_dir())).is_dir() {
				BackgroundSource::Folder(text)
			} else {
				BackgroundSource::File(text)
			};
			(previous, source)
		},
		|app, root, (previous, source)| {
			if app.session.settings.background.source != previous {
				return;
			}
			let prefs = kit::Prefs::from_root(root);
			if prefs.is_open(&app.ui) {
				set_background(&mut app.ui, prefs, Some(source));
			} else {
				// A closed sheet no longer mirrors other settings changes.
				app.session.settings.background.source = Some(source);
				app.session.save_settings();
				app.render();
			}
		},
	);
	if let Err(error) = started {
		stencil_kit::toast_level(
			doc,
			stencil_kit::ToastLevel::Error,
			&tr!("prefs.background.failed"),
			&error.to_string(),
		);
	}
}

#[cfg(desktop)]
fn set_background(doc: &mut Document, prefs: kit::Prefs, source: Option<BackgroundSource>) {
	crate::view::git::pathpick::cancel_local(doc, prefs.root());
	super::with_model(doc, prefs, |m| m.settings.background.source = source);
	kit::refresh(doc, prefs);
	kit::save_with::<TernPrefsModel>(doc, prefs, super::At::Client);
}

/// The window's own style (not on the phone): the layout, the material,
/// its opacity and blur.
fn window_style(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	let labels =
		std::array::from_fn::<_, { Layout::ALL.len() }, _>(|i| Layout::ALL[i].localized_label());
	let layouts =
		std::array::from_fn::<_, { Layout::ALL.len() }, _>(|i| (Layout::ALL[i], labels[i].as_ref()));
	let ctl = segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.layout"),
		&tr!(
			"prefs.appearance.layout_hint",
			shortcut =
				stencil_i18n::Arg::display(&(keymap::command_label(Command::NextLayout, "ctrl+cmd+l"))),
		),
		&layouts,
		|s| s.layout,
		|s, v| s.layout = v,
	);
	stack(doc, ctl);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.slide_between_tabs"),
		&stencil_i18n::tr!("prefs.appearance.in_tiles_tabs_sit_side_by_side"),
		|s| s.tab_slide,
		|s, v| s.tab_slide = v,
	);
	let labels =
		std::array::from_fn::<_, { Material::ALL.len() }, _>(|i| Material::ALL[i].localized_label());
	let materials = std::array::from_fn::<_, { Material::ALL.len() }, _>(|i| {
		(Material::ALL[i], labels[i].as_ref())
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.material"),
		&stencil_i18n::tr!("prefs.appearance.what_the_window_s_surfaces_are_made"),
		&materials,
		|s| s.material,
		|s, v| {
			s.material = v;
		},
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.opacity"),
		&stencil_i18n::tr!("prefs.appearance.how_much_the_terminal_s_background_hides"),
		|s| i64::from(s.opacity),
		|s, v| s.opacity = u8::try_from(v).unwrap_or(100),
		Steps::new(0, 100, 5).unit(stencil_i18n::tr!("prefs.units.percent")),
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.pane_opacity"),
		&stencil_i18n::tr!("prefs.appearance.how_much_the_panes_background_hides"),
		|s| i64::from(s.pane_opacity.unwrap_or(s.opacity)),
		|s, v| s.pane_opacity = Some(u8::try_from(v).unwrap_or(100)),
		Steps::new(0, 100, 5).unit(stencil_i18n::tr!("prefs.units.percent")),
	);
	if FIXED_BLUR {
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.appearance.blur"),
			&stencil_i18n::tr!("prefs.appearance.whether_clear_blurs_the_desktop_behind_the"),
			|s| s.blur > 0,
			|s, v| s.blur = if v { DEFAULT_BLUR } else { 0 },
		);
	} else {
		stepper(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.appearance.blur"),
			&stencil_i18n::tr!("prefs.appearance.how_far_clear_blurs_the_desktop_behind"),
			|s| i64::from(s.blur),
			|s, v| s.blur = u8::try_from(v).unwrap_or(MAX_BLUR),
			Steps::new(0, i64::from(MAX_BLUR), 4)
				.unit(stencil_i18n::tr!("prefs.units.pt"))
				.zero(stencil_i18n::tr!("prefs.zero.off")),
		);
	}
}

/// The window's tabs and title bar (not on the phone): along the top or
/// the side, hiding side tabs, the system's title bar or traffic lights.
fn window_tabs(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.tabs"),
		&tr!(
			"prefs.appearance.tabs_hint",
			shortcut = stencil_i18n::Arg::display(
				&(keymap::command_label(Command::ToggleTabOrientation, "cmd+shift+s"))
			),
		),
		&[
			(TabOrientation::Horizontal, &stencil_i18n::tr!("prefs.appearance.top")),
			(TabOrientation::Vertical, &stencil_i18n::tr!("prefs.appearance.side")),
		],
		|s| s.tabs,
		|s, v| s.tabs = v,
	);
	if model.settings.tabs == TabOrientation::Vertical {
		segmented(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.appearance.group_side_tabs"),
			&stencil_i18n::tr!("prefs.appearance.group_side_tabs_hint"),
			&TabGrouping::ALL
				.map(|by| (by, by.localized_label()))
				.each_ref()
				.map(|(by, label)| (*by, &**label)),
			|s| s.tab_grouping,
			|s, v| s.tab_grouping = v,
		);
		segmented(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.appearance.sort_side_tabs"),
			&stencil_i18n::tr!("prefs.appearance.sort_side_tabs_hint"),
			&TabSorting::ALL
				.map(|by| (by, by.localized_label()))
				.each_ref()
				.map(|(by, label)| (*by, &**label)),
			|s| s.tab_sorting,
			|s, v| s.tab_sorting = v,
		);
	}
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.hide_side_tabs"),
		&tr!(
			"prefs.appearance.hide_side_tabs_hint",
			shortcut = stencil_i18n::Arg::display(&(keymap::command_label(Command::Sidebar, "cmd+b"))),
		),
		|s| s.tabs_autohide,
		|s, v| s.tabs_autohide = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.resizable_side_tabs"),
		&stencil_i18n::tr!("prefs.appearance.drag_the_side_tab_bar_s_edge_to_resize_it"),
		|s| s.tabs_resizable,
		|s, v| s.tabs_resizable = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.scroll_over_side_tabs_to_switch_tabs"),
		&stencil_i18n::tr!("prefs.appearance.a_mouse_wheel_or_trackpad_scroll_over"),
		|s| s.wheel_tabs,
		|s, v| s.wheel_tabs = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.number_side_tabs_across_sessions"),
		&stencil_i18n::tr!("prefs.appearance.tab_numbers_and_their_shortcuts_count_every"),
		|s| s.global_tab_numbers,
		|s, v| s.global_tab_numbers = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.show_agent_activity_in_tabs"),
		&stencil_i18n::tr!("prefs.appearance.under_a_tab_s_name_what_its_agent_says"),
		|s| s.tab_activity,
		|s, v| s.tab_activity = v,
	);
	#[cfg(any(target_os = "linux", windows))]
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.system_title_bar"),
		&stencil_i18n::tr!("prefs.appearance.the_system_s_title_bar_and_window"),
		|s| s.system_title_bar,
		|s, v| s.system_title_bar = v,
	);
	#[cfg(target_os = "macos")]
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.system_traffic_lights"),
		&stencil_i18n::tr!("prefs.appearance.macos_s_own_close_minimize_and_full"),
		|s| s.system_traffic_lights,
		|s, v| s.system_traffic_lights = v,
	);
}

/// The Programs section: how omp's chat reads, its composer, edits and tab
/// width in code.
fn programs(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.appearance.programs"));
	let widths = ChatWidth::ALL.map(|w| (w, w.label()));
	let widths = widths.each_ref().map(|(w, label)| (*w, label.as_ref()));
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.chat_width"),
		&stencil_i18n::tr!("prefs.appearance.how_wide_the_chat_s_column_runs"),
		&widths,
		|s| s.chat_width,
		|s, v| s.chat_width = v,
	);
	let labels = std::array::from_fn::<_, { WelcomeIntro::ALL.len() }, _>(|i| {
		WelcomeIntro::ALL[i].localized_label()
	});
	let intros = std::array::from_fn::<_, { WelcomeIntro::ALL.len() }, _>(|i| {
		(WelcomeIntro::ALL[i], labels[i].as_ref())
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.welcome_intro"),
		&stencil_i18n::tr!("prefs.appearance.how_an_empty_reader_chat_opens_a"),
		&intros,
		|s| s.welcome_intro,
		|s, v| s.welcome_intro = v,
	);
	let labels = std::array::from_fn::<_, { ProgramSettings::ALL.len() }, _>(|i| {
		ProgramSettings::ALL[i].localized_label()
	});
	let windows = std::array::from_fn::<_, { ProgramSettings::ALL.len() }, _>(|i| {
		(ProgramSettings::ALL[i], labels[i].as_ref())
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.omp_settings"),
		&stencil_i18n::tr!("prefs.appearance.how_omp_s_settings_opens_a_window"),
		&windows,
		|s| s.program_settings,
		|s, v| s.program_settings = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.agents_tray"),
		&stencil_i18n::tr!("prefs.appearance.omp_s_running_subagents_and_background_jobs"),
		|s| s.agents_tray,
		|s, v| s.agents_tray = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.agent_inspector"),
		&stencil_i18n::tr!("prefs.appearance.agent_inspector_hint"),
		|s| s.agent_inspector,
		|s, v| s.agent_inspector = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.composer"),
		&stencil_i18n::tr!("prefs.appearance.how_omp_s_composer_shows_your_draft"),
		&[
			(ComposerText::Plain, &ComposerText::Plain.localized_label()),
			(ComposerText::Markdown, &ComposerText::Markdown.localized_label()),
		],
		|s| s.composer_text,
		|s, v| s.composer_text = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.markdown_headings"),
		&stencil_i18n::tr!("prefs.appearance.annotated_keeps_headings_at_text_size_bold"),
		&[
			(None, "Automatic"),
			(Some(Headings::Annotated), &Headings::Annotated.localized_label()),
			(Some(Headings::Sized), &Headings::Sized.localized_label()),
		],
		|s| s.surface_headings,
		|s, v| s.surface_headings = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.markdown_colors"),
		&stencil_i18n::tr!("prefs.appearance.theme_draws_headings_inline_code_and_bullets"),
		&[
			(None, &stencil_i18n::tr!("prefs.pages.automatic")),
			(Some(MarkdownColors::Plain), &MarkdownColors::Plain.localized_label()),
			(Some(MarkdownColors::Theme), &MarkdownColors::Theme.localized_label()),
		],
		|s| s.surface_md_colors,
		|s, v| s.surface_md_colors = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.wrap_code"),
		&stencil_i18n::tr!("prefs.appearance.long_lines_in_code_blocks_and_code"),
		|s| s.surface_wrap,
		|s, v| s.surface_wrap = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.edits"),
		&stencil_i18n::tr!("prefs.appearance.how_native_surfaces_show_diffs_split_puts"),
		&[
			(DiffLayout::Inline, &DiffLayout::Inline.localized_label()),
			(DiffLayout::Split, &DiffLayout::Split.localized_label()),
		],
		|s| s.surface_diffs,
		|s, v| s.surface_diffs = v,
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.tab_width"),
		&stencil_i18n::tr!("prefs.databases.columns_per_tab_stop"),
		|s| i64::from(s.surface_tab_width),
		|s, v| s.surface_tab_width = u8::try_from(v).unwrap_or(TAB_WIDTH),
		Steps::new(i64::from(TAB_WIDTH_RANGE.0), i64::from(TAB_WIDTH_RANGE.1), 1),
	);
}

/// The Cursor section: the caret's shape and blink, its glide, the trails
/// and pulses it draws where it has focus, and where all of it applies:
/// terminals, the chat composer, editors; then the mouse pointer over terminals
/// (not on the phone, a finger's).
fn cursor(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, phone: bool) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.appearance.cursor"));
	let labels = CaretShape::ALL.map(CaretShape::label);
	let auto = stencil_i18n::tr!("core.settings_option_key_label.auto");
	let shapes: [_; CaretShape::ALL.len() + 1] = std::array::from_fn(|i| {
		if i == 0 {
			(None, auto.as_ref())
		} else {
			(Some(CaretShape::ALL[i - 1]), labels[i - 1].as_ref())
		}
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.shape"),
		&stencil_i18n::tr!("prefs.appearance.auto_keeps_each_place_s_own_a"),
		&shapes,
		|s| s.cursor.shape,
		|s, v| s.cursor.shape = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.programs_change_it"),
		&stencil_i18n::tr!("prefs.appearance.shells_and_programs_like_vim_can_switch"),
		|s| s.cursor.programs,
		|s, v| s.cursor.programs = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.blink"),
		&stencil_i18n::tr!("prefs.appearance.the_cursor_blinks_in_terminals_when_the"),
		|s| s.cursor.blink,
		|s, v| s.cursor.blink = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.smooth_blink"),
		&stencil_i18n::tr!("prefs.appearance.the_cursor_fades_out_and_back_in"),
		|s| s.cursor.smooth_blink,
		|s, v| s.cursor.smooth_blink = v,
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.glide"),
		&stencil_i18n::tr!("prefs.appearance.how_long_the_cursor_slides_to_where"),
		|s| i64::from(s.cursor.glide),
		|s, v| s.cursor.glide = u16::try_from(v).unwrap_or(MAX_CURSOR_GLIDE),
		Steps::new(0, i64::from(MAX_CURSOR_GLIDE), 40)
			.unit(stencil_i18n::tr!("prefs.units.ms"))
			.zero(stencil_i18n::tr!("prefs.zero.off")),
	);
	let trails = Trail::ALL.map(|t| (t, t.label()));
	let trails = trails.each_ref().map(|(t, label)| (*t, label.as_ref()));
	let ctl = segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.trail"),
		&stencil_i18n::tr!("prefs.appearance.what_the_cursor_leaves_behind_when_it"),
		&trails,
		|s| s.cursor.trail,
		|s, v| s.cursor.trail = v,
	);
	stack(doc, ctl);
	let pulses = Pulse::ALL.map(|p| (p, p.label()));
	let pulses = pulses.each_ref().map(|(p, label)| (*p, label.as_ref()));
	let ctl = segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.pulse"),
		&stencil_i18n::tr!("prefs.appearance.what_the_cursor_sets_off_when_a"),
		&pulses,
		|s| s.cursor.pulse,
		|s, v| s.cursor.pulse = v,
	);
	stack(doc, ctl);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.in_terminals"),
		&stencil_i18n::tr!("prefs.appearance.terminal_panes_take_this_cursor"),
		|s| s.cursor.terminals,
		|s, v| s.cursor.terminals = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.in_the_chat_composer"),
		&stencil_i18n::tr!("prefs.appearance.omp_s_composer_takes_it_too"),
		|s| s.cursor.composer,
		|s, v| s.cursor.composer = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.in_editors"),
		&stencil_i18n::tr!("prefs.appearance.file_blocks_take_it_while_editing_code"),
		|s| s.cursor.editors,
		|s, v| s.cursor.editors = v,
	);
	if phone {
		return;
	}
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.pointer"),
		&stencil_i18n::tr!("prefs.appearance.the_mouse_pointer_over_terminals_links_a"),
		&[
			(PointerShape::Text, &stencil_i18n::tr!("prefs.appearance.i_beam")),
			(PointerShape::Arrow, &stencil_i18n::tr!("prefs.appearance.arrow")),
		],
		|s| s.pointer_shape,
		|s, v| s.pointer_shape = v,
	);
}

/// The Padding row: the grid's room across, then down.
fn padding(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	let ctl = row(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!("prefs.appearance.padding"),
		&stencil_i18n::tr!("prefs.appearance.room_between_a_terminal_s_text_and"),
	);
	doc.add_class(ctl, "pair");
	let steps = Steps::new(0, i64::from(MAX_PADDING), 2).unit(stencil_i18n::tr!("prefs.units.px"));
	stepper_input(
		doc,
		prefs,
		model,
		ctl,
		&stencil_i18n::tr!("prefs.appearance.horizontal_padding"),
		|s| i64::from(s.padding_x),
		|s, v| s.padding_x = u8::try_from(v).unwrap_or(DEFAULT_PADDING),
		steps.clone(),
	);
	stepper_input(
		doc,
		prefs,
		model,
		ctl,
		&stencil_i18n::tr!("prefs.appearance.vertical_padding"),
		|s| i64::from(s.padding_y),
		|s, v| s.padding_y = u8::try_from(v).unwrap_or(DEFAULT_PADDING),
		steps,
	);
}

/// The Line height row ([`adjust_row`]).
fn line_height(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	adjust_row(
		doc,
		prefs,
		model,
		sec,
		(
			&stencil_i18n::tr!("prefs.appearance.line_height"),
			stencil_i18n::tr!("prefs.appearance.line_height_hint"),
		),
		|typed| stencil_i18n::tr!("prefs.appearance.line_height_invalid", typed = typed),
		|s| typed_adjust(s.adjust_cell_height),
		|s, v| {
			if let Some(adjust) = CellAdjust::parse(&v) {
				s.adjust_cell_height = adjust;
			}
		},
	);
}

/// The Cell width row ([`adjust_row`]).
fn cell_width(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	adjust_row(
		doc,
		prefs,
		model,
		sec,
		(
			&stencil_i18n::tr!("prefs.appearance.cell_width"),
			stencil_i18n::tr!("prefs.appearance.cell_width_hint"),
		),
		|typed| stencil_i18n::tr!("prefs.appearance.cell_width_invalid", typed = typed),
		|s| typed_adjust(s.adjust_cell_width),
		|s, v| {
			if let Some(adjust) = CellAdjust::parse(&v) {
				s.adjust_cell_width = adjust;
			}
		},
	);
}

/// The `program_icons` setting as its field shows it: `key=icon` pairs
/// joined by `, `.
fn icons_typed(icons: &BTreeMap<String, String>) -> String {
	let pairs: Vec<String> = icons
		.iter()
		.map(|(key, icon)| format!("{key}={icon}"))
		.collect();
	pairs.join(", ")
}

/// The `program_icons` setting typed as `key=icon` pairs, split by commas:
/// keys lowercased, pairs without both sides left out (a later pair for a
/// key wins).
fn icons_read(typed: &str) -> BTreeMap<String, String> {
	typed
		.split(',')
		.filter_map(|pair| {
			let (key, icon) = pair.split_once('=')?;
			let (key, icon) = (key.trim(), icon.trim());
			(!key.is_empty() && !icon.is_empty()).then(|| (key.to_lowercase(), icon.to_owned()))
		})
		.collect()
}

/// `adjust` as its field shows it: empty for no change.
fn typed_adjust(adjust: CellAdjust) -> String {
	if adjust == CellAdjust::NONE {
		String::new()
	} else {
		adjust.to_string()
	}
}

/// A cell adjustment row, `label` with `hint`: the syntax as typed
/// (empty: no change) through `get` and `set`, applied whenever it reads;
/// while it does not, its hint says so and what still holds, `unread`.
fn adjust_row(
	doc: &mut Document,
	prefs: kit::Prefs,
	model: &mut TernPrefsModel,
	sec: NodeId,
	(label, hint): (&str, Cow<'static, str>),
	unread: fn(&str) -> String,
	get: Get<Settings, String>,
	set: Set<Settings, String>,
) {
	let ctl = text(doc, prefs, model, sec, label, &hint, "0", get, set);
	let Some(&input) = doc.children(ctl).first() else {
		return;
	};
	doc.on(input, EventKind::Input, move |doc: &mut Document, ev: &mut Event| {
		let typed = doc.input_value(ev.current).trim().to_owned();
		let hint = if CellAdjust::parse(&typed).is_some() {
			Cow::Borrowed(hint.as_ref())
		} else {
			Cow::Owned(unread(&typed))
		};
		set_hint(doc, ev.current, &hint);
	});
}

/// Has the row holding control `field` say `hint`.
pub(super) fn set_hint(doc: &mut Document, field: NodeId, hint: &str) {
	if let Some(h) = doc
		.closest(field, ".pf-row")
		.and_then(|row| find(doc, row, "h"))
	{
		doc.set_text(h, hint);
	}
}

/// The Thicken text row: the switch, then the strength it
/// thickens by.
fn thicken(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	let ctl = switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.appearance.thicken_text"),
		&stencil_i18n::tr!("prefs.appearance.thickens_the_letters_of_terminals_code_and"),
		|s| s.font_thicken,
		|s, v| s.font_thicken = v,
	);
	stepper_input(
		doc,
		prefs,
		model,
		ctl,
		&stencil_i18n::tr!("prefs.appearance.thickening_strength"),
		|s| i64::from(s.font_thicken_strength),
		|s, v| s.font_thicken_strength = u8::try_from(v).unwrap_or(u8::MAX),
		THICKEN,
	);
}

/// The Font row and under it the Bold, Italic and Bold italic font rows
/// ([`font_row`]), then Synthetic italics; on Android then the fonts folder's
/// ([`super::user_fonts`]).
fn font(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	for style in FontStyle::ALL {
		font_row(doc, prefs, model, sec, style);
	}
	switch(
		doc,
		prefs,
		model,
		sec,
		&tr!("prefs.appearance.synthetic_italics"),
		&tr!("prefs.appearance.synthetic_italics_hint"),
		|s| s.font_synthetic_style,
		|s, v| s.font_synthetic_style = v,
	);
	#[cfg(target_os = "android")]
	super::user_fonts::row(doc, prefs, sec);
}

/// The font row of `style`: its families as typed (the face that draws
/// the style while it is empty as the placeholder: the built-in face for
/// Font, Font's face for the others), applied once typing rests; its hint
/// says which face draws the style, that it falls back when none typed is
/// installed, or that the switch beside the field has the style off.
fn font_row(
	doc: &mut Document,
	prefs: kit::Prefs,
	model: &mut TernPrefsModel,
	sec: NodeId,
	style: FontStyle,
) {
	let typed = style.typed(&model.settings).to_owned();
	let face = resolve_face(doc, &model.settings.font_family, style, &typed);
	let hint = font_hint(style, &typed, &face, style.drawn(&model.settings));
	let placeholder = face.fallback.unwrap_or_default();
	let (get, set): (Get<Settings, String>, Set<Settings, String>) = match style {
		FontStyle::Regular => (|s| s.font_family.clone(), |s, v| s.font_family = v),
		FontStyle::Bold => (|s| s.font_family_bold.clone(), |s, v| s.font_family_bold = v),
		FontStyle::Italic => (|s| s.font_family_italic.clone(), |s, v| s.font_family_italic = v),
		FontStyle::BoldItalic => {
			(|s| s.font_family_bold_italic.clone(), |s, v| s.font_family_bold_italic = v)
		},
	};
	let ctl = prefs::font(
		doc,
		prefs,
		model,
		sec,
		&tr!(font_keys(style).0),
		&hint,
		&placeholder,
		GRID_FONTS,
		get,
		set,
	);
	if let Some(&input) = doc.children(ctl).first() {
		doc.on(input, EventKind::Input, move |doc: &mut Document, ev: &mut Event| {
			let typed = doc.input_value(ev.current).to_owned();
			sync_font_hint(doc, prefs, ev.current, style, &typed);
		});
	}
	let (get, set): (Get<Settings, bool>, Set<Settings, bool>) = match style {
		FontStyle::Regular => {
			stepper_input(
				doc,
				prefs,
				model,
				ctl,
				&stencil_i18n::tr!("prefs.appearance.font_size"),
				|s| i64::from(s.font_size),
				|s, v| s.set_font_size(size(v)),
				SIZES,
			);
			return;
		},
		FontStyle::Bold => (|s| s.font_style_bold, |s, v| s.font_style_bold = v),
		FontStyle::Italic => (|s| s.font_style_italic, |s, v| s.font_style_italic = v),
		FontStyle::BoldItalic => (|s| s.font_style_bold_italic, |s, v| s.font_style_bold_italic = v),
	};
	let drawn = switch_input(doc, prefs, model, ctl, &tr!(font_keys(style).1), get, set);
	doc.on(drawn, EventKind::Click, move |doc: &mut Document, ev: &mut Event| {
		let typed = super::with_model(doc, prefs, |m| style.typed(&m.settings).to_owned());
		sync_font_hint(doc, prefs, ev.current, style, &typed);
	});
}

/// A size stepper's value as px (within [`SIZES`]).
fn size(v: i64) -> u16 {
	u16::try_from(v).unwrap_or(FONT_RANGE.1)
}

/// What `typed`, `style`'s families, resolve to: for Font against the
/// built-in faces, for the others against the face Font draws in.
fn resolve_face(doc: &mut Document, regular_family: &str, style: FontStyle, typed: &str) -> Face {
	let fonts = &mut doc.fonts;
	if style == FontStyle::Regular {
		return Face::resolve(fonts, typed);
	}
	Face::styled(fonts, style, typed, regular_family)
}

/// Brings the hint of the font row holding `control` up to date with
/// `typed`, its families as they are typed, and its switch.
fn sync_font_hint(
	doc: &mut Document,
	prefs: kit::Prefs,
	control: NodeId,
	style: FontStyle,
	typed: &str,
) {
	let (regular_family, drawn) =
		super::with_model(doc, prefs, |m| (m.settings.font_family.clone(), style.drawn(&m.settings)));
	let face = resolve_face(doc, &regular_family, style, typed);
	if let Some(hint) = doc
		.closest(control, ".pf-row")
		.and_then(|row| find(doc, row, "h"))
	{
		doc.set_text(hint, &font_hint(style, typed, &face, drawn));
	}
}

/// A font row's label and what its style's text is called, at a
/// sentence's start and within one.
const fn font_keys(style: FontStyle) -> (&'static str, &'static str, &'static str) {
	match style {
		FontStyle::Regular => {
			("prefs.appearance.font", "prefs.appearance.grid_subject", "prefs.appearance.grid_inline")
		},
		FontStyle::Bold => (
			"prefs.appearance.bold_font",
			"prefs.appearance.bold_subject",
			"prefs.appearance.bold_inline",
		),
		FontStyle::Italic => (
			"prefs.appearance.italic_font",
			"prefs.appearance.italic_subject",
			"prefs.appearance.italic_inline",
		),
		FontStyle::BoldItalic => (
			"prefs.appearance.bold_italic_font",
			"prefs.appearance.bold_italic_subject",
			"prefs.appearance.bold_italic_inline",
		),
	}
}

/// `style`'s font row's hint for `typed`, resolved to `face`, or that the
/// style is off (not `drawn`); Font's also says what the size beside it sets.
fn font_hint(style: FontStyle, typed: &str, face: &Face, drawn: bool) -> String {
	if !drawn {
		return tr!("prefs.appearance.font_style_off").into_owned();
	}
	let fallback = face
		.fallback
		.as_deref()
		.map_or_else(|| tr!("prefs.appearance.system_font"), Cow::Borrowed);
	let (_, subject, within) = font_keys(style);
	let family = match &face.chosen {
		Some(chosen) => {
			tr!("prefs.appearance.font_resolved", subject = tr!(subject), chosen = chosen)
		},
		None if typed.trim().trim_matches(',').trim().is_empty() => {
			if style == FontStyle::Regular {
				tr!("prefs.appearance.font_grid_default", fallback = fallback)
			} else {
				tr!("prefs.appearance.font_style_default", subject = tr!(subject), fallback = fallback,)
			}
		},
		None => {
			let guidance = if cfg!(target_os = "ios") {
				tr!("prefs.appearance.install_fonts_ios")
			} else if cfg!(target_os = "android") {
				tr!("prefs.appearance.install_fonts_android")
			} else {
				Cow::Borrowed("")
			};
			if typed.contains(',') {
				tr!(
					"prefs.appearance.fonts_missing",
					subject = tr!(within),
					fallback = fallback,
					guidance = guidance,
				)
			} else {
				tr!(
					"prefs.appearance.font_missing",
					name = typed.trim(),
					subject = tr!(within),
					fallback = fallback,
					guidance = guidance,
				)
			}
		},
	};
	if style != FontStyle::Regular {
		return family;
	}
	tr!(
		"prefs.appearance.grid_font_size_hint",
		family = family,
		up = keymap::command_label(Command::FontUp, "cmd+="),
		down = keymap::command_label(Command::FontDown, "cmd+-"),
	)
}

/// The Themes row ([`slot_switch`]) over the tile grid: the looks of the
/// appearance it shows, each its background, text and hues, the kept one
/// checked.
fn gallery(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	slot_switch(doc, prefs, model, sec);
	let grid = doc.create(Tag::Div);
	doc.append(sec, grid);
	ui!(patch doc, grid =>
		<div class="tn-pg" role="radiogroup" aria-label={stencil_i18n::tr!("prefs.appearance.themes")}
			on:pointerleave={move |doc: &mut Document, _| preview_pointer(doc, prefs, None)}
			on:pointerdown={move |doc: &mut Document, ev: &mut Event| {
				// A finger's press may start a pan through the tiles:
				// focusing its tile would preview it on the whole window
				// and scroll it into view under the finger. The tap
				// (`Click`) keeps the theme.
				if doc.direct(ev.pointer) {
					ev.keep_focus();
				} else {
					hold_down(doc, prefs, ev);
				}
			}}
			on:pointerup={move |doc: &mut Document, ev: &mut Event| hold_up(doc, prefs, ev)}
			on:pointercancel={move |doc: &mut Document, ev: &mut Event| hold_up(doc, prefs, ev)}
			on:focusout={move |doc: &mut Document, ev: &mut Event| {
				// Tabbing out of the gallery ends an arrowed preview.
				let grid = ev.current;
				let inside = doc.focused().is_some_and(|f| doc.ancestors(f).any(|a| a == grid));
				if !inside {
					preview_doc(doc, prefs, None);
				}
			}}
			on:keydown={move |doc: &mut Document, ev: &mut Event| gallery_key(doc, prefs, ev)}/>
	);
	let (looks, kept) = slot_looks(model);
	fill_gallery(doc, prefs, grid, looks, kept, model.preview);
	let hint = doc.create(Tag::P);
	doc.append(sec, hint);
	ui!(patch doc, hint =>
		<p class="tn-pf-hint">{stencil_i18n::tr!("prefs.appearance.hover_a_theme_to_try_it_on")}</p>
	);
}

/// A look a gallery tile shows: its catalog index, title and colors.
type Tile = (usize, String, crate::themes::Variant);

/// The looks of the appearance the gallery shows
/// ([`TernPrefsModel::slot`]) in catalog order, and the index of the one
/// kept for it.
fn slot_looks(model: &TernPrefsModel) -> (Vec<Tile>, usize) {
	let slot = model.slot();
	let looks = model
		.themes
		.iter()
		.enumerate()
		.filter(|(_, t)| t.dark == slot)
		.map(|(i, t)| (i, t.title.clone(), t.variant))
		.collect();
	(looks, model.saved_theme(slot))
}

/// Fills the gallery's `grid` with a tile per look, `kept`'s checked and
/// `previewing`'s marked; its one Tab stop is the kept look's tile.
fn fill_gallery(
	doc: &mut Document,
	prefs: kit::Prefs,
	grid: NodeId,
	looks: Vec<Tile>,
	kept: usize,
	previewing: Option<usize>,
) {
	for (i, title, variant) in looks {
		let on = i == kept;
		let mut sw = NodeId::default();
		let mut fg = NodeId::default();
		let mut dots = NodeId::default();
		let tile = doc.create(Tag::Button);
		doc.append(grid, tile);
		ui!(patch doc, tile =>
			<button class="tn-pg-t" class:on={on} class:sel={previewing == Some(i)} role="radio"
				aria-checked={on.to_string()} aria-label={title.clone()} title={title.clone()} data-i={i.to_string()}
				on:pointerenter={move |doc: &mut Document, _| preview_pointer(doc, prefs, Some(i))}
				on:focus={move |doc: &mut Document, _| preview_doc(doc, prefs, Some(i))}
				on:click={move |doc: &mut Document, _| {
					// A held press peeked: its release keeps nothing.
					let held = super::with_model(doc, prefs, |m| std::mem::take(&mut m.peek.held));
					if !held {
						commit(doc, prefs, i);
					}
				}}>
				<span ref={&mut sw} class="tn-pg-sw" aria-hidden="true">
					<span ref={&mut fg} class="tn-pg-fg">{stencil_i18n::tr!("prefs.appearance.aa")}</span>
					<span ref={&mut dots} class="tn-pg-dots"/>
				</span>
				<span class="tn-pg-n"><span class="nm">{title}</span><i:check/></span>
			</button>
		);
		doc.set_style(
			sw,
			InlineStyle::new().with(P::BackgroundColor, Rgba::from(variant.background)),
		);
		doc.set_style(fg, InlineStyle::new().with(P::Color, Rgba::from(variant.foreground)));
		for color in variant.swatch() {
			let dot = doc.create(Tag::I);
			doc.append(dots, dot);
			doc.set_style(dot, InlineStyle::new().with(P::BackgroundColor, Rgba::from(color)));
		}
	}
	// One Tab stop: the kept look's tile.
	focus::rove(doc, grid);
}

/// The Themes row over the gallery and the phone's list: its hint names
/// the look kept for each appearance ([`kept_themes`]), its segment which
/// appearance's looks show under it to try on and keep ([`show_slot`]):
/// ☾ and ☀ alone, on the phone each with its word and count of looks.
fn slot_switch(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	let label = tr!("prefs.appearance.themes");
	let ctl = row(doc, prefs, sec, &label, &kept_themes(model));
	if let Some(row) = doc.parent(ctl) {
		doc.add_class(row, "tn-pg-slot");
	}
	let phone = model.phone;
	if phone {
		stack(doc, ctl);
	}
	let slot = model.slot();
	let seg = doc.create(Tag::Div);
	doc.append(ctl, seg);
	ui!(patch doc, seg =>
		<div class="pf-seg" class:ph-ap-seg={phone} role="radiogroup" aria-label={label.clone()}/>
	);
	for dark in [true, false] {
		let on = dark == slot;
		let btn = doc.create(Tag::Button);
		doc.append(seg, btn);
		ui!(patch doc, btn =>
			<button class:on={on} class:ico-seg={!phone} role="radio" aria-checked={on.to_string()}
				on:click={move |doc: &mut Document, ev: &mut Event| show_slot(doc, prefs, dark, ev.current)}>
				if dark { <i:moon/> } else { <i:sun/> }
			</button>
		);
		if phone {
			// The word and the count read as the option's name.
			let pref = if dark {
				ThemePref::Dark
			} else {
				ThemePref::Light
			};
			let word = pref.localized_label();
			let looks = model.themes.iter().filter(|t| t.dark == dark).count();
			let w = doc.create(Tag::Span);
			doc.append_text(w, &word);
			doc.append(btn, w);
			let k = doc.create(Tag::Span);
			doc.add_class(k, "k");
			doc.append_text(k, &looks.to_string());
			doc.append(btn, k);
		} else {
			let name = if dark {
				tr!("prefs.appearance.dark_theme")
			} else {
				tr!("prefs.appearance.light_theme")
			};
			doc.set_attr(btn, "aria-label", name.to_string());
			doc.set_attr(btn, "title", name.into_owned());
		}
	}
	stencil_kit::slide_thumb(doc, seg);
	focus::roving(doc, seg, Axis::Row);
}

/// The Themes row's hint: the title of the look kept for each appearance.
fn kept_themes(model: &TernPrefsModel) -> String {
	let title = |dark: bool| {
		model
			.themes
			.get(model.saved_theme(dark))
			.map_or_default(|t| t.title.clone())
	};
	tr!("prefs.appearance.kept_themes", dark = title(true), light = title(false))
}

/// Writes `hint` ([`kept_themes`]) into the Themes row once a look was kept
/// in place.
fn retell_kept(doc: &mut Document, prefs: kit::Prefs, hint: &str) {
	let page = prefs.doc(doc);
	if let Some(h) = find(doc, page, "tn-pg-slot").and_then(|row| find(doc, row, "h")) {
		doc.set_text(h, hint);
	}
}

/// The Themes switch chose appearance `dark` (its option `button`): the
/// segment's plate slides there, a look tried on goes, and the gallery's
/// tiles or the phone's rows turn into that appearance's looks in place.
fn show_slot(doc: &mut Document, prefs: kit::Prefs, dark: bool, button: NodeId) {
	let changed = super::with_model(doc, prefs, |m| {
		let changed = m.slot() != dark;
		m.theme_slot = Some(dark);
		changed
	});
	if !changed {
		return;
	}
	if let Some(seg) = doc.parent(button) {
		for b in doc.children(seg).to_vec() {
			if doc.has_class(b, "mthumb") {
				continue;
			}
			doc.toggle_class(b, "on", b == button);
			doc.set_attr(b, "aria-checked", (b == button).to_string());
		}
		stencil_kit::slide_thumb(doc, seg);
	}
	show(doc, prefs, None, true);
	let page = prefs.doc(doc);
	if let Some(grid) = find(doc, page, "tn-pg") {
		let (looks, kept) = super::with_model(doc, prefs, |m| slot_looks(m));
		for tile in doc.children(grid).to_vec() {
			doc.remove(tile);
		}
		doc.set_scroll(grid, 0.0, 0.0);
		fill_gallery(doc, prefs, grid, looks, kept, None);
	}
	if let Some(list) = find(doc, page, "ph-ap-list") {
		let (rows, kept) = super::with_model(doc, prefs, |m| list_rows(m));
		for row in doc.children(list).to_vec() {
			doc.remove(row);
		}
		fill_list(doc, prefs, list, rows, kept);
	}
	crate::view::defer(doc, |app| touch::haptic(app, Haptic::Selection));
}

/// Where omp's theme choice comes from, `from` (the omp profile read) after
/// it; the Themes row's hint names the themes themselves.
fn omp_source(model: &TernPrefsModel, from: &str) -> String {
	let key = if model.omp_has_themes {
		"prefs.appearance.omp_config_themes"
	} else {
		"prefs.appearance.omp_default_themes"
	};
	tr!(key, from = from)
}

/// Where the themes come from: following omp's choice (what a running omp
/// shows, else its `config.yml`, else its defaults) from the omp profile
/// Tern reads, or Tern's own with a way back to omp's.
fn follow(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	let from = model
		.theme_source
		.as_ref()
		.map_or_default(|(dir, profile)| {
			if let Some(name) = profile {
				tr!("prefs.appearance.from_omp_profile", name = name, dir = dir)
			} else {
				tr!("prefs.appearance.from_omp_default_profile", dir = dir)
			}
		});
	let s = &model.settings;
	if s.theme_dark.is_none() && s.theme_light.is_none() {
		let detail = omp_source(model, &from);
		actions(doc, prefs, sec, &stencil_i18n::tr!("prefs.appearance.following_omp"), &detail);
		return;
	}
	let detail = tr!("prefs.appearance.use_omp_themes", from = from);
	let ctl = actions(doc, prefs, sec, &stencil_i18n::tr!("prefs.appearance.follow_omp"), &detail);
	let btn = doc.create(Tag::Button);
	doc.append(ctl, btn);
	ui!(patch doc, btn =>
		<button class="btn sm" on:click={|doc: &mut Document, _| {
			crate::view::defer(doc, |app| {
				app.session.follow_omp_themes();
				app.render();
			});
		}}><i:undo/>{stencil_i18n::tr!("prefs.appearance.follow_omp")}</button>
	);
}

/// The Theme section's running Import theme.
#[cfg(desktop)]
#[derive(Default)]
pub struct ThemeImport {
	/// The running import's outcome, once it ends.
	running: Option<flume::Receiver<Result<crate::themes::import::Imported, String>>>,
}

#[cfg(desktop)]
impl ThemeImport {
	/// Whether an import is in flight.
	pub(super) const fn busy(&self) -> bool {
		self.running.is_some()
	}
}

/// The Import theme row: a terminalcolors.com theme page, or a Ghostty or
/// Alacritty scheme's URL or file, and its button ([`import`]).
#[cfg(desktop)]
fn import_row(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	let ctl = actions(
		doc,
		prefs,
		sec,
		&tr!("prefs.appearance.import_theme"),
		&tr!("prefs.appearance.import_theme_detail"),
	);
	let mut input = NodeId::default();
	let mut go = NodeId::default();
	let wrap = doc.create(Tag::Div);
	doc.append(ctl, wrap);
	ui!(patch doc, wrap =>
		<div class="pf-btns">
			<input ref={&mut input} class="pf-in tn-pf-in" placeholder={tr!("prefs.appearance.import_theme_placeholder")}
				autocomplete="off" spellcheck="false" aria-label={tr!("prefs.appearance.import_theme")}
				on:input={move |doc: &mut Document, ev: &mut Event| {
					let value = doc.input_value(ev.current).to_owned();
					super::with_model(doc, prefs, |m| m.theme_import_source = value);
				}}/>
			<button ref={&mut go} class="btn sm" on:click={|doc: &mut Document, _| crate::view::defer(doc, import)}><i:download/>{tr!("prefs.appearance.import")}</button>
		</div>
	);
	doc.set_input_value(input, &model.theme_import_source);
	if model.theme_import_busy {
		doc.set_attr(go, "disabled", "true");
	}
}

/// Imports the typed source on a thread (it may fetch); [`poll`] keeps the
/// theme it wrote.
#[cfg(desktop)]
fn import(app: &mut Tern) {
	let source = app
		.prefs
		.model
		.borrow()
		.theme_import_source
		.trim()
		.to_owned();
	if source.is_empty() || app.prefs.theme_import.busy() {
		return;
	}
	let (tx, rx) = flume::bounded(1);
	let wake = app.service_wake(crate::view::services::Capability::Prefs);
	let spawned = stencil_thread::Builder::new("tern-theme-import", stencil_thread::Qos::User)
		.spawn(move || {
			let result = crate::themes::import::import(&source, None).map_err(|e| e.to_string());
			let _ = tx.send(result);
			wake.wake();
		});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot start the theme import");
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Error,
			&tr!("prefs.appearance.cannot_import_the_theme"),
			&error.to_string(),
		);
		return;
	}
	app.prefs.theme_import.running = Some(rx);
	super::refresh(app);
	app.render();
}

/// Keeps a finished import's look for its appearance (the catalog read
/// again so it lists the new file at once; the gallery turns to that
/// appearance) and says so, or why it failed.
#[cfg(desktop)]
pub fn poll(app: &mut Tern) {
	let Some(rx) = &app.prefs.theme_import.running else {
		return;
	};
	let result = match rx.try_recv() {
		Ok(result) => result,
		Err(flume::TryRecvError::Empty) => return,
		Err(_) => Err(tr!("prefs.appearance.the_import_stopped").into_owned()),
	};
	app.prefs.theme_import.running = None;
	match result {
		Ok(theme) => {
			app.prefs.model.borrow_mut().theme_import_source.clear();
			app.session.themes.reload();
			let kept = app
				.session
				.themes
				.iter()
				.enumerate()
				.find(|(_, t)| t.path.as_deref() == Some(theme.path.as_path()))
				.map(|(index, t)| (index, t.dark, t.title.clone()));
			let title = match kept {
				Some((index, dark, title)) => {
					app.session.set_theme(index);
					app.prefs.model.borrow_mut().theme_slot = Some(dark);
					title
				},
				None => theme.name,
			};
			stencil_kit::toast(
				&mut app.ui,
				&tr!("prefs.appearance.imported_name", name = &title),
				&theme.path.display().to_string(),
			);
		},
		Err(error) => stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Error,
			&tr!("prefs.appearance.cannot_import_the_theme"),
			&error,
		),
	}
	super::refresh(app);
	app.render();
}

/// A mouse press on a tile: resting [`super::HOLD_MS`], it peeks at the
/// tile's theme ([`super::peek`]) until [`hold_up`].
fn hold_down(doc: &mut Document, prefs: kit::Prefs, ev: &Event) {
	let seq = super::with_model(doc, prefs, |m| {
		m.peek.seq += 1;
		m.peek.held = false;
		m.peek.seq
	});
	if ev.button != PointerButton::Primary {
		return;
	}
	let tile = std::iter::once(ev.target)
		.chain(doc.ancestors(ev.target))
		.find(|&n| doc.has_class(n, "tn-pg-t"));
	let Some(tile) = tile else {
		return;
	};
	#[derive(Clone, Copy)]
	struct HoldPeekAction(NodeId, u64);
	struct HoldPeekWired;
	if doc.state::<HoldPeekWired>(tile).is_none() {
		doc.set_state(tile, HoldPeekWired);
		doc.on_action(tile, move |doc: &mut Document, act: &HoldPeekAction| {
			let active = super::with_model(doc, prefs, |m| {
				if m.peek.seq != act.1 {
					return false;
				}
				m.peek.held = true;
				true
			});
			if !active {
				return true;
			}
			// The release reaches the gallery wherever the pointer went.
			doc.set_pointer_capture(act.0);
			if let Some(index) = index_of(doc, act.0) {
				show(doc, prefs, Some(index), false);
			}
			super::peek(doc, prefs, true);
			true
		});
	}
	doc.after_for(tile, super::HOLD_MS, move |doc| {
		doc.emit(tile, HoldPeekAction(tile, seq));
	});
}

/// The press on a tile ended: a pending hold is dropped, a peek ends (the
/// preview with it once the pointer is off the gallery).
fn hold_up(doc: &mut Document, prefs: kit::Prefs, ev: &mut Event) {
	let held = super::with_model(doc, prefs, |m| {
		m.peek.seq += 1;
		m.peek.held
	});
	if !held {
		return;
	}
	super::peek(doc, prefs, false);
	let r = doc.rect(ev.current).raw();
	let inside = r.contains(Vec2::new(ev.x, ev.y));
	if !inside {
		preview_pointer(doc, prefs, None);
	}
}

/// Shows theme `index` on the whole window (`None`: the saved one again)
/// and marks its tile, the chrome cross-fading to its colors.
pub fn preview(app: &mut Tern, index: Option<usize>) {
	let prefs = app.prefs.kit;
	preview_doc(&mut app.ui, prefs, index);
	app.drain_deferred();
}

/// Shows theme `index` on the whole window from `&mut Document`.
fn preview_doc(doc: &mut Document, prefs: kit::Prefs, index: Option<usize>) {
	show(doc, prefs, index, true);
}

/// [`preview_doc`], fading with `fade`. Only the window's theme changes
/// ([`Tern::show_theme`]): the views render again only when the theme
/// turns the appearance.
fn show(doc: &mut Document, prefs: kit::Prefs, index: Option<usize>, fade: bool) {
	let changed = super::with_model(doc, prefs, |m| {
		if m.preview == index {
			return false;
		}
		m.preview = index;
		true
	});
	if !changed {
		return;
	}
	for (tile, i) in tiles(doc, prefs) {
		let sel = Some(i) == index;
		doc.toggle_class(tile, "sel", sel);
		// A tile out of view scrolls to the gallery's top edge, so the rows
		// shown are whole ones; aligned at the bottom, a sliver of the row
		// above stayed at the top edge.
		if sel {
			let (r, grid) = (doc.rect(tile).raw(), doc.parent(tile).map(|g| doc.rect(g).raw()));
			let shown = grid.is_some_and(|g| r.y >= g.y && r.y + r.h <= g.y + g.h);
			if !shown {
				doc.scroll_into_view(tile, ScrollBlock::Start);
			}
		}
	}
	super::sync_look(doc, prefs);
	// show_theme already presents the views if the appearance changed.
	crate::view::defer_tracked(doc, move |app| app.show_theme(fade));
}

/// The gallery's tiles with their catalog indices.
fn tiles(doc: &Document, prefs: kit::Prefs) -> Vec<(NodeId, usize)> {
	let Some(grid) = find(doc, prefs.doc(doc), "tn-pg") else {
		return Vec::new();
	};
	doc.children(grid)
		.iter()
		.filter_map(|&tile| Some((tile, index_of(doc, tile)?)))
		.collect()
}

/// Tile `tile`'s catalog index.
fn index_of(doc: &Document, tile: NodeId) -> Option<usize> {
	doc.attr(tile, "data-i")?.text()?.parse().ok()
}

/// The pointer's preview, shown at once (a sweep over the tiles fades
/// nothing). Leaving the gallery restores the saved theme unless the
/// current preview is the focused tile's own (arrowing keeps it).
fn preview_pointer(doc: &mut Document, prefs: kit::Prefs, index: Option<usize>) {
	// A peek keeps its theme while the pointer strays off the gallery.
	let (peeking, current) =
		super::with_model(doc, prefs, |m| (m.peek.held && m.peek.on, m.preview));
	if index.is_none() && peeking {
		return;
	}
	if index.is_none() {
		let focused = doc
			.focused()
			.filter(|&n| doc.has_class(n, "tn-pg-t"))
			.and_then(|n| index_of(doc, n));
		if focused.is_some() && focused == current {
			return;
		}
	}
	show(doc, prefs, index, false);
}

/// Keeps theme `index` and ends the preview; the tiles update in place, so
/// the gallery keeps its scroll and focus.
fn commit(doc: &mut Document, prefs: kit::Prefs, index: usize) {
	let Some(hint) = super::with_model(doc, prefs, |m| {
		m.themes.get(index)?;
		m.preview = None;
		m.set_theme_local(index);
		Some(kept_themes(m))
	}) else {
		return;
	};
	for (tile, i) in tiles(doc, prefs) {
		doc.toggle_class(tile, "on", i == index);
		doc.toggle_class(tile, "sel", false);
		doc.set_attr(tile, "aria-checked", (i == index).to_string());
	}
	retell_kept(doc, prefs, &hint);
	crate::view::defer(doc, move |app| {
		app.session.set_theme(index);
		app.render();
	});
}

/// Arrows move between tiles (previewing each; the tile focus is on is the
/// gallery's Tab stop), ⏎ keeps the focused one. ↑ on the first row and ↓
/// on the last go on to the page's rows around the gallery.
fn gallery_key(doc: &mut Document, prefs: kit::Prefs, ev: &mut Event) {
	if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
		return;
	}
	let Some(tile) = doc.focused().filter(|&n| doc.has_class(n, "tn-pg-t")) else {
		return;
	};
	let Some(grid) = doc.parent(tile) else {
		return;
	};
	let tiles = doc.children(grid).to_vec();
	let Some(at) = tiles.iter().position(|&t| t == tile) else {
		return;
	};
	let to = match ev.key {
		Some(Key::Left) => at.checked_sub(1),
		Some(Key::Right) => Some(at + 1),
		Some(Key::Up) => at.checked_sub(columns(doc, &tiles)),
		Some(Key::Down) => Some(at + columns(doc, &tiles)),
		Some(Key::Home) => Some(0),
		Some(Key::End) => tiles.len().checked_sub(1),
		Some(Key::Enter) => {
			ev.prevent();
			ev.stop();
			if let Some(index) = index_of(doc, tile) {
				commit(doc, prefs, index);
			}
			return;
		},
		_ => return,
	};
	let next = to.and_then(|i| tiles.get(i)).copied();
	if next.is_none() && matches!(ev.key, Some(Key::Up | Key::Down)) {
		return;
	}
	ev.prevent();
	ev.stop();
	if let Some(next) = next {
		focus::rove_to(doc, grid, next);
		focus::focus(doc, next);
	}
}

/// The first descendant of `root` with `class`.
pub(super) fn find(doc: &Document, root: NodeId, class: &str) -> Option<NodeId> {
	doc.children(root).iter().find_map(|&n| {
		if doc.has_class(n, class) {
			Some(n)
		} else {
			find(doc, n, class)
		}
	})
}

/// How many kept themes the phone's list marks Recent and lists first.
const RECENT: usize = 3;

/// The window's scale while a long press peeks at a theme on it.
const PEEK_SCALE: f32 = 0.72;

/// Room between the peeked window and its menu (px).
const PEEK_GAP: f32 = 12.0;

/// The peek menu's height (two rows and the menu's padding, px): the window
/// and the menu center together on the screen.
const PEEK_MENU: f32 = 104.0;

/// What the phone's Appearance page keeps for the session (`Prefs::look`;
/// Settings keeps no list of themes used).
#[derive(Default)]
pub struct Look {
	/// The themes (ids) kept lately, newest first (at most [`RECENT`]): the
	/// list marks their looks Recent and lists them first.
	recent: Vec<String>,
	/// The theme (catalog index) a long press peeks at while its menu shows.
	peek:   Option<usize>,
}

/// The phone page's automation state: the Recent themes and the one peeked
/// at.
pub(super) fn state(app: &Tern) -> Value {
	let model = app.prefs.model.borrow();
	let look = &model.look;
	json!({
		"recent": look.recent,
		"peek": look.peek.and_then(|i| model.themes.get(i)).map(|t| t.id.clone()),
	})
}

/// The phone's head of the page: the specimen pinned on top, the System /
/// Light / Dark segment, then the Themes switch and the looks of the
/// appearance it shows; returns the section the text rows go on in.
fn phone_head(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) -> NodeId {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.appearance.appearance"));
	let ctl = appearance(doc, prefs, model, sec);
	segment_icons(doc, ctl);
	// Search lists rows: no specimen among them.
	if prefs.query(doc).is_empty() {
		specimen(doc, model, sec);
	}
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.appearance.theme"));
	theme_list(doc, prefs, model, sec);
	#[cfg(native)]
	if model.app_icon_supported {
		app_icon_section(doc, prefs, model);
	}
	section(doc, prefs, &stencil_i18n::tr!("prefs.appearance.text"))
}

/// Leads the Appearance segment's choices (System, Light, Dark, in that
/// order) with their icons.
fn segment_icons(doc: &mut Document, ctl: NodeId) {
	let Some(seg) = find(doc, ctl, "pf-seg") else {
		return;
	};
	doc.add_class(seg, "ph-ap-seg");
	let buttons: Vec<NodeId> = doc
		.children(seg)
		.iter()
		.copied()
		.filter(|&child| !doc.has_class(child, "mthumb"))
		.collect();
	for (i, button) in buttons.into_iter().enumerate() {
		let glyph = match i {
			0 => Icon::Monitor,
			1 => Icon::Sun,
			_ => Icon::Moon,
		};
		let icon = stencil_kit::decorative_icon(doc, glyph, button);
		let first = doc.children(button).first().copied();
		doc.insert_before(button, icon, first);
	}
}

/// The specimen pinned over the page as it scrolls: a slice of the app in
/// the theme shown (the root's colors): a prompt and `git log` in the
/// theme's ANSI colors, an omp reply with a code chip and the composer; the
/// kept theme's name under it. Placed before the Appearance section `sec`.
fn specimen(doc: &mut Document, model: &TernPrefsModel, sec: NodeId) {
	let Some(section) = doc.parent(sec) else {
		return;
	};
	let Some(into) = doc.parent(section) else {
		return;
	};
	let name = kept_name(model);
	let pv = doc.create(Tag::Div);
	doc.append(into, pv);
	ui!(patch doc, pv =>
		<div class="ph-ap-pv">
			<div class="ph-ap-card" aria-hidden="true">
				<div class="ph-ap-bar">
					<span class="ph-ap-mark"><i:terminal/></span>
					<b>"stencil"</b>
					<i:search/>
				</div>
				<div class="ph-ap-term">
					<div class="ph-ap-pr"><span class="dir">"~/work/stencil"</span><span class="br">{stencil_i18n::tr!("prefs.appearance.main_1")}</span></div>
					<div class="ph-ap-ln"><span class="go">"› "</span>{stencil_i18n::tr!("prefs.appearance.git_log_oneline_3")}</div>
					<div class="ph-ap-ln"><span class="sha">"a3b457c13"</span>{stencil_i18n::tr!("prefs.appearance.refactor_restructured_core_ui")}</div>
					<div class="ph-ap-ln"><span class="sha">"10c160319"</span>{stencil_i18n::tr!("prefs.appearance.feat_added_touch_based_access")}</div>
					<div class="ph-ap-ln"><span class="sha">"83d219fd2"</span>{stencil_i18n::tr!("prefs.appearance.feat_unified_interface_components")}</div>
				</div>
				<div class="ph-ap-omp">
					"Shipped. The fix is in "<code>"composer.rs"</code>", "<span class="ok">"+12"</span>" "<span class="bad">"−3"</span>"."
				</div>
				<div class="ph-ap-cmp">
					<span class="ph">{stencil_i18n::tr!("prefs.appearance.ask_omp")}</span>
					<span class="chip">"opus"</span>
					<span class="chip">"high"</span>
					<span class="send"/>
				</div>
			</div>
			<div class="ph-ap-cap"><span>{stencil_i18n::tr!("prefs.appearance.preview")}</span><span class="ph-ap-name">{name}</span></div>
		</div>
	);
	doc.insert_before(into, pv, Some(section));
}

/// The title of the look kept for the appearance the window wants (the one
/// the specimen wears).
fn kept_name(model: &TernPrefsModel) -> String {
	model
		.themes
		.get(model.saved_theme(model.dark_slot))
		.map_or_default(|t| t.title.clone())
}

/// Whether Tern keeps a theme of its own for appearance `dark` (else it
/// follows omp's choice).
const fn pinned(s: &Settings, dark: bool) -> bool {
	if dark {
		s.theme_dark.is_some()
	} else {
		s.theme_light.is_some()
	}
}

/// The Theme section on the phone: the Themes switch ([`slot_switch`]),
/// then the looks of the appearance it shows as full-width rows
/// ([`fill_list`]). The section's title counts the user's own themes.
fn theme_list(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	let mut yours: Vec<&str> = model
		.themes
		.iter()
		.filter(|t| t.has_path)
		.map(|t| t.id.as_str())
		.collect();
	yours.sort_unstable();
	yours.dedup();
	if !yours.is_empty() {
		if let Some(head) = doc
			.parent(sec)
			.and_then(|s| doc.children(s).first().copied())
		{
			doc.add_class(head, "ph-ap-head");
			let cnt = doc.create(Tag::Span);
			doc.append(head, cnt);
			ui!(patch doc, cnt => <span class="ph-ap-cnt">{format!("yours {}", yours.len())}</span>);
		}
	}
	slot_switch(doc, prefs, model, sec);
	let list = doc.create(Tag::Div);
	doc.append(sec, list);
	ui!(patch doc, list => <div class="ph-ap-list" role="radiogroup" aria-label={stencil_i18n::tr!("prefs.appearance.themes")}/>);
	let (rows, kept) = list_rows(model);
	fill_list(doc, prefs, list, rows, kept);
}

/// A row of the phone's theme list: the look it keeps (`None`: Following
/// omp), its title, the line under it and its colors.
type ListRow = (Option<usize>, String, Option<String>, crate::themes::Variant);

/// The phone list's rows for the appearance shown
/// ([`TernPrefsModel::slot`]): Following omp, then the Recent looks, then
/// the rest; and the checked row's look (`None`: Following omp).
fn list_rows(model: &TernPrefsModel) -> (Vec<ListRow>, Option<usize>) {
	let dark = model.slot();
	let themes = &model.themes;
	let kept = pinned(&model.settings, dark).then(|| model.saved_theme(dark));
	let rows = listed(themes.iter().map(|t| (t.id.as_str(), t.dark)), dark, &model.look.recent);
	// omp's choice for this appearance: what Following omp shows (the
	// Themes row's hint names both).
	let follow = omp_source(model, "");
	let entries = std::iter::once(themes.get(model.omp_theme(dark)).map(|t| {
		(
			None,
			stencil_i18n::tr!("prefs.appearance.following_omp").into_owned(),
			Some(follow),
			t.variant,
		)
	}))
	.flatten()
	.chain(rows.into_iter().filter_map(|(i, recent)| {
		let t = themes.get(i)?;
		Some((
			Some(i),
			t.title.clone(),
			recent.then(|| stencil_i18n::tr!("prefs.appearance.recent").into_owned()),
			t.variant,
		))
	}))
	.collect();
	(entries, kept)
}

/// Fills the phone's theme `list` with `rows`, `kept`'s checked. A tap
/// keeps one; a long press peeks at it on the whole window ([`peek`]).
fn fill_list(
	doc: &mut Document,
	prefs: kit::Prefs,
	list: NodeId,
	rows: Vec<ListRow>,
	kept: Option<usize>,
) {
	for (index, name, sub, variant) in rows {
		let on = index == kept;
		let mut sw = NodeId::default();
		let mut fg = NodeId::default();
		let mut dots = NodeId::default();
		let mut tx = NodeId::default();
		let row = doc.create(Tag::Button);
		doc.append(list, row);
		ui!(patch doc, row =>
			<button class="ph-ap-r tp-press" class:on={on} role="radio" aria-checked={on.to_string()}
				aria-label={name.clone()}
				on:click={move |doc: &mut Document, _| keep(doc, prefs, index, Haptic::Selection)}>
				<span ref={&mut sw} class="ph-ap-sw" aria-hidden="true">
					<span ref={&mut fg} class="ph-ap-fg">{stencil_i18n::tr!("prefs.appearance.aa")}</span>
					<span ref={&mut dots} class="ph-ap-dots"/>
				</span>
				<span ref={&mut tx} class="ph-ap-tx"><span class="ph-ap-n">{name}</span></span>
				<i:check/>
			</button>
		);
		if let Some(sub) = sub {
			let span = doc.create(Tag::Span);
			doc.append(tx, span);
			ui!(patch doc, span => <span class="ph-ap-s">{sub}</span>);
		}
		if let Some(i) = index {
			doc.set_attr(row, "data-i", i.to_string());
			doc.on(row, EventKind::PointerDown, move |doc: &mut Document, ev: &mut Event| {
				// A long press arrives as a secondary press.
				if ev.button == PointerButton::Secondary {
					ev.prevent();
					ev.stop();
					peek(doc, prefs, i);
				}
			});
		}
		doc.set_style(
			sw,
			InlineStyle::new().with(P::BackgroundColor, Rgba::from(variant.background)),
		);
		doc.set_style(fg, InlineStyle::new().with(P::Color, Rgba::from(variant.foreground)));
		for color in variant.swatch().into_iter().take(5) {
			let dot = doc.create(Tag::I);
			doc.append(dots, dot);
			doc.set_style(dot, InlineStyle::new().with(P::BackgroundColor, Rgba::from(color)));
		}
	}
}

/// The phone list's order for appearance `dark` out of the catalog's
/// `(id, dark)` looks: the catalog indices of that appearance's looks,
/// those of the `recent` themes first (newest first), then the rest in
/// catalog order; each with whether it is recent.
fn listed<'a>(
	themes: impl Iterator<Item = (&'a str, bool)>,
	dark: bool,
	recent: &[String],
) -> Vec<(usize, bool)> {
	let mut rows: Vec<(usize, Option<usize>)> = themes
		.enumerate()
		.filter(|&(_, (_, d))| d == dark)
		.map(|(i, (id, _))| (i, recent.iter().position(|r| r == id)))
		.collect();
	rows.sort_by_key(|&(i, at)| (at.unwrap_or(usize::MAX), i));
	rows.into_iter().map(|(i, at)| (i, at.is_some())).collect()
}

/// Puts theme `id` first among the `recent` ones, keeping [`RECENT`].
fn remember(recent: &mut Vec<String>, id: &str) {
	recent.retain(|r| r != id);
	recent.insert(0, id.to_owned());
	recent.truncate(RECENT);
}

/// Keeps look `index` for its appearance, the one the list shows (`None`:
/// follows omp's choice again), and ends any preview: the whole window
/// retints, the rows' check, the Themes hint and the specimen's name
/// update in place (the list keeps its order until the page is built
/// again). `feel` plays when the kept theme changed (a success always: Use
/// from the peek).
fn keep(doc: &mut Document, prefs: kit::Prefs, index: Option<usize>, feel: Haptic) {
	let Some((kept, changed, name, hint)) = super::with_model(doc, prefs, |m| {
		let slot = m.slot();
		let was = pinned(&m.settings, slot).then(|| m.saved_theme(slot));
		match index {
			Some(i) => {
				let id = m.themes.get(i)?.id.clone();
				m.set_theme_local(i);
				remember(&mut m.look.recent, &id);
			},
			None => m.follow_omp_local(),
		}
		m.preview = None;
		let kept = pinned(&m.settings, slot).then(|| m.saved_theme(slot));
		Some((kept, was != kept, kept_name(m), kept_themes(m)))
	}) else {
		return;
	};
	let page = prefs.doc(doc);
	if let Some(list) = find(doc, page, "ph-ap-list") {
		for row in doc.children(list).to_vec() {
			let on = index_of(doc, row) == kept;
			doc.toggle_class(row, "on", on);
			doc.set_attr(row, "aria-checked", on.to_string());
		}
	}
	if let Some(label) = find(doc, page, "ph-ap-name") {
		doc.set_text(label, &name);
	}
	retell_kept(doc, prefs, &hint);
	crate::view::defer(doc, move |app| {
		match index {
			Some(i) => app.session.set_theme(i),
			None => app.session.follow_omp_themes(),
		}
		if changed || feel != Haptic::Selection {
			touch::haptic(app, feel);
		}
		app.render();
	});
}

/// A long press on theme `index`'s row: the sheet fades away to show the
/// window itself in that theme, scaled down to a card, with a menu under it
/// to use the theme or copy its name. Choosing, or a tap anywhere else,
/// ends the peek ([`end_peek`]).
fn peek(doc: &mut Document, prefs: kit::Prefs, index: usize) {
	let Some(name) = super::with_model(doc, prefs, |m| {
		let name = m.themes.get(index)?.title.clone();
		m.look.peek = Some(index);
		m.preview = Some(index);
		Some(name)
	}) else {
		return;
	};
	let (w, h) = (doc.viewport.w, doc.viewport.h);
	let card = h * PEEK_SCALE;
	let top = ((h - card - PEEK_GAP - PEEK_MENU) / 2.0).max(PEEK_GAP);
	let html = doc.root();
	doc.style(html)
		.var("--ph-ap-y", Length::Px(top))
		.var("--ph-ap-s", PEEK_SCALE);
	doc.add_class(html, "ph-ap-peek");
	let copied = name.clone();
	Menu::default()
		.class("ph-ap-menu")
		.label(tr!("prefs.appearance.peek_at_theme", name = stencil_i18n::Arg::display(&(name)),))
		.item(
			MenuItem::new(tr!(
				"prefs.appearance.use_theme",
				name = stencil_i18n::Arg::display(&(name)),
			))
			.lead(Icon::Check)
			.on_click(move |doc: &mut Document| keep(doc, prefs, Some(index), Haptic::Success)),
		)
		.item(
			MenuItem::new(stencil_i18n::tr!("prefs.appearance.copy_name"))
				.lead(Icon::Copy)
				.on_click(move |doc: &mut Document| {
					doc.copy(copied.clone());
					stencil_kit::toast(doc, &stencil_i18n::tr!("prefs.appearance.copied"), &copied);
				}),
		)
		.on_close(move |doc: &mut Document| end_peek(doc, prefs))
		.open_at(doc, w * (1.0 - PEEK_SCALE) / 2.0, top + card + PEEK_GAP);
	crate::view::defer(doc, |app| {
		touch::haptic(app, Haptic::Medium);
		app.show_theme(false);
		app.render();
	});
}

/// Ends the peek: the window shows the kept theme at full size again under
/// the sheet. The menu gave focus back to what had it (the page's Back):
/// after a touch no focus ring shows, so nothing keeps it.
fn end_peek(doc: &mut Document, prefs: kit::Prefs) {
	let taken = super::with_model(doc, prefs, |m| {
		let index = m.look.peek.take()?;
		if m.preview == Some(index) {
			m.preview = None;
		}
		Some(())
	});
	if taken.is_none() {
		return;
	}
	doc.blur();
	let html = doc.root();
	doc.remove_class(html, "ph-ap-peek");
	crate::view::defer(doc, Tern::render);
}

#[cfg(all(test, native))]
mod tests {
	use std::path::PathBuf;

	use stencil_math::Vec2;
	use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton, PointerType};

	use super::*;
	use crate::{session::Session, settings::Settings, view::prefs};

	/// The gallery's tiles wholly in its scrollport, with their catalog
	/// indices.
	fn shown(app: &mut Tern) -> Vec<(NodeId, usize)> {
		let tiles = tiles(&app.ui, app.prefs.kit);
		let grid = tiles
			.first()
			.and_then(|&(tile, _)| app.ui.parent(tile))
			.expect("the gallery");
		let g = app.ui.rect(grid).raw();
		tiles
			.into_iter()
			.filter(|&(tile, _)| {
				let r = app.ui.rect(tile).raw();
				r.y >= g.y && r.max().y <= g.max().y
			})
			.collect()
	}

	#[cfg(all(desktop, unix))]
	#[test]
	fn the_last_background_apply_keeps_a_folder_link_after_settings_close() {
		let dir = tempfile::tempdir().unwrap();
		let folder = dir.path().join("slides");
		std::fs::create_dir(&folder).unwrap();
		let link = dir.path().join("current.png");
		std::os::unix::fs::symlink(folder, &link).unwrap();
		let mut app = Tern::new(Session::new(Settings::default(), dir.path().to_owned(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let (tx, rx) = flume::bounded(1);
		app.ui.set_work_wake(stencil_thread::Wake::Channel(tx));
		prefs::open(&mut app, Some(prefs::Page::Appearance));
		app.render();
		app.drain_deferred();
		let input = app
			.prefs
			.git
			.pickers
			.last()
			.expect("background picker")
			.input;
		for path in [&dir.path().join("old.png"), &link] {
			app.ui.set_input_value(input, path.to_str().unwrap());
			apply_background(&mut app.ui, app.prefs.kit, input);
		}
		prefs::close(&mut app);
		app.session.settings.background.opacity = 65;
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
		while app.session.settings.background.source.is_none() {
			rx.recv_deadline(deadline).expect("background resolved");
			app.poll();
		}
		assert_eq!(
			app.session.settings.background.source,
			Some(BackgroundSource::Folder(link.to_str().unwrap().to_owned()))
		);
		assert_eq!(app.session.settings.background.opacity, 65);
	}

	/// Catalog-like `(id, dark)` looks: theme `d` has a dark and a light one.
	const THEMES: [(&str, bool); 5] =
		[("a", true), ("b", false), ("c", true), ("d", true), ("d", false)];

	#[test]
	fn the_phone_list_shows_one_appearance_with_recent_themes_first() {
		let recent = vec![String::from("d"), String::from("b")];
		assert_eq!(listed(THEMES.into_iter(), true, &recent), [(3, true), (0, false), (2, false)]);
		// A theme kept in one appearance is recent in the other too.
		assert_eq!(listed(THEMES.into_iter(), false, &recent), [(4, true), (1, true)]);
		assert_eq!(listed(THEMES.into_iter(), true, &[]), [(0, false), (2, false), (3, false)]);
	}

	#[test]
	fn keeping_a_theme_puts_it_first_among_a_few_recent_ones() {
		let mut recent = Vec::new();
		for name in ["a", "b", "a", "c", "d"] {
			remember(&mut recent, name);
		}
		assert_eq!(recent, ["d", "c", "a"]);
	}

	/// The phone list's first theme row whose look `pick` takes, with its
	/// catalog index, scrolled to the screen's middle (clear of the pinned
	/// specimen) and laid out at app time `at`.
	fn phone_row(app: &mut Tern, at: f64, pick: impl Fn(usize) -> bool) -> (NodeId, usize) {
		let list = find(&app.ui, app.prefs.kit.doc(&app.ui), "ph-ap-list").expect("the theme list");
		let (row, index) = app
			.ui
			.children(list)
			.iter()
			.find_map(|&row| Some((row, index_of(&app.ui, row).filter(|&i| pick(i))?)))
			.expect("a theme's row");
		app.ui.scroll_into_view(row, ScrollBlock::Center);
		app.ui.update(at);
		let r = app.ui.rect(row).raw();
		assert!(r.y >= 0.0 && r.max().y <= app.ui.viewport.h, "the row shows");
		(row, index)
	}

	/// On the phone a tap on a theme's row keeps it at once (checked, and
	/// Recent the next time the list is built); a long press peeks at
	/// another on the whole window, keeping nothing, until a press outside
	/// its menu ends the peek.
	#[test]
	fn a_phone_tap_keeps_a_theme_and_a_long_press_only_peeks() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 3.0);
		crate::view::phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone shell");
		prefs::open(&mut app, Some(prefs::Page::Appearance));
		app.render();
		app.ui.update(1000.0);
		app.ui.update(2000.0);
		let dark = app.dark_slot();
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		let mods = Modifiers::default();

		let finger = Pointer {
			kind: PointerType::Touch,
			id: 1,
			pressure: 0.5,
			primary: true,
			..Pointer::MOUSE
		};
		let saved = app.session.theme(dark);
		let (row, index) = phone_row(&mut app, 3000.0, |i| i != saved);
		let r = app.ui.rect(row).raw();
		let Vec2 { x, y } = r.center();
		let button = PointerButton::Primary;
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer: finger, mods });
		input(&mut app, InputEvent::PointerUp { x, y, button, pointer: finger, mods });
		app.render();
		assert_eq!(app.session.theme(dark), index, "the tap kept the row's theme");
		assert!(app.ui.has_class(row, "on"), "the row is checked");
		let id = app.session.themes.get(index).map(|t| t.id.clone());
		assert_eq!(app.prefs.model.borrow().look.recent.first(), id.as_ref(), "the theme is recent");

		let (row, other) = phone_row(&mut app, 4000.0, |i| i != index);
		let r = app.ui.rect(row).raw();
		let Vec2 { x, y } = r.center();
		let button = PointerButton::Secondary;
		let pointer = Pointer::MOUSE;
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods });
		app.render();
		assert_eq!(prefs::preview(&app), Some(other), "the window shows the peeked theme");
		assert_eq!(app.prefs.model.borrow().look.peek, Some(other));
		assert_eq!(app.session.theme(dark), index, "the peek kept nothing");

		let button = PointerButton::Primary;
		input(&mut app, InputEvent::PointerDown { x: 6.0, y: 6.0, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x: 6.0, y: 6.0, button, pointer, mods });
		app.render();
		assert_eq!(prefs::preview(&app), None, "the press outside ended the peek");
		assert_eq!(app.prefs.model.borrow().look.peek, None);
		assert_eq!(app.session.theme(dark), index, "the window keeps the tapped theme");
	}

	/// A finger dragged up from a tile pans the gallery and previews
	/// nothing, the window keeping its theme; a tap on a tile keeps that
	/// tile's theme.
	#[test]
	fn a_finger_pans_the_gallery_and_a_tap_keeps_a_theme() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		prefs::open(&mut app, Some(prefs::Page::Appearance));
		app.render();
		app.ui.update(1000.0);
		app.ui.update(2000.0);
		let dark = app.dark_slot();
		let saved = app.session.theme(dark);
		let grid = tiles(&app.ui, app.prefs.kit)
			.first()
			.and_then(|&(tile, _)| app.ui.parent(tile))
			.expect("the gallery");
		assert!(app.ui.max_scroll(grid)[1] > 0.0, "the tiles overflow the gallery");

		let pointer = Pointer {
			kind: PointerType::Touch,
			id: 1,
			pressure: 0.5,
			primary: true,
			..Pointer::MOUSE
		};
		let (button, mods) = (PointerButton::Primary, Modifiers::default());
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};

		let (tile, _) = shown(&mut app)
			.into_iter()
			.rfind(|&(_, i)| i != saved)
			.expect("a tile shows");
		let r = app.ui.rect(tile).raw();
		let Vec2 { x, y } = r.center();
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		assert_eq!(prefs::preview(&app), None, "the press previews nothing");
		input(&mut app, InputEvent::PointerMove { x, y: y - 60.0, pointer, mods });
		input(&mut app, InputEvent::PointerMove { x, y: y - 120.0, pointer, mods });
		assert!(app.ui.node(grid).scroll[1] > 0.0, "the finger panned the gallery");
		input(&mut app, InputEvent::PointerUp { x, y: y - 120.0, button, pointer, mods });
		app.render();
		assert_eq!(prefs::preview(&app), None, "the pan previewed nothing");
		assert_eq!(app.session.theme(dark), saved, "the pan kept no theme");

		app.ui.update(6000.0);
		let (tile, index) = shown(&mut app)
			.into_iter()
			.find(|&(_, i)| i != saved)
			.expect("another tile shows");
		let r = app.ui.rect(tile).raw();
		let Vec2 { x, y } = r.center();
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods });
		app.render();
		assert_eq!(app.session.theme(dark), index, "the tap kept the tile's theme");
		assert_eq!(prefs::preview(&app), None);
	}

	/// A mouse sweeping the gallery previews each tile's theme on the window
	/// at once: no view renders again (a render clears `screens_stale`) and
	/// the chrome doesn't fade.
	#[test]
	fn a_pointer_sweep_previews_themes_without_a_render() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		prefs::open(&mut app, Some(prefs::Page::Appearance));
		app.render();
		// Finish the page's deferred mount and focus work before measuring hover.
		stencil_window::update(&mut app, 1000.0);
		stencil_window::update(&mut app, 2000.0);
		let saved = app.session.theme(app.dark_slot());
		let sweep: Vec<(NodeId, usize)> = shown(&mut app)
			.into_iter()
			.filter(|&(_, i)| i != saved)
			.take(3)
			.collect();
		assert!(sweep.len() > 1, "tiles of the window's appearance show");
		let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
		for (tile, index) in sweep {
			app.wakes.screens_stale = true;
			let r = app.ui.rect(tile).raw();
			let Vec2 { x, y } = r.center();
			app.ui
				.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
			app.drain_deferred();
			assert_eq!(prefs::preview(&app), Some(index), "the hovered tile previews");
			let variant = app.session.themes.get(index).map(|t| t.variant);
			assert_eq!(app.tint, variant, "the window shows the tile's colors");
			assert!(app.wakes.screens_stale, "the preview rendered no view");
			assert!(
				!stencil_effects::screen::capture_pending(&app.ui)
					&& stencil_effects::screen::playing(&app.ui).is_none(),
				"the sweep fades nothing"
			);
		}
	}

	/// A mouse press resting on a tile peeks: the settings window goes
	/// see-through with the tile's theme on the whole window, and letting go
	/// brings it back keeping nothing. A plain click keeps the theme.
	#[test]
	fn a_held_press_on_a_tile_peeks_and_keeps_nothing() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		prefs::open(&mut app, Some(prefs::Page::Appearance));
		app.render();
		stencil_window::update(&mut app, 1000.0);
		stencil_window::update(&mut app, 2000.0);
		let dark = app.dark_slot();
		let saved = app.session.theme(dark);
		let (tile, index) = shown(&mut app)
			.into_iter()
			.find(|&(_, i)| i != saved)
			.expect("another tile shows");
		let r = app.ui.rect(tile).raw();
		let Vec2 { x, y } = r.center();
		let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		let root = app.ui.root();

		input(&mut app, InputEvent::PointerMove { x, y, pointer, mods });
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		assert!(!app.ui.has_class(root, "tn-pf-peek"), "a press alone hides nothing");
		stencil_window::update(&mut app, 2000.0 + super::super::HOLD_MS + 50.0);
		assert!(app.ui.has_class(root, "tn-pf-peek"), "held, the settings window is see-through");
		assert_eq!(prefs::preview(&app), Some(index), "and the window wears the tile's theme");
		input(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods });
		app.render();
		assert!(!app.ui.has_class(root, "tn-pf-peek"), "letting go shows the window again");
		assert_eq!(app.session.theme(dark), saved, "the peek kept nothing");

		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods });
		app.render();
		assert_eq!(app.session.theme(dark), index, "a click keeps the theme");
	}

	/// The gallery shows the window's appearance's looks; the Themes switch
	/// turns it to the other appearance's, and a click there keeps that look
	/// for its own appearance, the window's keeping its theme.
	#[test]
	fn the_switch_shows_the_other_appearance_and_keeps_its_theme_alone() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		prefs::open(&mut app, Some(prefs::Page::Appearance));
		app.render();
		stencil_window::update(&mut app, 1000.0);
		stencil_window::update(&mut app, 2000.0);
		let dark = app.dark_slot();
		let saved = app.session.theme(dark);
		let looks = |app: &Tern| -> Vec<bool> {
			tiles(&app.ui, app.prefs.kit)
				.into_iter()
				.filter_map(|(_, i)| Some(app.session.themes.get(i)?.dark))
				.collect()
		};
		assert!(looks(&app).iter().all(|&d| d == dark), "the window's appearance's looks show");

		let page = app.prefs.kit.doc(&app.ui);
		let seg = find(&app.ui, page, "tn-pg-slot")
			.and_then(|row| find(&app.ui, row, "pf-seg"))
			.expect("the Themes switch");
		// Its options: dark, then light.
		let other = app.ui.children(seg)[usize::from(dark)];
		let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		let Vec2 { x, y } = app.ui.rect(other).raw().center();
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods });
		app.render();
		stencil_window::update(&mut app, 3000.0);
		let shown_looks = looks(&app);
		assert!(!shown_looks.is_empty(), "the other appearance has looks");
		assert!(shown_looks.iter().all(|&d| d != dark), "only the other appearance's looks show");

		let (tile, index) = shown(&mut app)
			.into_iter()
			.find(|&(_, i)| i != app.session.theme(!dark))
			.expect("another look of the other appearance shows");
		let Vec2 { x, y } = app.ui.rect(tile).raw().center();
		input(&mut app, InputEvent::PointerMove { x, y, pointer, mods });
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods });
		app.render();
		assert_eq!(app.session.theme(!dark), index, "the click kept the look for its appearance");
		assert_eq!(app.session.theme(dark), saved, "the window's appearance keeps its theme");
	}

	/// Arrow keys move focus and the roving `tabindex=0` stop across the App
	/// icon grid, Tab re-entry lands back on that focused tile, and Space /
	/// Enter selects it and updates `Settings` + `System`.
	#[cfg(native)]
	#[test]
	fn app_icon_keyboard_roving_focus_selection_and_rejection_rollback() {
		use stencil_window::system::{HasSystem as _, SystemEvent};

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		prefs::open(&mut app, Some(prefs::Page::Appearance));
		app.render();
		stencil_window::update(&mut app, 1000.0);

		let page = app.prefs.kit.doc(&app.ui);
		let grid = find(&app.ui, page, "tn-ic").expect("the app icon grid");
		let items = app.ui.children(grid).to_vec();
		assert_eq!(items.len(), AppIconStyle::ALL.len(), "every icon variant shows");
		assert_eq!(
			app.system.json()["appIcon"],
			Value::Null,
			"default stencil-minimal uses primary icon"
		);

		let send_key = |app: &mut Tern, key: Key, shift: bool| {
			let mods = Modifiers { shift, ..Modifiers::default() };
			app.ui.handle_input(InputEvent::KeyDown {
				key,
				physical: stencil_ui::Physical::default(),
				mods,
				repeat: false,
			});
			app.drain_deferred();
		};

		// Focus the initially checked tile (Stencil Minimal, index 0) and press
		// Right -> Obsidian (index 1).
		app.ui.focus(items[0]);
		send_key(&mut app, Key::Right, false);
		assert_eq!(app.ui.focused(), Some(items[1]), "Right moves focus to Obsidian");
		assert_eq!(
			app.ui
				.attr(items[1], "tabindex")
				.and_then(|v| v.text())
				.as_deref(),
			Some("0"),
			"roving Tab stop moves to focused unchecked tile"
		);
		assert_eq!(
			app.ui
				.attr(items[0], "tabindex")
				.and_then(|v| v.text())
				.as_deref(),
			Some("-1"),
			"previous tile drops off Tab order"
		);

		// Leave the grid with Tab, then Shift+Tab re-enters on items[1] (not
		// items[0]).
		send_key(&mut app, Key::Tab, false);
		assert_ne!(app.ui.focused(), Some(items[1]), "Tab leaves the radiogroup");
		send_key(&mut app, Key::Tab, true);
		assert_eq!(
			app.ui.focused(),
			Some(items[1]),
			"Shift+Tab re-enters the radiogroup on the roving stop"
		);

		// Move right twice more -> Aurora Indigo (index 3) and press Space to
		// select.
		send_key(&mut app, Key::Right, false);
		send_key(&mut app, Key::Right, false);
		let aurora = items[3];
		assert_eq!(
			app.ui
				.attr(aurora, "data-icon")
				.and_then(|v| v.text())
				.as_deref(),
			Some("aurora-indigo")
		);
		send_key(&mut app, Key::Space, false);
		assert_eq!(app.session.settings.app_icon, AppIconStyle::AuroraIndigo);
		assert_eq!(app.system.json()["appIcon"], json!("aurora-indigo"));
		assert!(app.ui.has_class(aurora, "on"));

		// Rejected switch from primary -> Aurora Indigo (e.g. iOS user canceled /
		// UIKit error): Settings, picker, and System all roll back to primary and
		// allow retrying Aurora Indigo.
		app.system_event(&SystemEvent::AppIconFinished {
			active: None,
			error:  Some(String::from("user canceled")),
		});
		assert_eq!(app.session.settings.app_icon, AppIconStyle::StencilMinimal);
		assert_eq!(app.system.json()["appIcon"], Value::Null);
		assert!(!app.ui.has_class(aurora, "on"));
		assert!(app.ui.has_class(items[0], "on"));

		// Retrying Aurora Indigo via Enter succeeds cleanly.
		app.ui.focus(aurora);
		send_key(&mut app, Key::Enter, false);
		assert_eq!(app.session.settings.app_icon, AppIconStyle::AuroraIndigo);
		assert_eq!(app.system.json()["appIcon"], json!("aurora-indigo"));
		assert!(app.ui.has_class(aurora, "on"));

		// Rejected reset from Aurora Indigo -> Stencil Minimal restores Aurora
		// Indigo and allows retry.
		app.ui.focus(items[0]);
		send_key(&mut app, Key::Enter, false);
		assert_eq!(app.session.settings.app_icon, AppIconStyle::StencilMinimal);
		app.system_event(&SystemEvent::AppIconFinished {
			active: Some(String::from("AppIconAuroraIndigo")),
			error:  Some(String::from("reset failed")),
		});
		assert_eq!(app.session.settings.app_icon, AppIconStyle::AuroraIndigo);
		assert_eq!(app.system.json()["appIcon"], json!("aurora-indigo"));
		assert!(app.ui.has_class(aurora, "on"));

		// Retrying reset to primary works after rollback.
		app.ui.focus(items[0]);
		send_key(&mut app, Key::Enter, false);
		assert_eq!(app.session.settings.app_icon, AppIconStyle::StencilMinimal);
		assert_eq!(app.system.json()["appIcon"], Value::Null);
		assert!(!app.ui.has_class(aurora, "on"));
	}

	/// When the attached host cannot switch icons at runtime (e.g. a Wayland
	/// compositor without `xdg_toplevel_icon_manager_v1` or an iOS device with
	/// `supportsAlternateIcons == false`), the App icon section is omitted.
	#[cfg(native)]
	#[test]
	fn app_icon_section_is_hidden_when_host_does_not_support_switching() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.system.set_app_icon_supported_for_test(false);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		prefs::open(&mut app, Some(prefs::Page::Appearance));
		app.render();
		stencil_window::update(&mut app, 1000.0);

		let page = app.prefs.kit.doc(&app.ui);
		assert!(
			find(&app.ui, page, "tn-ic").is_none(),
			"app icon section must stay hidden when host capability is false"
		);
	}
}
