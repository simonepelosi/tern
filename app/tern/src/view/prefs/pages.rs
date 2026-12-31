//! The General, Terminal, Sessions and Advanced pages.

use stencil_i18n::tr;
use stencil_kit::{
	Select, SelectAction,
	prefs::{Steps, actions, choice, row, section, segmented, stack, stepper, switch, text},
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use stencil_kit::{Switch, SwitchAction};
use stencil_ui::{Document, Modifiers, NodeId, Tag, ui};
#[cfg(native)]
use stencil_ui::{Event, EventKind, Key};
use tern_icons::Icon;

#[cfg(native)]
use super::At;
use super::{TernPrefsModel, kit};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::{firstrun::Integration, settings::Renderer, view::hangs};
use crate::{
	profile,
	session::hosts,
	settings::{
		self, BrowserData, ConfirmClose, CrossSessionClick, FocusEdge, FrameRate, LinkClick,
		LinkTarget, Msaa, NewBlocks, Permission, SplitDir, TabDir,
	},
	view::{
		Tern,
		commands::Command,
		keymap::{self, chord_label, command_label as key},
		picker,
	},
};

/// Modifier `pick` alone as this keyboard labels it (`⌘`, `Ctrl`).
pub(super) fn modifier(pick: fn(&mut Modifiers) -> &mut bool) -> String {
	let mut mods = Modifiers::default();
	*pick(&mut mods) = true;
	keymap::modifier_label(mods)
}

/// The Shell setting's hint: what runs on this machine, and the login shell
/// an empty setting runs.
fn shell_hint() -> String {
	let program = profile::shell();
	let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
	if name.is_empty() {
		stencil_i18n::tr!("prefs.pages.empty_runs_your_login_shell").into_owned()
	} else {
		stencil_i18n::tr!(
			"prefs.pages.empty_runs_your_login_shell_name",
			name = stencil_i18n::Arg::display(&(name))
		)
	}
}

/// The website data stores a new browser block may start in, in Settings'
/// order: the shared one, its repository's, its session's, then each
/// profile the user made. The Browser section's choices name them by
/// position.
fn data_choices(s: &settings::Settings) -> impl Iterator<Item = BrowserData> + '_ {
	[BrowserData::Shared, BrowserData::Repository, BrowserData::Session]
		.into_iter()
		.chain(s.browser_profiles.iter().cloned().map(BrowserData::Profile))
}

/// The Proxy row: the proxy this machine's pages load through, as typed
/// (empty: the system's). It takes effect with ↵ or on leaving the field,
/// not as it is typed, since every page loads again through another proxy;
/// while it reads as none, its hint says so and the last one holds.
#[cfg(native)]
fn browser_proxy(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	let label = tr!("prefs.pages.browser_proxy");
	let hint = format!(
		"{} {}",
		tr!("prefs.pages.browser_proxy_hint"),
		tr!("prefs.pages.browser_proxy_note")
	);
	let ctl = row(doc, prefs, sec, &label, &hint);
	if prefs.stacked(doc) {
		stack(doc, ctl);
	}
	let input = doc.create(Tag::Input);
	doc.append(ctl, input);
	ui!(patch doc, input =>
		<input class="pf-in" dir="ltr" placeholder="http://127.0.0.1:7890" autocomplete="off"
			spellcheck="false" aria-label={label.into_owned()}/>
	);
	if let Some(proxy) = &model.settings.browser_proxy {
		doc.set_input_value(input, &proxy.to_string());
	}
	let take = move |doc: &mut Document| {
		let typed = doc.input_value(input).trim().to_owned();
		let read = if typed.is_empty() {
			Some(None)
		} else {
			typed.parse::<settings::BrowserProxy>().ok().map(Some)
		};
		let hint = if read.is_some() {
			tr!("prefs.pages.browser_proxy_hint")
		} else {
			tr!("prefs.pages.browser_proxy_unread")
		};
		super::appearance::set_hint(doc, input, &hint);
		let Some(proxy) = read else {
			return;
		};
		let changed = super::with_model(doc, prefs, |m| {
			let changed = m.settings.browser_proxy != proxy;
			m.settings.browser_proxy = proxy;
			changed
		});
		if changed {
			stencil_kit::prefs::save_with::<TernPrefsModel>(doc, prefs, At::Client);
		}
	};
	doc.on_event(input, EventKind::KeyDown, move |doc, ev: &mut Event| {
		if ev.key == Some(Key::Enter) {
			ev.prevent();
			take(doc);
		}
	});
	doc.on_event(input, EventKind::Blur, move |doc, _| take(doc));
}

/// The Browser section: whether Open in default browser closes the block,
/// the proxy pages load through (where the engine takes one,
/// [`stencil_platform::webview_proxies`]), and (macOS and Linux) the
/// website data store new browser blocks and the pages agents open start in,
/// and the profiles the user made, each deleted (with its data) after asking
/// ([`crate::view::ask::delete_profile`]).
fn browser(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.browser"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.close_after_opening_in_default_browser"),
		&stencil_i18n::tr!("prefs.pages.open_in_default_browser_also_closes"),
		|s| s.browser_close_on_open,
		|s, v| s.browser_close_on_open = v,
	);
	#[cfg(native)]
	if stencil_platform::webview_proxies() {
		browser_proxy(doc, prefs, model, sec);
	}
	if stencil_platform::webview_pinch_to_page() {
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.pages.browser_pinch_to_page"),
			&stencil_i18n::tr!("prefs.pages.browser_pinch_to_page_hint"),
			|s| s.browser_pinch_to_page,
			|s, v| s.browser_pinch_to_page = v,
		);
	}
	if !crate::view::webdata::STORES {
		return;
	}
	let profiles = model.settings.browser_profiles.clone();
	let (shared, repository, session, agents) = (
		stencil_i18n::tr!("prefs.pages.shared"),
		stencil_i18n::tr!("prefs.pages.per_repository"),
		stencil_i18n::tr!("prefs.pages.per_session"),
		stencil_i18n::tr!("prefs.pages.agents_own"),
	);
	let stores: Vec<&str> = [&*shared, &*repository, &*session]
		.into_iter()
		.chain(profiles.iter().map(String::as_str))
		.collect();
	let new_blocks: Vec<(usize, &str)> = stores.iter().copied().enumerate().collect();
	choice(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.website_data_for_new_browser_blocks"),
		&stencil_i18n::tr!("prefs.pages.where_a_new_block_keeps_its_cookies"),
		&new_blocks,
		|s| {
			data_choices(s)
				.position(|d| d == s.browser_data)
				.unwrap_or_default()
		},
		|s, at| {
			let data = data_choices(s).nth(at);
			if let Some(data) = data {
				s.browser_data = data;
			}
		},
	);
	// 0 is the agents' own store; the others are `new_blocks`' one later.
	let agent_pages: Vec<(usize, &str)> = std::iter::once(&*agents)
		.chain(stores.iter().copied())
		.enumerate()
		.collect();
	choice(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.website_data_for_agents_pages"),
		&stencil_i18n::tr!("prefs.pages.where_pages_agents_open_keep_their"),
		&agent_pages,
		|s| {
			s.browser_agent_data
				.as_ref()
				.and_then(|agent| data_choices(s).position(|d| d == *agent))
				.map_or(0, |at| at + 1)
		},
		|s, at| s.browser_agent_data = at.checked_sub(1).and_then(|at| data_choices(s).nth(at)),
	);
	let ctl = row(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!("prefs.pages.profiles"),
		&stencil_i18n::tr!("prefs.pages.stores_of_your_own_made_with_new"),
	);
	stack(doc, ctl);
	let list = stencil_kit::prefs::EditableList::mount(
		doc,
		ctl,
		profiles.len(),
		&stencil_i18n::tr!("prefs.pages.no_profiles_yet"),
	);
	doc.set_attr(list.root, "aria-label", stencil_i18n::tr!("prefs.pages.profiles"));
	for name in profiles {
		let (del, tip) = (name.clone(), name.clone());
		let title =
			stencil_i18n::tr!("prefs.pages.delete_name", name = stencil_i18n::Arg::display(&(name)));
		let row = list.row(doc, "pf-web-prof");
		ui!(patch doc, row =>
			<div class="pf-item pf-web-prof">
				<i:user/>
				<span class="pf-web-prof-t" title={tip}>{name}</span>
			</div>
		);
		stencil_kit::prefs::EditableList::action(
			doc,
			row,
			Icon::Trash,
			&title,
			&title,
			move |doc: &mut Document| {
				let del = del.clone();
				crate::view::defer(doc, move |app| crate::view::ask::delete_profile(app, &del));
			},
		);
	}
}

