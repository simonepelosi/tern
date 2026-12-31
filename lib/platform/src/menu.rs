//! Native menus, described once and built by each host.
//!
//! They cover a window's menu bar ([`Host::set_menu`](crate::Host::set_menu)),
//! context menus
//! ([`Host::popup_menu`](crate::Host::popup_menu)), the Dock menu
//! ([`Host::set_dock_menu`](crate::Host::set_dock_menu)) and tray icons
//! ([`Host::set_tray`](crate::Host::set_tray)) — Electron's `Menu`,
//! `MenuItem`, `app.dock.setMenu` and `Tray`.
//!
//! A [`Menu`] is plain data. Choosing an [`Action`] (by pointer, keyboard
//! navigation or its [`Accelerator`]) delivers
//! [`Event::Menu`](crate::Event::Menu) with the action's id to the window
//! that installed the menu; [`Role`] items are performed by the host itself
//! (Edit roles arrive as [`Event::Command`](crate::Event::Command)). State
//! lives in the app: to toggle a check mark or disable an item, install the
//! menu again.
//!
//! ```
//! use stencil_platform::{Action, Menu, Role, Submenu};
//! let bar = Menu::new()
//! 	.item(Submenu::app_menu(
//! 		Menu::new().item(Action::new("prefs", "Settings…").keys("CmdOrCtrl+,")),
//! 	))
//! 	.submenu("&File", Menu::new().item(Action::new("open", "&Open…").keys("CmdOrCtrl+O")))
//! 	.item(Submenu::edit_menu())
//! 	.submenu(
//! 		"&View",
//! 		Menu::new()
//! 			.item(Action::new("wrap", "&Wrap Lines").checked(true))
//! 			.separator()
//! 			.role(Role::ToggleFullScreen),
//! 	)
//! 	.item(Submenu::window_menu());
//! assert!(bar.action("wrap").is_some());
//! ```
//!
//! Labels may mark a Windows access key with `&` (`&File`; `&&` is a
//! literal `&`); other hosts drop the marks.
//!
//! Each host builds a menu from its [`resolve`]d rows ([`Entry`]); so does
//! `stencil-window` for the context menus it draws in the document on Linux,
//! where Wayland has no native ones.

use stencil_i18n::tr;

#[cfg(feature = "share")]
use crate::ShareMenu;
use crate::{Accelerator, Image, Key, Keymap, Modifiers};

/// A list of menu rows: a menu bar (its rows are [`Submenu`]s), a submenu,
/// a context, Dock or tray menu.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Menu {
	/// Rows in order.
	pub items: Vec<MenuItem>,
}

/// One menu row.
///
/// Its variants depend on the crate's features (`share`), so other crates
/// match it with a wildcard arm.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum MenuItem {
	/// A command the app handles.
	Action(Action),
	/// A nested menu.
	Submenu(Submenu),
	/// A standard command the host performs.
	Role(RoleItem),
	/// A separator line.
	Separator,
	/// A non-interactive section title (macOS 14 section headers; a disabled
	/// row elsewhere).
	Header(String),
	/// Shares data: a submenu of sharing services on macOS, one row opening
	/// the system share UI elsewhere (Electron's `shareMenu` role). The
	/// outcome arrives as [`Event::ShareFinished`](crate::Event::ShareFinished).
	#[cfg(feature = "share")]
	Share(ShareMenu),
}

/// A command the app handles: choosing it delivers
/// [`Event::Menu`](crate::Event::Menu) with [`id`](Self::id).
#[derive(Clone, Debug, PartialEq)]
pub struct Action {
	/// What [`Event::Menu`](crate::Event::Menu) reports; unique within the
	/// menus a window installs.
	pub id:          String,
	/// The row's text (`&` marks a Windows access key).
	pub label:       String,
	/// Keyboard shortcut, shown in the row and active while the menu is
	/// installed.
	pub accelerator: Option<Accelerator>,
	/// Whether the item can be chosen (a disabled item's accelerator is
	/// inactive too).
	pub enabled:     bool,
	/// A check mark or radio dot.
	pub check:       Option<Check>,
	/// Secondary text under the label (macOS 14.4 and the web).
	pub sublabel:    Option<String>,
	/// Hover help (macOS and the web).
	pub tooltip:     Option<String>,
	/// Leading icon.
	pub icon:        Option<Image>,
}

