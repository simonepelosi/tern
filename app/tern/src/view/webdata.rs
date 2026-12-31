//! Browser blocks' website data profiles in the window: the profile chip in
//! each block's address bar and its menu, and the profiles the user makes.
//!
//! The chip names the block's store ([`chip_label`]: "Shared", its
//! repository's folder, its session's name, a profile's name, "Private",
//! or a script's store's raw name); a press opens the menu at it
//! ([`menu`]): Shared · the repository (when the block is in one) · the
//! block's session · each profile the user made · Agents (the store agents'
//! pages keep their data in, when that is their own) · Private, the block's one
//! checked; New profile… asks for a name ([`super::menus::new_profile`]),
//! adds it and moves the block there; Clear website data… (not for
//! Private) asks first ([`super::ask::clear_web_data`]), then erases the
//! store, and every page keeping its data there reloads. Picking another
//! store moves the block's page there in every window: the page loads
//! again in it. Settings › General › Browser picks the store new blocks
//! and agents' pages start in and deletes profiles ([`delete_profile`]).
//!
//! Only macOS, Linux and Android keep pages in stores of their choosing
//! ([`STORES`]); elsewhere the chip stays hidden.

use stencil_i18n::tr;
use stencil_kit::MenuItem;
use stencil_ui::NodeId;
use stencil_webview::{WebDocument as _, WebProfile};
use tern_icons::Icon;

use super::{Tern, ask, menus};
use crate::{
	session::{
		Session,
		hosts::host_of,
		webdata::{AGENT, Store, profile_name},
	},
	settings::BrowserData,
};

/// Whether this build's browser blocks keep their pages in website data
/// stores of their choosing (the chip, its menu, Settings › General ›
/// Browser).
pub const STORES: bool = cfg!(any(target_os = "macos", target_os = "linux", target_os = "android"));

/// What browser block `id`'s profile chip says; `None` hides it (a build
/// without stores, the peek's page, no browser block).
pub fn chip_label(session: &Session, id: u64) -> Option<String> {
	if !STORES || id == super::quicklook::BLOCK {
		return None;
	}
	session
		.page_store(id)
		.map(|store| session.store_label(&store))
}

/// The stores browser block `id`'s menu offers, in order: Shared, its
/// repository (on this machine only when its directory is in one), its
/// session, the profiles the user made, the agents' own (while agents'
/// pages start there and no profile of the user's is so named), the store
/// it keeps a script's name in, Private.
fn choices(session: &Session, id: u64, current: &Store) -> Vec<Store> {
	let mut stores = vec![Store::Shared];
	if let Some(pane) = session.pane(id) {
		let folder = session.folder_store(&pane.dir.path, host_of(id));
		let in_repo = match &folder {
			Store::Repository { host: None, root } => root.join(".git").exists(),
			_ => true,
		};
		if in_repo {
			stores.push(folder);
		}
	}
	let space = session
		.pane_space(id)
		.and_then(|s| session.space_of(s))
		.unwrap_or_else(|| session.current_space());
	stores.push(Store::Session(space.key.clone()));
	stores.extend(
		session
			.settings
			.browser_profiles
			.iter()
			.cloned()
			.map(Store::Named),
	);
	let settings = &session.settings;
	if settings.browser_agent_data.is_none() && !settings.browser_profiles.iter().any(|n| n == AGENT)
	{
		stores.push(Store::Agent);
	}
	if !stores.contains(current) && *current != Store::Private {
		stores.push(current.clone());
	}
	stores.push(Store::Private);
	stores
}

/// The icon of `store`'s row in the menu.
const fn icon(store: &Store) -> Icon {
	match store {
		Store::Shared => Icon::Globe,
		Store::Repository { .. } => Icon::Folder,
		Store::Session(_) => Icon::Layers,
		Store::Named(_) | Store::Other(_) => Icon::User,
		Store::Agent => Icon::Sparkle,
		Store::Private => Icon::EyeOff,
	}
}

/// What `store`'s row says beside its name, if anything.
const fn kind(store: &Store) -> &'static str {
	match store {
		Store::Repository { .. } => "Repository",
		Store::Session(_) => "Session",
		Store::Other(_) => "Script",
		Store::Shared | Store::Named(_) | Store::Agent | Store::Private => "",
	}
}

/// Opens browser block `id`'s profile menu under its chip `chip`.
pub fn menu(app: &mut Tern, id: u64, chip: NodeId) {
	if !STORES {
		return;
	}
	let Some(current) = app.session.page_store(id) else {
		return;
	};
	let mut items: Vec<MenuItem> = Vec::new();
	for store in choices(&app.session, id, &current) {
		if store == Store::Private {
			items.push(MenuItem::separator());
		}
		let mut item = MenuItem::new(app.session.store_label(&store))
			.lead(icon(&store))
			.radio(store == current);
		let sub = kind(&store);
		if !sub.is_empty() {
			item = item.sub(sub);
		}
		let profile = store.profile();
		items.push(item.on_click(move |doc| {
			let profile = profile.clone();
			super::defer(doc, move |app| switch(app, id, profile));
		}));
	}
	items.push(MenuItem::separator());
	items.push(
		MenuItem::new(tr!("stage.webdata.new_profile"))
			.lead(Icon::Plus)
			.on_click(move |doc| super::defer(doc, move |app| menus::new_profile(app, id, chip))),
	);
	if current != Store::Private {
		let (profile, label) = (current.profile(), app.session.store_label(&current));
		items.push(
			MenuItem::new(tr!("stage.webdata.clear_website_data"))
				.lead(Icon::Trash)
				.danger()
				.on_click(move |doc| {
					let (profile, label) = (profile.clone(), label.clone());
					super::defer(doc, move |app| ask::clear_web_data(app, profile, &label));
				}),
		);
	}
	menus::toggle_below(app, chip, items);
}