/// The interface language: follow the system, or choose an available locale.
fn language(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel) {
	let sec = section(doc, prefs, &tr!("language.section"));
	let label = tr!("language.label");
	let ctl = row(doc, prefs, sec, &label, &tr!("language.hint"));
	let sel = Select::default()
		.label(label.into_owned())
		.options(picker::language_choices())
		.value(model.settings.language.clone())
		.mount_in(doc, ctl);
	doc.on_action::<SelectAction>(sel.root(), move |doc, SelectAction::Change(_)| {
		if let Some(pref) = sel.value(doc) {
			let next = pref.clone();
			super::with_model(doc, prefs, |m| m.settings.language = next);
			crate::view::defer(doc, move |app| app.set_language(pref));
		}
		true
	});
}

/// General: the interface language, shell, new tabs and splits, selection,
/// links, the browser (its website data on macOS and Linux), the Files
/// pane, saving, and (desktop) system integration and updates.
pub fn general(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	language(doc, prefs, model);
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.tabs_and_splits"));
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.shell"),
		&shell_hint(),
		profile::shell(),
		|s| s.shell.clone(),
		|s, v| s.shell = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.new_tabs_and_splits_open"),
		&stencil_i18n::tr!(
			"prefs.pages.what_new_tab_and_split_start",
			new_tab = stencil_i18n::Arg::display(&(key(Command::NewTab, "cmd+t"))),
			split = stencil_i18n::Arg::display(&(key(Command::SplitRight, "cmd+d")))
		),
		&[
			(NewBlocks::Shell, &stencil_i18n::tr!("prefs.pages.shell")),
			(NewBlocks::Agent, &stencil_i18n::tr!("prefs.pages.agent")),
			(NewBlocks::Ask, &stencil_i18n::tr!("prefs.pages.ask_every_time")),
		],
		|s| s.new_blocks,
		|s, v| s.new_blocks = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.place_new_blocks"),
		&stencil_i18n::tr!("prefs.pages.where_blocks_opened_beside_the_focused_one"),
		&[
			(SplitDir::Auto, &stencil_i18n::tr!("prefs.pages.where_they_fit")),
			(SplitDir::Right, &stencil_i18n::tr!("prefs.pages.right")),
			(SplitDir::Below, &stencil_i18n::tr!("prefs.pages.below")),
		],
		|s| s.new_splits,
		|s, v| s.new_splits = v,
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.relayout_on_close"),
		&stencil_i18n::tr!("prefs.pages.relayout_on_close_hint"),
		|s| i64::from(s.relayout_on_close),
		|s, v| s.relayout_on_close = u8::try_from(v).unwrap_or(0),
		Steps::new(0, i64::from(settings::MAX_RELAYOUT_ON_CLOSE), 1)
			.zero(stencil_i18n::tr!("prefs.zero.never")),
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.new_tabs_start_in"),
		&stencil_i18n::tr!("prefs.pages.splits_start_in_the_directory_of_the"),
		&[
			(TabDir::Focused, &stencil_i18n::tr!("prefs.pages.current_directory")),
			(TabDir::Home, &stencil_i18n::tr!("prefs.pages.start_folder")),
		],
		|s| s.new_tabs,
		|s, v| s.new_tabs = v,
	);
	#[cfg(desktop)]
	start_folder(doc, prefs, model, sec);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.at_the_edge_of_a_tab"),
		&stencil_i18n::tr!("prefs.pages.what_moving_focus_past_a_tab_s"),
		&[
			(FocusEdge::Stop, &stencil_i18n::tr!("prefs.pages.stay")),
			(FocusEdge::Tab, &stencil_i18n::tr!("prefs.pages.next_tab")),
			(FocusEdge::Wrap, &stencil_i18n::tr!("prefs.pages.wrap_around")),
		],
		|s| s.focus_edge,
		|s, v| s.focus_edge = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.focus_follows_mouse"),
		&stencil_i18n::tr!("prefs.pages.moving_the_mouse_over_a_pane_focuses"),
		|s| s.focus_follows_mouse,
		|s, v| s.focus_follows_mouse = v,
	);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.selection"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.copy_on_select"),
		&stencil_i18n::tr!("prefs.pages.finishing_a_selection_puts_it_on_the"),
		|s| s.copy_on_select,
		|s, v| s.copy_on_select = v,
	);
	#[cfg(target_os = "linux")]
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.middle_click_paste"),
		&stencil_i18n::tr!("prefs.pages.pastes_the_text_last_selected_in_any"),
		&[
			(settings::MiddlePaste::Desktop, &stencil_i18n::tr!("prefs.pages.desktop")),
			(settings::MiddlePaste::On, &stencil_i18n::tr!("prefs.pages.on")),
			(settings::MiddlePaste::Off, &stencil_i18n::tr!("prefs.pages.off")),
		],
		|s| s.middle_paste,
		|s, v| s.middle_paste = v,
	);
	#[cfg(target_os = "windows")]
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.right_click"),
		&stencil_i18n::tr!("prefs.pages.right_click_hint"),
		&[
			(settings::RightClick::Paste, &stencil_i18n::tr!("prefs.pages.paste")),
			(settings::RightClick::CopyOrPaste, &stencil_i18n::tr!("prefs.pages.copy_or_paste")),
			(settings::RightClick::ContextMenu, &stencil_i18n::tr!("prefs.pages.context_menu")),
		],
		|s| s.right_click,
		|s, v| s.right_click = v,
	);

	let command_click = stencil_i18n::tr!(
		"prefs.pages.modifier_click",
		modifier = stencil_i18n::Arg::display(&(modifier(|m| &mut m.primary)))
	);
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.links"));
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.open_links_with"),
		&format!("{command_click} always opens a link; a drag still selects."),
		&[
			(LinkClick::Click, &stencil_i18n::tr!("prefs.pages.click")),
			(LinkClick::Command, &command_click),
		],
		|s| s.link_click,
		|s, v| s.link_click = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.open_web_links_in"),
		&stencil_i18n::tr!(
			"prefs.pages.modifier_with_the_click_opens_the_other",
			modifier = stencil_i18n::Arg::display(&(modifier(|m| &mut m.alt)))
		),
		&[
			(LinkTarget::Tern, &stencil_i18n::tr!("prefs.pages.tern")),
			(LinkTarget::Localhost, &stencil_i18n::tr!("prefs.pages.tern_for_localhost")),
			(LinkTarget::Browser, &stencil_i18n::tr!("prefs.pages.default_browser")),
		],
		|s| s.link_target,
		|s, v| s.link_target = v,
	);
	#[cfg(desktop)]
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.open_github_pages_in_tern"),
		&stencil_i18n::tr!(
			"prefs.pages.github_pages_hint",
			modifier = stencil_i18n::Arg::display(&(modifier(|m| &mut m.alt)))
		),
		|s| s.github_links,
		|s, v| s.github_links = v,
	);
	browser(doc, prefs, model);
	#[cfg(target_os = "macos")]
	crate::view::webext::section(doc, prefs);

	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	system(doc, prefs, model);
	#[cfg(desktop)]
	crate::view::update::section(doc, prefs, model);
	#[cfg(desktop)]
	for tool in crate::managed::TOOLS {
		crate::view::managed::section(doc, prefs, tool);
	}
}