/// The state mark of an [`Action`]. Both show a check mark on macOS
/// (AppKit's radio-group convention); Windows and the web draw a dot for
/// radio items.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
	/// An independent on/off item.
	Box(bool),
	/// One of a group of mutually exclusive items (the app keeps exactly one
	/// on).
	Radio(bool),
}

impl Check {
	/// Whether the mark is shown.
	pub const fn is_on(self) -> bool {
		match self {
			Self::Box(on) | Self::Radio(on) => on,
		}
	}
}

/// A nested menu.
#[derive(Clone, Debug, PartialEq)]
pub struct Submenu {
	/// The row's (or menu bar title's) text; ignored for
	/// [`SubmenuKind::App`] on macOS, which shows the app name.
	pub label:   String,
	/// Its rows.
	pub menu:    Menu,
	/// Whether it opens.
	pub enabled: bool,
	/// What the host adds to it.
	pub kind:    SubmenuKind,
}

/// What a host does with a [`Submenu`] beyond its rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubmenuKind {
	/// Nothing.
	#[default]
	Plain,
	/// The application menu: first in the menu bar, titled with the app
	/// name.
	App,
	/// The Window menu: macOS lists the open windows in it.
	Window,
	/// The Help menu: macOS adds its search field.
	Help,
}

/// A standard command the host performs, with its platform label and
/// shortcut; [`RoleItem`] overrides them. Hosts leave out roles their
/// platform lacks (see each variant).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
	/// The standard About panel (macOS) or an About box (Windows).
	About,
	/// The Services submenu (macOS).
	Services,
	/// Hide the app, ⌘H (macOS).
	Hide,
	/// Hide other apps, ⌥⌘H (macOS).
	HideOthers,
	/// Show all apps (macOS).
	ShowAll,
	/// Quit the app: ⌘Q on macOS, `Exit` on Windows.
	Quit,
	/// Undo ([`EditCommand::Undo`](crate::EditCommand::Undo)).
	Undo,
	/// Redo: ⇧⌘Z, Ctrl+Y on PCs.
	Redo,
	/// Cut.
	Cut,
	/// Copy.
	Copy,
	/// Paste (not on the web, which can only read the clipboard in a paste
	/// event).
	Paste,
	/// Select all.
	SelectAll,
	/// Minimize the window (macOS, Windows).
	Minimize,
	/// Zoom the window (macOS).
	Zoom,
	/// Close the window (macOS, Windows).
	Close,
	/// Bring all windows to front (macOS).
	BringAllToFront,
	/// Enter or leave full screen: ⌃⌘F on macOS, F11 on Windows.
	ToggleFullScreen,
}

/// A [`Role`] row with its label or shortcut overridden.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleItem {
	/// The command.
	pub role:        Role,
	/// Replaces the platform label.
	pub label:       Option<String>,
	/// Replaces the platform shortcut.
	pub accelerator: Option<Accelerator>,
}

/// A tray icon (macOS status item, Windows notification-area icon, Linux
/// `StatusNotifierItem` as KDE Plasma's system tray shows).
///
/// With a [`menu`](Self::menu), clicking the icon opens it (on Windows and
/// Linux the right button does; the left one still delivers
/// [`Event::TrayClick`](crate::Event::TrayClick)); without one, clicks
/// arrive as [`Event::TrayClick`](crate::Event::TrayClick).
#[cfg(feature = "tray")]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tray {
	/// The icon (a template image fits the menu bar and taskbar themes);
	/// Windows shows the application icon without one.
	pub icon:    Option<Image>,
	/// Text next to the icon (macOS).
	pub title:   Option<String>,
	/// Hover text (Windows and Linux); on macOS only what `VoiceOver` calls
	/// the icon.
	pub tooltip: Option<String>,
	/// The icon's menu.
	pub menu:    Option<Menu>,
}

impl Menu {
	/// An empty menu.
	pub const fn new() -> Self {
		Self { items: Vec::new() }
	}

	/// Appends a row.
	pub fn item(mut self, item: impl Into<MenuItem>) -> Self {
		self.items.push(item.into());
		self
	}

	/// Appends a separator.
	pub fn separator(self) -> Self {
		self.item(MenuItem::Separator)
	}

	/// Appends a section title.
	pub fn header(self, label: impl Into<String>) -> Self {
		self.item(MenuItem::Header(label.into()))
	}