/// Moves browser block `id`'s page to `profile`'s store: every window's
/// web view of it is made again there, loading its address afresh.
pub fn switch(app: &mut Tern, id: u64, profile: WebProfile) {
	if app.session.set_page_profile(id, profile) {
		tracing::debug!(id, "browser block moved to another website data store");
		app.render();
	}
}

/// Makes the profile the user named `input` (or picks it, when it exists)
/// and moves browser block `id` there; a blank name does nothing, one
/// holding `:` says it cannot be a name in a toast.
pub fn new_profile(app: &mut Tern, id: u64, input: &str) {
	if input.trim().is_empty() {
		return;
	}
	let Some(name) = profile_name(input) else {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Error,
			&tr!("stage.webdata.not_a_profile_name"),
			&tr!("stage.webdata.profile_names_can_t_hold"),
		);
		return;
	};
	let profiles = &mut app.session.settings.browser_profiles;
	if !profiles.contains(&name) {
		profiles.push(name.clone());
		save(app);
	}
	switch(app, id, WebProfile::Named(name));
}

/// Deletes the profile the user made named `name`: its website data is
/// erased and it leaves the list; blocks still keeping their pages there
/// keep the name. New blocks that started there start in the shared store
/// again, agents' pages in their own.
pub fn delete_profile(app: &mut Tern, name: &str) {
	app.ui.clear_web_data(&WebProfile::Named(name.to_owned()));
	let settings = &mut app.session.settings;
	settings.browser_profiles.retain(|n| n != name);
	let deleted = |data: &BrowserData| matches!(data, BrowserData::Profile(n) if n == name);
	if deleted(&settings.browser_data) {
		settings.browser_data = BrowserData::Shared;
	}
	if settings.browser_agent_data.as_ref().is_some_and(deleted) {
		settings.browser_agent_data = None;
	}
	save(app);
}

/// Saves the settings and rebuilds Settings' page, which lists the
/// profiles.
fn save(app: &mut Tern) {
	app.session.save_settings();
	super::prefs::refresh(app);
	app.render();
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{session::file::Where, settings::Settings};

	fn app() -> Tern {
		let settings = Settings { shell: String::from("/bin/sh"), ..Default::default() };
		Tern::new(Session::new(settings, std::env::temp_dir(), true))
	}

	#[test]
	fn a_page_opening_a_window_opens_it_in_its_own_store() {
		let mut app = app();
		let opener = app.session.new_browser("https://example.com/", Where::Tab);
		for profile in [WebProfile::Private, WebProfile::Named(String::from("Work"))] {
			switch(&mut app, opener, profile.clone());
			crate::view::browser::new_window(&mut app, opener, 0, "https://example.com/popup");
			let popup = app.session.focus_id().expect("the popup takes focus");
			assert_ne!(popup, opener);
			let page = app
				.session
				.pane(popup)
				.and_then(|p| p.page())
				.expect("a browser block");
			assert_eq!(page.url, "https://example.com/popup");
			assert_eq!(page.profile, profile);
		}
	}

	#[test]
	fn new_blocks_start_where_the_setting_says_and_the_chip_names_it() {
		let mut app = app();
		let shared = app.session.new_browser("", Where::Tab);
		assert_eq!(
			app.session
				.pane(shared)
				.and_then(|p| p.page())
				.map(|p| &p.profile),
			Some(&WebProfile::Default)
		);
		app.session.settings.browser_data = crate::settings::BrowserData::Session;
		let mine = app.session.new_browser("", Where::Tab);
		let key = app.session.current_space().key.clone();
		assert_eq!(app.session.page_store(mine), Some(Store::Session(key)));
		if STORES {
			let name = app.session.current_space().name.clone();
			assert_eq!(chip_label(&app.session, mine), Some(name));
			assert_eq!(chip_label(&app.session, shared).as_deref(), Some("Shared"));
		}
		new_profile(&mut app, mine, "  Work ");
		assert_eq!(app.session.settings.browser_profiles, ["Work"]);
		assert_eq!(app.session.page_store(mine), Some(Store::Named(String::from("Work"))));
		new_profile(&mut app, mine, "a:b");
		assert_eq!(app.session.settings.browser_profiles, ["Work"], "a bad name adds none");
		app.session.settings.browser_data = BrowserData::Profile(String::from("Work"));
		let work = app.session.new_browser("", Where::Tab);
		assert_eq!(app.session.page_store(work), Some(Store::Named(String::from("Work"))));
		app.session.settings.browser_agent_data = Some(BrowserData::Profile(String::from("Work")));
		assert_eq!(app.session.agent_page_profile(work), WebProfile::Named("Work".into()));
		// Deleting the profile sends new blocks back to the shared store and
		// agents' pages to their own.
		delete_profile(&mut app, "Work");
		assert_eq!(app.session.settings.browser_data, BrowserData::Shared);
		assert_eq!(app.session.settings.browser_agent_data, None);
		assert_eq!(app.session.agent_page_profile(work), WebProfile::Named(AGENT.into()));
	}

	#[test]
	fn the_agents_store_is_offered_while_agents_pages_start_there() {
		let mut app = app();
		let id = app.session.new_browser("", Where::Tab);
		let offered = |app: &Tern| choices(&app.session, id, &Store::Shared).contains(&Store::Agent);
		assert!(offered(&app));
		app.session.settings.browser_agent_data = Some(BrowserData::Shared);
		assert!(!offered(&app), "agents' pages keep their data elsewhere");
		app.session.settings.browser_agent_data = None;
		app.session
			.settings
			.browser_profiles
			.push(String::from(AGENT));
		assert!(!offered(&app), "the user's own profile named so stands for it");
	}
}