/// General › Tabs and splits › Global start folder: the host's default folder
/// ([`settings::Settings::start_folder`]). The desktop build also uses
/// its existing text editor when running with stacked settings.
#[cfg(desktop)]
fn start_folder(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	use crate::view::git::pathpick;

	let remote_host = model.remote_host;
	let host = remote_host.and_then(|id| model.hosts.iter().find(|host| host.id == id));

	let host = if let Some(host) = host {
		std::borrow::Cow::Borrowed(host.name.as_str())
	} else {
		hosts::this_machine()
	};
	let hint =
		stencil_i18n::tr!("prefs.pages.where_new_windows_and_sessions_on_host", host = host.as_ref());
	let label = stencil_i18n::tr!("prefs.pages.global_start_folder");
	if prefs.stacked(doc) {
		text(
			doc,
			prefs,
			model,
			sec,
			&label,
			&hint,
			"~",
			|s| s.start_folder.clone(),
			|s, v| s.start_folder = v,
		);
		return;
	}
	let ctl = super::path_row(doc, prefs, sec, &label, &hint);
	let at = super::remote::place_key(doc, prefs, model, ctl, "start_folder");
	let value = super::remote::settings(model, at).start_folder.clone();
	crate::view::defer(doc, move |app| {
		if !app.ui.contains(ctl) {
			return;
		}
		// The host's folders, through its daemon, for a remote host's.
		let source = match (at, remote_host) {
			(At::Host, Some(host)) => {
				let Some(client) = app.session.files_client(host) else {
					return;
				};
				crate::browse::Source::Remote(client)
			},
			_ => crate::browse::Source::Local,
		};
		let opts = pathpick::Opts {
			value: &value,
			placeholder: "~",
			kind: pathpick::Kind::Dir,
			inline: false,
			source,
			on_change: std::rc::Rc::new(move |app: &mut Tern, text: &str| {
				super::with_model(&mut app.ui, prefs, |m| {
					text.clone_into(&mut super::remote::settings(m, at).start_folder);
				});
				stencil_kit::prefs::save_soon::<TernPrefsModel>(&mut app.ui, app.prefs.kit, at);
			}),
		};
		super::mount_path(app, ctl, &opts);
	});
}

/// General › System: Tern's integration with the system
/// ([`crate::firstrun`]), made or taken back as the switch flips. On
/// Windows it shows the registration itself: Tern registers there only
/// when asked.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn system(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel) {
	let (label, hint) = crate::firstrun::integration_switch();
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.system"));
	let ctl = row(doc, prefs, sec, &label, &hint);
	#[cfg(windows)]
	let on = model.windows_registered;
	#[cfg(not(windows))]
	let on = model.settings.desktop_integration;
	system_switch(doc, ctl, &label, on, |app, on| {
		integrate(
			app,
			if on {
				Integration::Install
			} else {
				Integration::Remove
			},
		);
		true
	});
	#[cfg(target_os = "macos")]
	{
		let ctl = actions(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.pages.macos_permissions"),
			&stencil_i18n::tr!("prefs.pages.what_tern_and_the_programs_you_run"),
		);
		let command = Command::MacosPermissions;
		let btns = doc.create(Tag::Div);
		doc.append(ctl, btns);
		ui!(patch doc, btns =>
			<div class="pf-btns">
				<button class="btn sm" title={command.title()}
					on:click={move |doc: &mut Document, _| crate::view::defer(doc, move |app| command.run(app))}><i:shield/>{stencil_i18n::tr!("prefs.pages.set_up")}</button>
			</div>
		);
	}
}

/// A switch in row slot `ctl` for what the system holds rather than a
/// setting: `on` as read now; a click has `flip` turn it on or off, and
/// when that says it could not, the switch goes back. Returns the switch.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn system_switch(
	doc: &mut Document,
	ctl: NodeId,
	label: &str,
	on: bool,
	flip: fn(&mut Tern, bool) -> bool,
) -> NodeId {
	let label = label.to_owned();
	let sw =
		doc.mount_component::<Switch>(ctl, Switch::default().checked(on).aria_label(label.clone()));
	doc.on_action::<SwitchAction>(sw, move |doc, &SwitchAction::Changed(now)| {
		let label = label.clone();
		crate::view::defer(doc, move |app| {
			if !flip(app, now) {
				app.ui
					.patch_component::<Switch>(sw, Switch::default().checked(!now).aria_label(label));
			}
		});
		true
	});
	sw
}

/// The hint shown under Sessions › Daemon › Start at login for `read`.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn login_hint(read: &Result<bool, stencil_platform::AgentError>) -> std::borrow::Cow<'static, str> {
	use stencil_platform::AgentError;
	match read {
		Err(AgentError::Unavailable) => {
			stencil_i18n::tr!("prefs.pages.needs_tern_installed_as_an_app_this")
		},
		Err(AgentError::Disabled) => {
			stencil_i18n::tr!("prefs.pages.tern_s_background_items_are_off_in")
		},
		Ok(_) | Err(AgentError::Failed(_)) => {
			stencil_i18n::tr!("prefs.pages.the_daemon_starts_when_you_log_in")
		},
	}
}

/// Applies a [`stencil_platform::login_agent_registered`] reading to the Start
/// at login row's switch and hint text.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn apply_login_status(
	doc: &mut Document,
	sw: NodeId,
	ctl: NodeId,
	label: &str,
	read: &Result<bool, stencil_platform::AgentError>,
) {
	use stencil_platform::AgentError;
	if let Err(AgentError::Failed(error)) = read {
		tracing::warn!(error = %error, "cannot read whether Tern starts at login");
	}
	doc.patch_component::<Switch>(
		sw,
		Switch::default()
			.checked(matches!(read, Ok(true)))
			.aria_label(label.to_owned()),
	);
	if matches!(read, Err(AgentError::Unavailable | AgentError::Disabled)) {
		doc.set_attr(sw, "disabled", "true");
	} else {
		doc.remove_attr(sw, "disabled");
	}
	let hint = login_hint(read);
	let hint_node = doc.parent(ctl).and_then(|row_root| {
		doc.children(row_root)
			.iter()
			.copied()
			.find(|&child| doc.has_class(child, "pf-lbl"))
			.and_then(|lbl| {
				doc.children(lbl)
					.iter()
					.copied()
					.find(|&sub| doc.has_class(sub, "h"))
			})
	});
	if let Some(hint_node) = hint_node {
		doc.set_text(hint_node, &hint);
	}
}