	/// Appends a plain submenu.
	pub fn submenu(self, label: impl Into<String>, menu: Self) -> Self {
		self.item(Submenu::new(label, menu))
	}

	/// Appends a [`Role`] row with its platform label and shortcut.
	pub fn role(self, role: Role) -> Self {
		self.item(role)
	}

	/// The menu bar a macOS window shows until one is installed, and
	/// Electron's default menu: the app menu, File (Close), Edit, View (full
	/// screen) and Window.
	pub fn standard() -> Self {
		Self::new()
			.item(Submenu::app_menu(Self::new()))
			.submenu(tr!("menu.file"), Self::new().role(Role::Close))
			.item(Submenu::edit_menu())
			.submenu(tr!("menu.view"), Self::new().role(Role::ToggleFullScreen))
			.item(Submenu::window_menu())
	}

	/// The enabled [`Action`] `id` reachable through enabled submenus: what a
	/// user could choose.
	pub fn action(&self, id: &str) -> Option<&Action> {
		self.items.iter().find_map(|item| match item {
			MenuItem::Action(action) if action.id == id && action.enabled => Some(action),
			MenuItem::Submenu(sub) if sub.enabled => sub.menu.action(id),
			_ => None,
		})
	}
}

impl Action {
	/// An enabled, unchecked item without a shortcut.
	pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
		Self {
			id:          id.into(),
			label:       label.into(),
			accelerator: None,
			enabled:     true,
			check:       None,
			sublabel:    None,
			tooltip:     None,
			icon:        None,
		}
	}

	/// Sets the shortcut from Electron's syntax (`CmdOrCtrl+Shift+N`).
	///
	/// # Panics
	/// `keys` is not a valid [`Accelerator`] (a typo in a literal).
	pub fn keys(self, keys: &str) -> Self {
		let accelerator = keys
			.parse()
			.unwrap_or_else(|err| panic!("menu item `{}`: `{keys}`: {err}", self.id));
		self.accelerator(accelerator)
	}

	/// Sets the shortcut.
	pub const fn accelerator(mut self, accelerator: Accelerator) -> Self {
		self.accelerator = Some(accelerator);
		self
	}

	/// Enables or disables the item.
	pub const fn enabled(mut self, enabled: bool) -> Self {
		self.enabled = enabled;
		self
	}

	/// Makes it a checkbox item, on or off.
	pub const fn checked(mut self, on: bool) -> Self {
		self.check = Some(Check::Box(on));
		self
	}

	/// Makes it a radio item, on or off.
	pub const fn radio(mut self, on: bool) -> Self {
		self.check = Some(Check::Radio(on));
		self
	}

	/// Sets the secondary text.
	pub fn sublabel(mut self, text: impl Into<String>) -> Self {
		self.sublabel = Some(text.into());
		self
	}

	/// Sets the hover help.
	pub fn tooltip(mut self, text: impl Into<String>) -> Self {
		self.tooltip = Some(text.into());
		self
	}

	/// Sets the leading icon.
	pub fn icon(mut self, icon: Image) -> Self {
		self.icon = Some(icon);
		self
	}
}

impl Submenu {
	/// An enabled plain submenu.
	pub fn new(label: impl Into<String>, menu: Menu) -> Self {
		Self { label: label.into(), menu, enabled: true, kind: SubmenuKind::Plain }
	}

	/// Enables or disables it.
	pub const fn enabled(mut self, enabled: bool) -> Self {
		self.enabled = enabled;
		self
	}

	/// Sets what the host adds to it.
	pub const fn kind(mut self, kind: SubmenuKind) -> Self {
		self.kind = kind;
		self
	}

	/// The application menu (Electron's `appMenu`) with `middle` (Settings…
	/// and the like) after About: About · `middle` · Services · Hide, Hide
	/// Others, Show All · Quit. Windows keeps About and Exit.
	pub fn app_menu(middle: Menu) -> Self {
		let mut menu = Menu::new().role(Role::About).separator();
		if !middle.items.is_empty() {
			menu.items.extend(middle.items);
			menu = menu.separator();
		}
		let menu = menu
			.role(Role::Services)
			.separator()
			.role(Role::Hide)
			.role(Role::HideOthers)
			.role(Role::ShowAll)
			.separator()
			.role(Role::Quit);
		Self::new("", menu).kind(SubmenuKind::App)
	}