/// Sessions › Daemon › Start at login: whether the system runs
/// [`crate::daemon::LOGIN`] at login, read from the system off the UI thread
/// (macOS Service Management XPC can block for seconds) and changed off the
/// UI thread as the switch flips ([`start_at_login`]). A headless session
/// shows it off.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn login(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	let label = stencil_i18n::tr!("prefs.pages.start_at_login").into_owned();
	let default_hint = stencil_i18n::tr!("prefs.pages.the_daemon_starts_when_you_log_in");
	let ctl = row(doc, prefs, sec, &label, &default_hint);
	let sw = doc
		.mount_component::<Switch>(ctl, Switch::default().checked(false).aria_label(label.clone()));
	let label_change = label.clone();
	doc.on_action::<SwitchAction>(sw, move |doc, &SwitchAction::Changed(now)| {
		let label = label_change.clone();
		crate::view::defer(doc, move |app| {
			start_at_login(app, sw, label, now);
		});
		true
	});
	if model.ephemeral {
		return;
	}
	doc.set_attr(sw, "disabled", "true");
	let (tx, rx) = flume::bounded(1);
	let wake = doc.receive(sw, rx, move |doc, read| {
		apply_login_status(doc, sw, ctl, &label, &read);
	});
	if let Err(error) = stencil_thread::blocking::run(stencil_thread::Qos::User, move || {
		let read = stencil_platform::login_agent_registered(&crate::daemon::LOGIN);
		if tx.send(read).is_ok() {
			wake.wake();
		}
	}) {
		tracing::warn!(%error, "could not query start at login status");
		doc.remove_attr(sw, "disabled");
	}
}

/// Has the system start the daemon at login ([`crate::daemon::LOGIN`]) or
/// stop doing so on a blocking worker, reverting the switch and showing a
/// toast if it failed. A headless session changes nothing on the system.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn start_at_login(app: &mut Tern, sw: NodeId, label: String, on: bool) {
	if app.session.ephemeral() {
		return;
	}
	if app.ui.contains(sw) {
		app.ui.set_attr(sw, "disabled", "true");
	}
	let (tx, rx) = flume::bounded(1);
	let shown = label.clone();
	let wake = app
		.ui
		.receive(sw, rx, move |doc, done: Result<(), stencil_platform::AgentError>| {
			doc.remove_attr(sw, "disabled");
			let Err(error) = done else {
				tracing::info!(on, "start at login changed");
				return;
			};
			tracing::warn!(on, error = %error, "cannot change whether Tern starts at login");
			doc.patch_component::<Switch>(
				sw,
				Switch::default().checked(!on).aria_label(shown.clone()),
			);
			let title = if on {
				stencil_i18n::tr!("prefs.pages.could_not_start_tern_at_login")
			} else {
				stencil_i18n::tr!("prefs.pages.could_not_stop_starting_tern_at_login")
			};
			stencil_kit::toast_level(doc, stencil_kit::ToastLevel::Error, &title, &error.to_string());
		});
	if let Err(error) = stencil_thread::blocking::run(stencil_thread::Qos::User, move || {
		let done = if on {
			stencil_platform::register_login_agent(&crate::daemon::LOGIN)
		} else {
			stencil_platform::unregister_login_agent(&crate::daemon::LOGIN)
		};
		if tx.send(done).is_ok() {
			wake.wake();
		}
	}) {
		tracing::warn!(on, %error, "could not spawn start at login worker");
		if app.ui.contains(sw) {
			app.ui.remove_attr(sw, "disabled");
			app.ui
				.patch_component::<Switch>(sw, Switch::default().checked(!on).aria_label(label));
		}
	}
}

/// What General › System's switch does: it sets
/// [`settings::Settings::desktop_integration`] (launches ask it) and
/// integrates; a headless session changes nothing on the system.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn integrate(app: &mut Tern, how: Integration) {
	let on = how == Integration::Install;
	super::with_model(&mut app.ui, app.prefs.kit, |m| {
		m.settings.desktop_integration = on;
	});
	app.session.settings.desktop_integration = on;
	stencil_kit::prefs::save_with::<TernPrefsModel>(&mut app.ui, app.prefs.kit, At::Client);
	if !app.session.ephemeral() {
		crate::firstrun::integrate(how);
	}
}

/// What General › System's switch does: it changes the registration itself
/// (no setting: the switch shows the registration, so a rebuild must not
/// read it before the worker is done); a headless session changes nothing.
#[cfg(windows)]
fn integrate(app: &Tern, how: Integration) {
	if !app.session.ephemeral() {
		crate::firstrun::integrate(how);
	}
}