	/// The standard Edit menu (Electron's `editMenu`): Undo, Redo · Cut,
	/// Copy, Paste, Select All.
	pub fn edit_menu() -> Self {
		let menu = Menu::new()
			.role(Role::Undo)
			.role(Role::Redo)
			.separator()
			.role(Role::Cut)
			.role(Role::Copy)
			.role(Role::Paste)
			.role(Role::SelectAll);
		Self::new(tr!("menu.edit"), menu)
	}

	/// The standard Window menu (Electron's `windowMenu`): Minimize, Zoom ·
	/// Bring All to Front, plus the window list on macOS.
	pub fn window_menu() -> Self {
		let menu = Menu::new()
			.role(Role::Minimize)
			.role(Role::Zoom)
			.separator()
			.role(Role::BringAllToFront);
		Self::new(tr!("menu.window"), menu).kind(SubmenuKind::Window)
	}
}

impl RoleItem {
	/// `role` with its platform label and shortcut.
	pub const fn new(role: Role) -> Self {
		Self { role, label: None, accelerator: None }
	}

	/// Replaces the label.
	pub fn label(mut self, label: impl Into<String>) -> Self {
		self.label = Some(label.into());
		self
	}

	/// Replaces the shortcut, in Electron's syntax.
	///
	/// # Panics
	/// `keys` is not a valid [`Accelerator`].
	pub fn keys(mut self, keys: &str) -> Self {
		let accelerator = keys
			.parse()
			.unwrap_or_else(|err| panic!("{:?} menu item: `{keys}`: {err}", self.role));
		self.accelerator = Some(accelerator);
		self
	}
}

impl From<Action> for MenuItem {
	fn from(action: Action) -> Self {
		Self::Action(action)
	}
}

impl From<Submenu> for MenuItem {
	fn from(submenu: Submenu) -> Self {
		Self::Submenu(submenu)
	}
}

impl From<RoleItem> for MenuItem {
	fn from(role: RoleItem) -> Self {
		Self::Role(role)
	}
}

impl From<Role> for MenuItem {
	fn from(role: Role) -> Self {
		Self::Role(RoleItem::new(role))
	}
}

// ------------------------------------------------------------- resolution

/// The host a menu is resolved for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
	/// AppKit.
	Mac,
	/// Win32.
	Windows,
	/// Wayland: no menu bar is shown, accelerators apply, and context menus
	/// are drawn by the app.
	Linux,
	/// A browser, with the page's keyboard convention.
	Web(Keymap),
}

impl Target {
	/// The keyboard convention of the target.
	pub const fn keymap(self) -> Keymap {
		match self {
			Self::Mac => Keymap::Apple,
			Self::Windows | Self::Linux => Keymap::Pc,
			Self::Web(keymap) => keymap,
		}
	}
}

/// A resolved row: what a host builds.
///
/// Its variants depend on the crate's features (`share`), so other crates
/// match it with a wildcard arm.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Entry {
	/// A choosable item.
	Item(Item),
	/// A submenu.
	Branch(Branch),
	/// A separator (never first, last or doubled).
	Separator,
	/// A section title.
	Header(String),
	/// A share row ([`MenuItem::Share`]) with its label resolved.
	#[cfg(feature = "share")]
	Share(ShareMenu),
}

/// A resolved submenu.
#[derive(Clone, Debug, PartialEq)]
pub struct Branch {
	/// Title (the app name for [`BranchKind::App`] off macOS).
	pub label:   String,
	/// Whether it opens.
	pub enabled: bool,
	/// What the host adds.
	pub kind:    BranchKind,
	/// Rows.
	pub entries: Vec<Entry>,
}

/// A resolved submenu's host additions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchKind {
	/// None.
	Plain,
	/// The application menu.
	App,
	/// The window list (macOS `windowsMenu`).
	Window,
	/// The help search (macOS `helpMenu`).
	Help,
	/// The Services list (macOS `servicesMenu`), filled by AppKit.
	Services,
}

/// What choosing an [`Item`] does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
	/// Deliver [`Event::Menu`](crate::Event::Menu) with the id.
	Id(String),
	/// Perform the role.
	Role(Role),
}

/// A resolved choosable row.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
	/// What choosing it does.
	pub command:     Command,
	/// Text (access-key marks kept on Windows only).
	pub label:       String,
	/// Shortcut.
	pub accelerator: Option<Accelerator>,
	/// Choosable.
	pub enabled:     bool,
	/// State mark.
	pub check:       Option<Check>,
	/// Secondary text.
	pub sublabel:    Option<String>,
	/// Hover help.
	pub tooltip:     Option<String>,
	/// Leading icon.
	pub icon:        Option<Image>,
}

/// Resolves `menu` for `target`.
///
/// Role labels and shortcuts are filled in (`app` names the app in them),
/// roles the target lacks dropped (and share rows on
/// Linux, which has no share sheet), access-key marks stripped off Windows,
/// separators trimmed and collapsed, and submenus left empty dropped (except
/// Services and the macOS Help menu).
pub fn resolve(menu: &Menu, target: Target, app: &str) -> Vec<Entry> {
	let mut entries = Vec::with_capacity(menu.items.len());
	for item in &menu.items {
		let entry = match item {
			MenuItem::Action(action) => Entry::Item(Item {
				command:     Command::Id(action.id.clone()),
				label:       label(&action.label, target),
				accelerator: action.accelerator,
				enabled:     action.enabled,
				check:       action.check,
				sublabel:    action.sublabel.clone(),
				tooltip:     action.tooltip.clone(),
				icon:        action.icon.clone(),
			}),
			MenuItem::Submenu(sub) => {
				let kind = match sub.kind {
					SubmenuKind::Plain => BranchKind::Plain,
					SubmenuKind::App => BranchKind::App,
					SubmenuKind::Window => BranchKind::Window,
					SubmenuKind::Help => BranchKind::Help,
				};
				let entries = resolve(&sub.menu, target, app);
				let keep_empty = kind == BranchKind::Help && target == Target::Mac;
				if entries.is_empty() && !keep_empty {
					continue;
				}
				let title = if kind == BranchKind::App {
					app
				} else {
					&sub.label
				};
				Entry::Branch(Branch {
					label: label(title, target),
					enabled: sub.enabled,
					kind,
					entries,
				})
			},
			MenuItem::Role(RoleItem { role: Role::Services, label: custom, .. }) => {
				if target != Target::Mac {
					continue;
				}
				Entry::Branch(Branch {
					label:   custom
						.as_deref()
						.map_or_else(|| tr!("menu.services").into_owned(), |l| label(l, target)),
					enabled: true,
					kind:    BranchKind::Services,
					entries: Vec::new(),
				})
			},
			MenuItem::Role(item) => {
				let Some((default_label, default_keys)) = role_default(item.role, target, app) else {
					continue;
				};
				Entry::Item(Item {
					command:     Command::Role(item.role),
					label:       item
						.label
						.as_deref()
						.map_or(default_label, |custom| label(custom, target)),
					accelerator: item.accelerator.or(default_keys),
					enabled:     true,
					check:       None,
					sublabel:    None,
					tooltip:     None,
					icon:        None,
				})
			},
			MenuItem::Separator => {
				if matches!(entries.last(), None | Some(Entry::Separator)) {
					continue;
				}
				Entry::Separator
			},
			MenuItem::Header(text) => Entry::Header(label(text, target)),
			#[cfg(feature = "share")]
			MenuItem::Share(share) => {
				if share.data.is_empty() || target == Target::Linux {
					continue;
				}
				Entry::Share(ShareMenu {
					label: label(&share.label, target),
					data:  share.data.clone(),
				})
			},
		};
		entries.push(entry);
	}
	entries.pop_if(|e| matches!(e, Entry::Separator));
	entries
}

/// The command of the enabled item (through enabled submenus) whose
/// accelerator a key-down of `key` with `mods` triggers under `keymap`.
#[cfg_attr(
	all(target_os = "macos", not(test)),
	expect(dead_code, reason = "AppKit matches key equivalents itself")
)]
pub(crate) fn find_accelerator(
	entries: &[Entry],
	key: Key,
	mods: Modifiers,
	keymap: Keymap,
) -> Option<&Command> {
	entries.iter().find_map(|entry| match entry {
		Entry::Item(item)
			if item.enabled
				&& item
					.accelerator
					.is_some_and(|accel| accel.matches(key, mods, keymap)) =>
		{
			Some(&item.command)
		},
		Entry::Branch(branch) if branch.enabled => {
			find_accelerator(&branch.entries, key, mods, keymap)
		},
		_ => None,
	})
}