/// Terminal: scrolling, native program surfaces, command output and
/// completion, the native prompt and its style, what programs may do and
/// what pasting confirms, and the built-in profile.
pub fn terminal(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.scrolling"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.smooth_scrolling"),
		&stencil_i18n::tr!("prefs.pages.ease_mouse_wheel_steps_in_terminals_files"),
		|s| s.smooth_scroll,
		|s, v| s.smooth_scroll = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.elastic_overscroll"),
		&stencil_i18n::tr!("prefs.pages.stretch_and_spring_back_when_scrolling_past"),
		|s| s.overscroll,
		|s, v| s.overscroll = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.scrollbar"),
		&stencil_i18n::tr!("prefs.pages.when_terminals_show_their_draggable_scrollbar_automatic"),
		&[
			(settings::Scrollbar::Auto, &stencil_i18n::tr!("prefs.pages.automatic")),
			(settings::Scrollbar::Always, &stencil_i18n::tr!("prefs.pages.always")),
			(settings::Scrollbar::Never, &stencil_i18n::tr!("prefs.pages.never")),
		],
		|s| s.scrollbar,
		|s, v| s.scrollbar = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.sidebar_swipes"),
		&stencil_i18n::tr!("prefs.pages.sidebar_swipes_hint"),
		|s| s.sidebar_swipes,
		|s, v| s.sidebar_swipes = v,
	);

	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.terminal_bidi"),
		&stencil_i18n::tr!("prefs.pages.when_terminals_reorder_right_to_left_text_automatic"),
		&[
			(settings::TerminalBidi::Auto, &stencil_i18n::tr!("prefs.pages.automatic")),
			(settings::TerminalBidi::Always, &stencil_i18n::tr!("prefs.pages.always")),
			(settings::TerminalBidi::Off, &stencil_i18n::tr!("prefs.pages.off")),
		],
		|s| s.terminal_bidi,
		|s, v| s.terminal_bidi = v,
	);
	// Only macOS and Linux trackpads report three fingers moving.
	if cfg!(any(target_os = "macos", target_os = "linux")) {
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.pages.three_finger_swipes"),
			&stencil_i18n::tr!("prefs.pages.swipe_down_with_three_fingers_on_the"),
			|s| s.three_finger_swipes,
			|s, v| s.three_finger_swipes = v,
		);
	}
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.pinch_zoom"),
		&stencil_i18n::tr!(
			"prefs.pages.pinch_zoom_hint",
			up = key(Command::FontUp, "cmd+="),
			down = key(Command::FontDown, "cmd+-"),
			reset = key(Command::FontReset, "cmd+0")
		),
		|s| s.pinch_zoom,
		|s, v| s.pinch_zoom = v,
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.scroll_speed"),
		&stencil_i18n::tr!("prefs.pages.how_far_the_mouse_wheel_and_trackpad"),
		|s| i64::from(s.scroll_speed),
		|s, v| s.scroll_speed = u16::try_from(v).unwrap_or(100),
		Steps::new(
			i64::from(settings::SCROLL_SPEED_RANGE.0),
			i64::from(settings::SCROLL_SPEED_RANGE.1),
			25,
		)
		.unit(stencil_i18n::tr!("prefs.units.percent")),
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.scrollback"),
		&stencil_i18n::tr!("prefs.pages.lines_each_terminal_keeps_compressed_in_memory"),
		|s| i64::try_from(s.scrollback_lines).unwrap_or(i64::MAX),
		|s, v| s.scrollback_lines = usize::try_from(v).unwrap_or(profile::SCROLLBACK_LINES),
		Steps::new(1_000, 10_000_000, 10_000).unit(stencil_i18n::tr!("prefs.units.lines")),
	);
	#[cfg(hosts)]
	segmented(
		doc,
		prefs,
		model,
		sec,
		&tr!("prefs.pages.open_scrollback_in"),
		&tr!("prefs.pages.open_scrollback_in_hint"),
		&[
			(settings::ScrollbackTarget::Tern, &tr!("prefs.pages.tern")),
			(settings::ScrollbackTarget::External, &tr!("prefs.git.external_editor")),
		],
		|s| s.scrollback_target,
		|s, v| s.scrollback_target = v,
	);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.programs"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.native_program_surfaces"),
		&stencil_i18n::tr!("prefs.pages.programs_that_speak_the_tern_surface_protocol"),
		|s| s.native_surfaces,
		|s, v| s.native_surfaces = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.native_command_output"),
		&stencil_i18n::tr!("prefs.pages.show_recognized_commands_git_ls_cargo_docker"),
		|s| s.command_lenses,
		|s, v| s.command_lenses = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.command_blocks"),
		&stencil_i18n::tr!("prefs.pages.divide_every_shell_command"),
		|s| s.command_blocks,
		|s, v| s.command_blocks = v,
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.fold_output_longer_than"),
		&stencil_i18n::tr!("prefs.pages.a_command_s_longer_output_folds_to"),
		|s| i64::from(s.fold_output_lines),
		|s, v| s.fold_output_lines = u32::try_from(v).unwrap_or(profile::FOLD_OUTPUT_LINES),
		Steps::new(0, 10_000_000, 10_000)
			.unit(stencil_i18n::tr!("prefs.units.lines"))
			.zero(stencil_i18n::tr!("prefs.zero.never")),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.native_completion"),
		&stencil_i18n::tr!("prefs.pages.show_tab_completions_in_a_native_popover"),
		|s| s.native_completion,
		|s, v| s.native_completion = v,
	);
	// The Ctrl key: `primary` on PCs (`composer::pc_command`).
	let undo = chord_label(if model.settings.keyboard().is_pc() {
		"cmd+z"
	} else {
		"ctrl+z"
	});
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.native_composer_editing"),
		&tr!(
			"prefs.pages.native_composer_editing_hint",
			shift = stencil_i18n::Arg::display(&(modifier(|m| &mut m.shift))),
			cut = stencil_i18n::Arg::display(&(chord_label("cmd+x"))),
			copy = stencil_i18n::Arg::display(&(chord_label("cmd+c"))),
			select_all = stencil_i18n::Arg::display(&(chord_label("cmd+a"))),
			undo = stencil_i18n::Arg::display(&(undo)),
		),
		|s| s.native_editing,
		|s, v| s.native_editing = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.autocorrect_in_chat"),
		&stencil_i18n::tr!("prefs.pages.the_keyboard_corrects_words_and_suggests_the"),
		|s| s.chat_autocorrect,
		|s, v| s.chat_autocorrect = v,
	);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.prompt"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.native_prompt"),
		&stencil_i18n::tr!("prefs.pages.tern_draws_the_shell_s_prompt_line"),
		|s| s.native_prompt,
		|s, v| s.native_prompt = v,
	);
	super::prompt::build(doc, prefs, model, sec);
	super::segments::build(doc, prefs, model, sec);
	super::prompt::build_collapse(doc, prefs, model, sec);
	security(doc, prefs, model);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.built_in"));
	let faces = profile::FONT_FAMILY.replace('"', "");
	let facts = [
		(stencil_i18n::tr!("prefs.pages.fonts_after_yours"), faces),
		(
			stencil_i18n::tr!("prefs.pages.row_height"),
			stencil_i18n::tr!("prefs.pages.the_font_s_own_line_height_then").into_owned(),
		),
		(
			stencil_i18n::tr!("prefs.pages.bold_text"),
			String::from(if profile::GRID.bold_is_bright {
				stencil_i18n::tr!("prefs.pages.bright_colors")
			} else {
				stencil_i18n::tr!("prefs.pages.same_colors")
			}),
		),
		(std::borrow::Cow::Borrowed("TERM_PROGRAM"), String::from("tern")),
	];
	let dl = doc.create(Tag::Dl);
	doc.append(sec, dl);
	ui!(patch doc, dl => <dl class="pf-dl tn-pf-facts"/>);
	for (k, v) in facts {
		let dt = doc.create(Tag::Dt);
		doc.append(dl, dt);
		ui!(patch doc, dt => <dt>{k}</dt>);
		let dd = doc.create(Tag::Dd);
		doc.append(dl, dd);
		ui!(patch doc, dd => <dd>{v}</dd>);
	}
}

/// Terminal › Security and Pasting: what programs may do with the
/// clipboard, links and notifications, and what pasting confirms (kitty's
/// `clipboard_control`, `allow_hyperlinks`, `filter_notification` and
/// `paste_actions`).
fn security(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let choices =
		[(Permission::Allow, "Allow"), (Permission::Ask, "Ask"), (Permission::Deny, "Never")];
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.security"));
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.programs_copy_to_the_clipboard"),
		&stencil_i18n::tr!("prefs.pages.vim_tmux_and_programs_over_ssh_copy"),
		&choices,
		|s| s.clipboard_write,
		|s, v| s.clipboard_write = v,
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.program_links"),
		&stencil_i18n::tr!("prefs.pages.osc_8_links_whose_text_need_not"),
		&choices,
		|s| s.hyperlinks,
		|s, v| s.hyperlinks = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.program_notifications"),
		&stencil_i18n::tr!("prefs.pages.programs_alerts_osc_9_99_and_777"),
		|s| s.notifications,
		|s, v| s.notifications = v,
	);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.pasting"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.confirm_risky_pastes"),
		&stencil_i18n::tr!("prefs.pages.ask_before_pasting_control_codes_or_line"),
		|s| s.paste.confirm,
		|s, v| s.paste.confirm = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.sanitize_control_codes"),
		&stencil_i18n::tr!("prefs.pages.control_codes_paste_as_visible_symbols_without"),
		|s| s.paste.replace_dangerous_control_codes,
		|s, v| s.paste.replace_dangerous_control_codes = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.paste_line_breaks_without_enter"),
		&stencil_i18n::tr!("prefs.pages.into_a_program_that_would_run_each"),
		|s| s.paste.replace_newline,
		|s, v| s.paste.replace_newline = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.confirm_large_pastes"),
		&stencil_i18n::tr!("prefs.pages.confirm_large_pastes_hint", kb = crate::paste::LARGE / 1024),
		|s| s.paste.confirm_if_large,
		|s, v| s.paste.confirm_if_large = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.quote_urls_at_the_prompt"),
		&stencil_i18n::tr!("prefs.pages.a_url_pasted_at_the_shell_prompt"),
		|s| s.paste.quote_urls_at_prompt,
		|s, v| s.paste.quote_urls_at_prompt = v,
	);
}

/// Sessions › Daemon's switch, named after where the system puts the icon.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn tray_switch(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	let (label, place) = if cfg!(target_os = "macos") {
		("prefs.pages.show_menu_bar", "prefs.pages.in_menu_bar")
	} else if cfg!(windows) {
		("prefs.pages.show_system_tray", "prefs.pages.in_system_tray")
	} else {
		("prefs.pages.show_system_tray", "prefs.pages.in_linux_tray")
	};
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!(label),
		&stencil_i18n::tr!("prefs.pages.tray_icon_hint", place = stencil_i18n::tr!(place)),
		|s| s.tray_icon,
		|s, v| s.tray_icon = v,
	);
}