/// The shortcuts the app gave `entries`, submenus' and disabled items'
/// included: the keys a menu bar holds that are the app's own, not the
/// system's or the user's (System Settings › Keyboard › App Shortcuts).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn accelerators(entries: &[Entry]) -> Vec<Accelerator> {
	let mut found = Vec::new();
	for entry in entries {
		match entry {
			Entry::Item(item) => found.extend(item.accelerator),
			Entry::Branch(branch) => found.extend(accelerators(&branch.entries)),
			_ => {},
		}
	}
	found
}

/// `text` for `target`: Windows keeps `&` access-key marks, other hosts show
/// the text without them (`&&` is a literal `&`).
fn label(text: &str, target: Target) -> String {
	if target == Target::Windows {
		return text.to_owned();
	}
	let mut out = String::with_capacity(text.len());
	let mut chars = text.chars();
	while let Some(ch) = chars.next() {
		if ch != '&' {
			out.push(ch);
		} else if let Some(next) = chars.next() {
			out.push(next);
		}
	}
	out
}

/// A role's label and shortcut on `target`; `None` when the target lacks the
/// role.
fn role_default(role: Role, target: Target, app: &str) -> Option<(String, Option<Accelerator>)> {
	use Role::*;
	let keys = |s: &str| s.parse::<Accelerator>().ok();
	let mac = target == Target::Mac;
	let windows = target == Target::Windows;
	let linux = target == Target::Linux;
	let (label, accel): (String, Option<Accelerator>) = match role {
		About if mac => (tr!("menu.about", app = app), None),
		About if windows => (tr!("menu.about_windows", app = app), None),
		Hide if mac => (tr!("menu.hide", app = app), keys("Cmd+H")),
		HideOthers if mac => (tr!("menu.hide_others").into_owned(), keys("Cmd+Alt+H")),
		ShowAll if mac => (tr!("menu.show_all").into_owned(), None),
		Quit if mac => (tr!("menu.quit_app", app = app), keys("Cmd+Q")),
		Quit if windows => (tr!("menu.exit_windows").into_owned(), None),
		Quit if linux => (tr!("menu.quit").into_owned(), keys("CmdOrCtrl+Q")),
		Undo => (label(&tr!("menu.undo"), target), keys("CmdOrCtrl+Z")),
		Redo => {
			let accel = match target.keymap() {
				Keymap::Apple => keys("CmdOrCtrl+Shift+Z"),
				Keymap::Pc => keys("CmdOrCtrl+Y"),
			};
			(label(&tr!("menu.redo"), target), accel)
		},
		Cut => (label(&tr!("menu.cut"), target), keys("CmdOrCtrl+X")),
		Copy => (label(&tr!("menu.copy"), target), keys("CmdOrCtrl+C")),
		Paste if !matches!(target, Target::Web(_)) => {
			(label(&tr!("menu.paste"), target), keys("CmdOrCtrl+V"))
		},
		SelectAll => (label(&tr!("menu.select_all"), target), keys("CmdOrCtrl+A")),
		Minimize if mac || windows || linux => {
			(label(&tr!("menu.minimize"), target), keys("CmdOrCtrl+M"))
		},
		Zoom if mac => (tr!("menu.zoom").into_owned(), None),
		Close if mac => (tr!("menu.close_window").into_owned(), keys("Cmd+W")),
		Close if windows => (tr!("menu.close_windows").into_owned(), keys("CmdOrCtrl+W")),
		Close if linux => (tr!("menu.close").into_owned(), keys("CmdOrCtrl+W")),
		BringAllToFront if mac => (tr!("menu.bring_all_to_front").into_owned(), None),
		ToggleFullScreen if mac => (tr!("menu.enter_full_screen").into_owned(), keys("Cmd+Ctrl+F")),
		ToggleFullScreen if windows => {
			(tr!("menu.toggle_full_screen_windows").into_owned(), keys("F11"))
		},
		ToggleFullScreen if linux => (tr!("menu.toggle_full_screen").into_owned(), keys("F11")),
		ToggleFullScreen => (tr!("menu.toggle_full_screen").into_owned(), None),
		_ => return None,
	};
	Some((label, accel))
}