/// Sessions: the daemon (whether it starts at login and shows its icon),
/// this window's sessions, launch.
pub fn sessions(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.daemon"));
	let (tone, icon, line) = if model.attached {
		("ok", Icon::Check, stencil_i18n::tr!("prefs.pages.running_sessions_outlive_this_window"))
	} else if model.ephemeral {
		("", Icon::Info, stencil_i18n::tr!("prefs.pages.off_in_headless_runs_programs_run_in"))
	} else {
		(
			"warn",
			Icon::Warn,
			stencil_i18n::tr!("prefs.pages.unavailable_programs_here_end_with_this_window"),
		)
	};
	let status = doc.create(Tag::Div);
	doc.append(sec, status);
	ui!(patch doc, status => <div class="pf-status"><i:{icon}/><span>{line}</span></div>);
	if !tone.is_empty() {
		doc.add_class(status, tone);
	}
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	login(doc, prefs, model, sec);
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	tray_switch(doc, prefs, model, sec);
	if let Some(socket) = crate::daemon::socket_path() {
		value(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.pages.socket"),
			&stencil_i18n::tr!("prefs.pages.where_windows_and_tern_whoami_in_a"),
			&socket.display().to_string(),
		);
	}

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.this_window"));
	let (sessions_count, tabs_count, blocks_count) = model.session_counts;
	let summary = stencil_i18n::tr!(
		"prefs.pages.window_summary",
		sessions = sessions_count,
		tabs = tabs_count,
		blocks = blocks_count
	);
	let ctl = actions(doc, prefs, sec, &stencil_i18n::tr!("prefs.pages.sessions"), &summary);
	let switch_btn = doc.create(Tag::Button);
	doc.append(ctl, switch_btn);
	ui!(patch doc, switch_btn =>
		<button class="btn sm" title={Command::SwitchSession.title()}
			on:click={|doc: &mut Document, _| crate::view::defer(doc, |app| Command::SwitchSession.run(app))}><i:layers/>{stencil_i18n::tr!("prefs.pages.switch_session")}</button>
	);
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.clicking_another_session_s_tab"),
		&stencil_i18n::tr!(
			"prefs.pages.cross_session_click_hint",
			shortcut = stencil_i18n::Arg::display(&key(Command::SwitchSession, "ctrl+cmd+k"))
		),
		&[
			(CrossSessionClick::Switch, &stencil_i18n::tr!("prefs.pages.switch")),
			(CrossSessionClick::Stay, &stencil_i18n::tr!("prefs.pages.stay")),
		],
		|s| s.cross_session_click,
		|s, v| s.cross_session_click = v,
	);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.at_launch"));
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.reconnect_to_remote_hosts"),
		&stencil_i18n::tr!(
			"prefs.pages.reconnect_hosts_hint",
			machine = hosts::this_machine().as_ref(),
		),
		|s| s.reconnect_hosts,
		|s, v| s.reconnect_hosts = v,
	);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.closing"));
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.confirm_before_closing"),
		&stencil_i18n::tr!("prefs.pages.closing_a_block_tab_or_session_ends"),
		&[
			(ConfirmClose::Never, &stencil_i18n::tr!("prefs.pages.never")),
			(ConfirmClose::RunningPrograms, &stencil_i18n::tr!("prefs.pages.running_programs")),
			(ConfirmClose::Always, &stencil_i18n::tr!("prefs.pages.always")),
		],
		|s| s.confirm_close,
		|s, v| s.confirm_close = v,
	);
	#[cfg(desktop)]
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.confirm_before_quitting"),
		&stencil_i18n::tr!("prefs.pages.confirm_before_quitting_hint"),
		|s| s.confirm_quit,
		|s, v| s.confirm_quit = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.close_empty_sessions"),
		&stencil_i18n::tr!("prefs.pages.a_session_closes_once_its_last_tab"),
		|s| s.close_empty_sessions,
		|s, v| s.close_empty_sessions = v,
	);
}

/// Advanced: rendering, `settings.json`, the configuration folder, omp's
/// folder.
pub fn advanced(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	rendering(doc, prefs, model);

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.settings_file"));
	let ctl = actions(
		doc,
		prefs,
		sec,
		"settings.json",
		&stencil_i18n::tr!("prefs.pages.the_settings_changed_from_their_defaults_as"),
	);
	let btns = doc.create(Tag::Div);
	doc.append(ctl, btns);
	ui!(patch doc, btns =>
		<div class="pf-btns">
			<button class="btn sm" title={Command::OpenConfig.title()}
				on:click={|doc: &mut Document, _| crate::view::defer(doc, |app| Command::OpenConfig.run(app))}><i:open/>{stencil_i18n::tr!("prefs.pages.open_settings_json")}</button>
			<button class="btn sm" title={Command::ReloadConfig.title()}
				on:click={|doc: &mut Document, _| crate::view::defer(doc, |app| Command::ReloadConfig.run(app))}><i:rewind/>{stencil_i18n::tr!("prefs.pages.reload")}</button>
		</div>
	);
	if let Some(dir) = settings::config_dir() {
		value(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.pages.configuration_folder"),
			&stencil_i18n::tr!("prefs.pages.settings_json_known_hosts_and_the_hosts"),
			&dir.display().to_string(),
		);
	}

	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.diagnostics"));
	// A device that runs no shells shares its log and writes no snapshot.
	let (logs, about) = if super::MOBILE {
		(
			stencil_i18n::tr!("core.commands.share_logs"),
			stencil_i18n::tr!("prefs.pages.tern_s_log_on_this_device_without"),
		)
	} else {
		(
			stencil_i18n::tr!("prefs.pages.open_logs"),
			stencil_i18n::tr!("prefs.pages.each_tern_process_s_log_a_snapshot"),
		)
	};
	// The command's own title names the app state, which mobile does not share.
	let title = if super::MOBILE {
		logs.to_string()
	} else {
		Command::OpenLogs.title()
	};
	let ctl = actions(doc, prefs, sec, &stencil_i18n::tr!("prefs.pages.logs_and_app_state"), &about);
	let btns = doc.create(Tag::Div);
	doc.append(ctl, btns);
	ui!(patch doc, btns =>
		<div class="pf-btns">
			<button class="btn sm" title={title}
				on:click={|doc: &mut Document, _| crate::view::defer(doc, |app| Command::OpenLogs.run(app))}><i:bug/>{logs}</button>
			<button class="btn sm" title={Command::OpenAppData.title()}
				on:click={|doc: &mut Document, _| crate::view::defer(doc, |app| Command::OpenAppData.run(app))}><i:database/>{stencil_i18n::tr!("prefs.pages.open_app_data")}</button>
		</div>
	);
	#[cfg(native)]
	if let Some(dir) = stencil_trace::log_dir() {
		value(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.pages.logs_folder"),
			&stencil_i18n::tr!("prefs.pages.stencil_log_sets_what_the_logs_record"),
			&dir.display().to_string(),
		);
	}
	#[cfg(desktop)]
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.send_crash_reports"),
		&stencil_i18n::tr!("prefs.pages.when_tern_crashes_send_the_error_recent"),
		|s| s.crash_reports,
		|s, v| s.crash_reports = v,
	);
	#[cfg(desktop)]
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.background_profiling"),
		&stencil_i18n::tr!("prefs.pages.background_profiling_detail"),
		|s| s.background_profiling,
		|s, v| s.background_profiling = v,
	);
	#[cfg(desktop)]
	if crate::background_profile::effective(model.settings.background_profiling) {
		digest_endpoint(doc, prefs, model, sec);
		super::secret::row(doc, prefs, model, sec, super::secret::Secret::DigestToken);
	}

	if let Some(dir) = crate::themes::folder() {
		value(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.pages.themes_folder"),
			&stencil_i18n::tr!("prefs.pages.css_themes_here_name_css_each_built"),
			&dir.display().to_string(),
		);
	}

	#[cfg(native)]
	if let Some(dir) = crate::syntaxes::folder() {
		value(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.pages.syntaxes_folder"),
			&stencil_i18n::tr!("prefs.pages.sublime_syntaxes_here_name_sublime_syntax_highlight"),
			&dir.display().to_string(),
		);
	}

	#[cfg(native)]
	omp_folder(doc, prefs, model, sec);
}

/// Advanced › Digest endpoint ([`settings::Settings::profile_digest_url`]):
/// a field marked while it holds something that is no `http(s)` URL.
#[cfg(desktop)]
fn digest_endpoint(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	use crate::background_profile::digest::endpoint;

	let label = tr!("prefs.pages.digest_endpoint");
	let ctl = row(doc, prefs, sec, &label, &tr!("prefs.pages.digest_endpoint_detail"));
	let input = doc.create(Tag::Input);
	doc.append(ctl, input);
	ui!(patch doc, input =>
		<input class="pf-in" placeholder="https://example.com/intake" autocomplete="off"
			spellcheck="false" aria-label={label.into_owned()}
			on:input={move |doc: &mut Document, ev: &mut Event| {
				let typed = doc.input_value(ev.current).trim().to_owned();
				doc.toggle_class(ev.current, "pf-db-bad", !typed.is_empty() && endpoint(&typed).is_none());
				super::with_model(doc, prefs, |m| m.settings.profile_digest_url = typed);
				kit::save_soon::<TernPrefsModel>(doc, prefs, At::Client);
			}}/>
	);
	let url = &model.settings.profile_digest_url;
	doc.set_input_value(input, url);
	doc.toggle_class(input, "pf-db-bad", !url.is_empty() && endpoint(url).is_none());
}

/// Advanced › omp folder ([`settings::Settings::omp_dir`]): a field with
/// the path picker's drop-down of folders, empty showing the folder omp's
/// environment selects. On Android, the shared storage access a folder
/// outside Tern's own needs.
#[cfg(native)]
fn omp_folder(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	use crate::view::git::pathpick;

	let value = model.settings.omp_dir.clone();
	let home = stencil_os::user::home();
	let automatic = crate::themes::Source::automatic();
	let placeholder = automatic
		.as_ref()
		.map_or_default(|s| pathpick::tilde(&s.dir, home.as_deref()));
	let profile = automatic.and_then(|s| s.profile).map_or_default(|name| {
		tr!("prefs.pages.omp_folder_profile", name = stencil_i18n::Arg::display(&name))
	});
	let android = if cfg!(target_os = "android") {
		tr!("prefs.pages.omp_folder_android")
	} else {
		std::borrow::Cow::Borrowed("")
	};
	let hint =
		tr!("prefs.pages.omp_folder_hint", profile = profile.as_str(), android = android.as_ref());
	let ctl = super::path_row(doc, prefs, sec, &stencil_i18n::tr!("prefs.pages.omp_folder"), &hint);
	crate::view::defer(doc, move |app| {
		if !app.ui.contains(ctl) {
			return;
		}
		let opts = pathpick::Opts {
			value:       &value,
			placeholder: &placeholder,
			kind:        pathpick::Kind::Dir,
			inline:      false,
			source:      crate::browse::Source::Local,
			on_change:   std::rc::Rc::new(move |app: &mut Tern, text: &str| {
				super::with_model(&mut app.ui, prefs, |m| {
					text.trim().clone_into(&mut m.settings.omp_dir);
				});
				stencil_kit::prefs::save_soon::<TernPrefsModel>(&mut app.ui, app.prefs.kit, At::Client);
			}),
		};
		super::mount_path(app, ctl, &opts);
	});

	#[cfg(target_os = "android")]
	{
		let granted = stencil_platform::android::storage::all_files_access();
		let ctl = actions(
			doc,
			prefs,
			sec,
			&stencil_i18n::tr!("prefs.pages.all_files_access"),
			&stencil_i18n::tr!("prefs.pages.lets_tern_read_an_omp_folder_in"),
		);
		if granted {
			let span = doc.create(Tag::Span);
			doc.append(ctl, span);
			ui!(patch doc, span => <span class="dim">{stencil_i18n::tr!("prefs.pages.allowed")}</span>);
		} else {
			let btns = doc.create(Tag::Div);
			doc.append(ctl, btns);
			ui!(patch doc, btns =>
				<div class="pf-btns">
					<button class="btn sm" on:click={|_: &mut Document, _| {
						stencil_platform::android::storage::request_all_files_access();
					}}><i:folder-open/>{stencil_i18n::tr!("prefs.pages.allow")}</button>
				</div>
			);
		}
	}
}

/// What "Drawing with" says when the CPU renderer was asked for but the
/// system has none: what to install on Linux.
#[cfg(target_os = "linux")]
fn cpu_missing_hint() -> std::borrow::Cow<'static, str> {
	stencil_i18n::tr!("prefs.pages.cpu_missing_linux")
}
/// What "Drawing with" says when the CPU renderer was asked for but the
/// system has none.
#[cfg(not(target_os = "linux"))]
fn cpu_missing_hint() -> std::borrow::Cow<'static, str> {
	stencil_i18n::tr!("prefs.pages.cpu_missing")
}

/// Rendering: what draws the windows from the next start (desktop; on
/// Android whether OpenGL ES does), the adapter the window draws with now
/// (warning when it fell back to a CPU
/// rasterizer, or when the CPU renderer asked for is missing) and the GPUs
/// that hung, then anti-aliasing, MSAA, frame rate, vsync and
/// frame queueing ([`settings::Settings::render_options`]), applied from the
/// next frame. Snapping text to pixels sits with the fonts
/// ([`super::appearance`]).
fn rendering(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.pages.rendering"));
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	renderer(doc, prefs, model, sec);
	#[cfg(target_os = "android")]
	switch(
		doc,
		prefs,
		model,
		sec,
		"OpenGL ES",
		&stencil_i18n::tr!("prefs.pages.draws_with_opengl_es_instead_of_vulkan"),
		|s| s.opengl,
		|s, v| s.opengl = v,
	);
	if let Some(gpu) = model.gpu.clone() {
		// The CPU renderer the Renderer setting chose is no fallback.
		let fallback = gpu.software && !gpu.cpu;
		if fallback {
			let status = doc.create(Tag::Div);
			doc.append(sec, status);
			ui!(patch doc, status =>
				<div class="pf-status warn"><i:warn/><span>{stencil_i18n::tr!("prefs.pages.software_rendering_no_usable_gpu_driver_so")}</span></div>
			);
		}
		if gpu.cpu_missing {
			let status = doc.create(Tag::Div);
			doc.append(sec, status);
			ui!(patch doc, status =>
				<div class="pf-status warn"><i:warn/><span>{stencil_i18n::tr!("prefs.pages.cpu_renderer_unavailable_no_software_renderer_is")}</span></div>
			);
		}
		let (hint, text) = if gpu.cpu_missing {
			(cpu_missing_hint(), gpu.to_string())
		} else if gpu.cpu {
			(
				stencil_i18n::tr!("prefs.pages.tern_draws_on_the_cpu_glass_blurs"),
				tr!("prefs.pages.cpu_renderer_device", gpu = stencil_i18n::Arg::display(&(gpu)),),
			)
		} else if fallback {
			(stencil_i18n::tr!("prefs.pages.glass_blurs_and_animation_cost_cpu_time"), gpu.to_string())
		} else {
			(stencil_i18n::tr!("prefs.pages.the_gpu_and_graphics_api_the_window"), gpu.to_string())
		};
		value(doc, prefs, sec, &stencil_i18n::tr!("prefs.pages.drawing_with"), &hint, &text);
	}
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	hung_gpus(doc, prefs, model, sec);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.anti_aliasing"),
		&stencil_i18n::tr!("prefs.pages.smooth_edges_on_shapes_borders_and_strokes"),
		|s| s.antialias,
		|s, v| s.antialias = v,
	);
	let labels =
		std::array::from_fn::<_, { Msaa::ALL.len() }, _>(|i| Msaa::ALL[i].localized_label());
	let levels =
		std::array::from_fn::<_, { Msaa::ALL.len() }, _>(|i| (Msaa::ALL[i], labels[i].as_ref()));
	segmented(
		doc,
		prefs,
		model,
		sec,
		"MSAA",
		&stencil_i18n::tr!("prefs.pages.shades_every_edge_at_several_samples_per"),
		&levels,
		|s| s.msaa,
		|s, v| s.msaa = v,
	);
	let labels = std::array::from_fn::<_, { FrameRate::ALL.len() }, _>(|i| {
		FrameRate::ALL[i].localized_label()
	});
	let rates = std::array::from_fn::<_, { FrameRate::ALL.len() }, _>(|i| {
		(FrameRate::ALL[i], labels[i].as_ref())
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.frame_rate"),
		&stencil_i18n::tr!("prefs.pages.most_frames_a_second_tern_draws_lower"),
		&rates,
		|s| s.frame_rate,
		|s, v| s.frame_rate = v,
	);
	// macOS windows present through surfaces the window server shows at its
	// own refresh: neither setting applies there.
	#[cfg(not(target_os = "macos"))]
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.vsync"),
		&stencil_i18n::tr!("prefs.pages.frames_wait_for_the_display_s_refresh"),
		|s| s.sync_to_display,
		|s, v| s.sync_to_display = v,
	);
	#[cfg(not(target_os = "macos"))]
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.frames_queued"),
		&stencil_i18n::tr!("prefs.pages.frames_the_gpu_may_prepare_ahead_of"),
		&[(1, "1"), (2, "2"), (3, "3")],
		|s| s.frames_queued,
		|s, v| s.frames_queued = v,
	);
}