#[cfg(test)]
mod tests {
	use super::*;
	#[cfg(feature = "share")]
	use crate::ShareData;

	/// Labels of `entries`, submenus as `label[…]`, separators as `-`.
	fn outline(entries: &[Entry]) -> Vec<String> {
		entries
			.iter()
			.map(|entry| match entry {
				Entry::Item(item) => item.label.clone(),
				Entry::Branch(branch) => {
					format!("{}[{}]", branch.label, outline(&branch.entries).join(","))
				},
				Entry::Separator => "-".into(),
				Entry::Header(text) => format!("#{text}"),
				#[cfg(feature = "share")]
				Entry::Share(share) => format!("share:{}", share.label),
			})
			.collect()
	}

	#[test]
	fn standard_menu_keeps_only_each_platforms_roles() {
		let menu = Menu::standard();
		assert_eq!(outline(&resolve(&menu, Target::Mac, "Example")), [
			"Example[About Example,-,Services[],-,Hide Example,Hide Others,Show All,-,Quit Example]",
			"File[Close Window]",
			"Edit[Undo,Redo,-,Cut,Copy,Paste,Select All]",
			"View[Enter Full Screen]",
			"Window[Minimize,Zoom,-,Bring All to Front]",
		]);
		// Mac-only roles go, and so do the separators they leave behind.
		assert_eq!(outline(&resolve(&menu, Target::Windows, "Example")), [
			"Example[&About Example,-,E&xit]",
			"&File[&Close]",
			"&Edit[&Undo,&Redo,-,Cu&t,&Copy,&Paste,Select &All]",
			"&View[Toggle &Full Screen]",
			"&Window[Mi&nimize]",
		]);
		// Wayland keeps Quit, Close, Minimize and full screen.
		assert_eq!(outline(&resolve(&menu, Target::Linux, "Example")), [
			"Example[Quit]",
			"File[Close]",
			"Edit[Undo,Redo,-,Cut,Copy,Paste,Select All]",
			"View[Toggle Full Screen]",
			"Window[Minimize]",
		]);
		// The web has no window roles: File and Window end up empty and go.
		assert_eq!(outline(&resolve(&menu, Target::Web(Keymap::Pc), "Example")), [
			"Edit[Undo,Redo,-,Cut,Copy,Select All]",
			"View[Toggle Full Screen]",
		]);
	}

	#[test]
	fn separators_never_lead_trail_or_double() {
		let menu = Menu::new()
			.separator()
			.item(Action::new("a", "A"))
			.separator()
			.role(Role::Hide)
			.separator()
			.item(Action::new("b", "B"))
			.separator();
		assert_eq!(outline(&resolve(&menu, Target::Windows, "App")), ["A", "-", "B"]);
	}

	#[cfg(feature = "share")]
	#[test]
	fn share_rows_go_where_there_is_no_share_sheet() {
		let data = ShareData { text: Some("hi".into()), ..ShareData::default() };
		let menu = Menu::new()
			.item(Action::new("a", "A"))
			.separator()
			.item(MenuItem::Share(ShareMenu { label: "Share".into(), data }));
		assert_eq!(outline(&resolve(&menu, Target::Windows, "App")), ["A", "-", "share:Share"]);
		// Its separator goes with it.
		assert_eq!(outline(&resolve(&menu, Target::Linux, "App")), ["A"]);
	}

	#[test]
	fn access_key_marks_are_windows_only() {
		let menu = Menu::new().item(Action::new("s", "&Save && Close"));
		assert_eq!(outline(&resolve(&menu, Target::Windows, "")), ["&Save && Close"]);
		assert_eq!(outline(&resolve(&menu, Target::Mac, "")), ["Save & Close"]);
	}

	#[test]
	fn role_overrides_win_and_redo_follows_the_keymap() {
		let menu = Menu::new()
			.item(RoleItem::new(Role::Quit).label("Leave").keys("Cmd+Shift+Q"))
			.role(Role::Redo);
		let entries = resolve(&menu, Target::Mac, "App");
		let Entry::Item(quit) = &entries[0] else {
			panic!("{entries:?}")
		};
		assert_eq!(quit.label, "Leave");
		assert_eq!(quit.accelerator, "Cmd+Shift+Q".parse().ok());
		let redo = |target| match &resolve(&menu, target, "App")[..] {
			[.., Entry::Item(item)] => item.accelerator,
			other => panic!("{other:?}"),
		};
		assert_eq!(redo(Target::Web(Keymap::Apple)), "CmdOrCtrl+Shift+Z".parse().ok());
		assert_eq!(redo(Target::Web(Keymap::Pc)), "CmdOrCtrl+Y".parse().ok());
	}