/// The Renderer choice (no CPU renderer on macOS), and once it changed, a
/// Restart button to apply it.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn renderer(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.pages.renderer"),
		&stencil_i18n::tr!("prefs.pages.what_draws_tern_s_windows_automatic_uses"),
		&[
			(Renderer::Auto, &stencil_i18n::tr!("prefs.pages.automatic")),
			(Renderer::Gpu, "GPU"),
			(Renderer::Integrated, &stencil_i18n::tr!("prefs.pages.integrated_gpu")),
			#[cfg(not(target_os = "macos"))]
			(Renderer::Cpu, "CPU"),
		],
		|s| s.renderer,
		|s, v| s.renderer = v,
	);
	if !model.restart_pending {
		return;
	}
	let ctl = actions(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!("prefs.pages.restart_to_switch_renderers"),
		&stencil_i18n::tr!("prefs.pages.tern_draws_with_the_new_renderer_once"),
	);
	let btns = doc.create(Tag::Div);
	doc.append(ctl, btns);
	ui!(patch doc, btns =>
		<div class="pf-btns">
			<button class="btn sm" title={Command::RestartTern.title()}
				on:click={|doc: &mut Document, _| crate::view::defer(doc, |app| Command::RestartTern.run(app))}><i:repeat/>{stencil_i18n::tr!("prefs.pages.restart_tern")}</button>
		</div>
	);
}

/// The GPUs that stopped responding while Tern drew, with a button to
/// forget them ([`hangs`]).
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn hung_gpus(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, sec: NodeId) {
	let hung = &model.hung_gpus;
	if hung.is_empty() {
		return;
	}
	let them = if hung.len() == 1 { "it" } else { "them" };
	let hint = format!(
		"{} stopped responding while Tern drew, so Automatic draws without {them}. Forget {them} to \
		 try again from the next start.",
		hung.join(", "),
	);
	let ctl = actions(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!("prefs.pages.graphics_cards_that_stopped_responding"),
		&hint,
	);
	let btns = doc.create(Tag::Div);
	doc.append(ctl, btns);
	ui!(patch doc, btns =>
		<div class="pf-btns">
			<button class="btn sm" title={stencil_i18n::tr!("prefs.pages.forget_the_graphics_cards_that_stopped_responding")}
				on:click={|doc: &mut Document, _| crate::view::defer(doc, hangs::forget)}><i:trash/>{stencil_i18n::tr!("prefs.pages.forget")}</button>
		</div>
	);
}

/// A stacked row showing `text`, selectable, with a Copy button.
fn value(doc: &mut Document, prefs: kit::Prefs, sec: NodeId, label: &str, hint: &str, text: &str) {
	let ctl = row(doc, prefs, sec, label, hint);
	stack(doc, ctl);
	let (copied, name) = (
		text.to_owned(),
		tr!("prefs.pages.copy_value", label = stencil_i18n::Arg::display(&(label)),),
	);
	let val = doc.create(Tag::Div);
	doc.append(ctl, val);
	ui!(patch doc, val =>
		<div class="tn-pf-val">
			<span title={text.to_owned()}>{text.to_owned()}</span>
			<button class="icon-btn" title={name.clone()} aria-label={name}
				on:click={move |doc: &mut Document, _| {
					let copied = copied.clone();
					crate::view::defer(doc, move |app| copy(app, &copied));
				}}><i:copy/></button>
		</div>
	);
}

/// Puts `text` on the clipboard and says so.
pub(super) fn copy(app: &mut Tern, text: &str) {
	app.session.out.copy(text.to_owned());
	stencil_kit::toast(&mut app.ui, &stencil_i18n::tr!("prefs.pages.copied"), text);
	app.render();
}

#[cfg(test)]
mod tests {
	use stencil_ui::InputEvent;

	use super::*;
	use crate::{session::Session, settings::Settings, view::prefs};

	/// The proxy waits for ↵ or the field's end (the page closing over it
	/// included), and a text that is none leaves the one there was.
	#[test]
	fn a_typed_proxy_applies_once_done_and_only_when_it_reads() {
		if !stencil_platform::webview_proxies() {
			return;
		}
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		prefs::open(&mut app, Some(prefs::Page::General));
		app.render();
		app.drain_deferred();
		let fields = app
			.ui
			.query_all("input[aria-label='Proxy']")
			.expect("a selector");
		let &[field] = &fields[..] else {
			panic!("one Proxy field, not {}", fields.len());
		};
		let saved = |app: &Tern| {
			app.session
				.settings
				.browser_proxy
				.as_ref()
				.map(ToString::to_string)
		};
		let write = |app: &mut Tern, text: &str| {
			app.ui.focus(field);
			app.ui.set_input_value(field, "");
			app.ui.handle_input(InputEvent::Text(text.to_owned()));
			app.drain_deferred();
		};
		write(&mut app, "127.0.0.1:7890");
		assert_eq!(saved(&app), None, "still typing");
		app.ui.handle_input(InputEvent::KeyDown {
			key:      Key::Enter,
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Default::default(),
		});
		app.drain_deferred();
		assert_eq!(saved(&app).as_deref(), Some("http://127.0.0.1:7890"));
		write(&mut app, "socks4://127.0.0.1:1080");
		app.ui.blur();
		app.drain_deferred();
		assert_eq!(saved(&app).as_deref(), Some("http://127.0.0.1:7890"), "no proxy it takes");
		write(&mut app, "");
		prefs::close(&mut app);
		assert_eq!(saved(&app), None, "cleared as the page closed");
	}
}