	#[test]
	fn accelerators_skip_disabled_items_and_submenus() {
		let menu = Menu::new()
			.item(Action::new("off", "Off").keys("CmdOrCtrl+D").enabled(false))
			.item(
				Submenu::new(
					"Closed",
					Menu::new().item(Action::new("hidden", "H").keys("CmdOrCtrl+H")),
				)
				.enabled(false),
			)
			.submenu("Open", Menu::new().item(Action::new("on", "On").keys("CmdOrCtrl+Shift+D")))
			.role(Role::SelectAll);
		let entries = resolve(&menu, Target::Windows, "App");
		let cmd = Modifiers { primary: true, ..Modifiers::default() };
		let find = |key, mods| find_accelerator(&entries, key, mods, Keymap::Pc).cloned();
		assert_eq!(find(Key::Char('d'), cmd), None);
		assert_eq!(find(Key::Char('h'), cmd), None);
		assert_eq!(
			find(Key::Char('D'), Modifiers { shift: true, ..cmd }),
			Some(Command::Id("on".into()))
		);
		assert_eq!(find(Key::Char('a'), cmd), Some(Command::Role(Role::SelectAll)));
	}

	/// macOS keeps menu items' own keys (⌘A, ⌘Z) for the app to hand to a
	/// terminal program, wherever and however disabled the item is; keys it
	/// never gave an item (⌃⌥⌘↑ set for Zoom in System Settings) are not
	/// among them.
	#[test]
	fn the_apps_own_menu_keys_are_told_from_the_systems() {
		let menu = Menu::new()
			.item(Action::new("off", "Off").keys("CmdOrCtrl+D").enabled(false))
			.item(Submenu::edit_menu())
			.item(Submenu::window_menu());
		let own = accelerators(&resolve(&menu, Target::Mac, "App"));
		let owns = |key, mods| own.iter().any(|a| a.matches(key, mods, Keymap::Apple));
		let cmd = Modifiers { primary: true, ..Modifiers::default() };
		for c in ['d', 'a', 'z', 'm'] {
			assert!(owns(Key::Char(c), cmd), "{c}");
		}
		let all = Modifiers { secondary: true, alt: true, ..cmd };
		assert!(!owns(Key::Up, all));
		assert!(!owns(Key::Char('m'), all));
		assert!(!owns(Key::Char('f'), Modifiers { secondary: true, ..Modifiers::default() }));
	}

	/// A terminal's ⌃A (tmux's prefix), ⌃E, ⌃K, ⌃U, ⌃W, … must reach the
	/// program: no standard macOS menu item takes a Control chord on a
	/// letter, with or without ⇧ or ⌥ (Select All is ⌘A, never ⌃A).
	#[test]
	fn mac_standard_menu_leaves_control_letters_to_the_app() {
		let entries = resolve(&Menu::standard(), Target::Mac, "App");
		for c in 'a'..='z' {
			for (shift, alt) in [(false, false), (true, false), (false, true), (true, true)] {
				let mods = Modifiers { secondary: true, shift, alt, ..Modifiers::default() };
				let key = Key::Char(if shift { c.to_ascii_uppercase() } else { c });
				assert_eq!(find_accelerator(&entries, key, mods, Keymap::Apple), None, "{mods:?} {c}");
			}
		}
		let cmd = Modifiers { primary: true, ..Modifiers::default() };
		assert_eq!(
			find_accelerator(&entries, Key::Char('a'), cmd, Keymap::Apple),
			Some(&Command::Role(Role::SelectAll))
		);
	}

	#[test]
	fn actions_are_found_only_where_a_user_could_choose_them() {
		let menu = Menu::new()
			.item(Action::new("off", "Off").enabled(false))
			.item(Submenu::new("Closed", Menu::new().item(Action::new("inner", "I"))).enabled(false))
			.submenu("Open", Menu::new().item(Action::new("deep", "D")));
		assert!(menu.action("off").is_none());
		assert!(menu.action("inner").is_none());
		assert!(menu.action("deep").is_some());
	}
}
