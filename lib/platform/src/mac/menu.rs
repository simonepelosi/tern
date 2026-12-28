//! Native menus: `NSMenu`s built from [`menu::resolve`] for the menu bar,
//! context menus, the Dock menu and status items, the standard menu bar
//! shown until a window installs its own, and `NSImage`s from RGBA
//! [`Image`]s.

use std::{
	cell::{OnceCell, RefCell},
	ffi::CString,
	mem::ManuallyDrop,
	rc::Rc,
};

use objc2::{
	AnyThread, ClassType, MainThreadMarker, MainThreadOnly,
	rc::Retained,
	runtime::{AnyObject, Sel},
	sel,
};
use objc2_app_kit::{
	NSApplication, NSBitmapFormat, NSBitmapImageRep, NSColorSpace, NSControlStateValueOff,
	NSControlStateValueOn, NSDeviceRGBColorSpace, NSEvent, NSEventModifierFlags, NSImage, NSMenu,
	NSMenuItem,
};
use objc2_foundation::{NSObjectProtocol, NSProcessInfo, NSSize, NSString};

#[cfg(feature = "share")]
use super::share;
use super::{input::key_event, view::StencilView};
use crate::{
	Accelerator, Event, Image, Keymap, Menu, Role,
	input::latin_key,
	menu::{self, Branch, BranchKind, Command, Entry, Item, Target},
};

/// `tag` of a context-menu row that performs a [`Role`]; its
/// `representedObject` is the role's selector name. Rows delivering
/// [`Event::Menu`](crate::Event::Menu) keep tag 0 and carry their id.
pub const ROLE_TAG: isize = 1;

/// How a built menu's rows reach the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
	/// Menu bar, Dock and status-item menus: actions send
	/// `stencilMenuItem:` to the view right away, roles go to the first
	/// responder (nil target).
	Direct,
	/// A context menu: every row, roles included, sends
	/// `stencilPopupItem:` to the view, which records the choice and acts on
	/// it once tracking ends.
	Popup,
}

/// A built menu and the submenus AppKit must be told about when it becomes
/// the menu bar.
pub struct Built {
	/// The menu.
	pub menu: Retained<NSMenu>,
	/// Its Window menu ([`BranchKind::Window`]).
	windows:  Option<WindowMenu>,
	/// Its Help menu ([`BranchKind::Help`]).
	help:     Option<Retained<NSMenu>>,
	/// Its Services menu ([`BranchKind::Services`]).
	services: Option<Retained<NSMenu>>,
	/// The shortcuts the app gave its items.
	keys:     Rc<[Accelerator]>,
}

/// A Window menu and the rows the app gave it, without those AppKit adds.
struct WindowMenu {
	/// The menu.
	menu: Retained<NSMenu>,
	/// The app's rows, in order.
	rows: Vec<Retained<NSMenuItem>>,
}

impl WindowMenu {
	/// Drops the rows AppKit added. `setWindowsMenu:` adds the tiling rows and
	/// Remove Window from Set on every call, without looking for those of an
	/// earlier one, and a window's bar is installed each time it becomes key.
	fn reset(&self) {
		self.menu.removeAllItems();
		for row in &self.rows {
			self.menu.addItem(row);
		}
	}
}

impl Built {
	/// Builds `menu` for macOS; [`Command::Id`] rows target `view` (inert
	/// without one).
	pub fn new(mtm: MainThreadMarker, menu: &Menu, view: Option<&StencilView>, mode: Mode) -> Self {
		let entries = menu::resolve(menu, Target::Mac, &app_name());
		let mut built = Self {
			menu:     new_menu(mtm, ""),
			windows:  None,
			help:     None,
			services: None,
			keys:     menu::accelerators(&entries).into(),
		};
		let root = built.menu.clone();
		built.fill(mtm, &root, &entries, view, mode);
		built
	}

	/// Makes it the application's menu bar, with its Window, Help and
	/// Services menus.
	pub fn install(&self, mtm: MainThreadMarker) {
		let app = NSApplication::sharedApplication(mtm);
		if let Some(windows) = &self.windows {
			windows.reset();
		}
		app.setMainMenu(Some(&self.menu));
		app.setWindowsMenu(self.windows.as_ref().map(|windows| &*windows.menu));
		app.setHelpMenu(self.help.as_deref());
		if let Some(services) = &self.services {
			app.setServicesMenu(Some(services));
		}
		BAR_KEYS.set(Rc::clone(&self.keys));
	}

	/// Whether it is the application's menu bar.
	pub fn is_installed(&self, mtm: MainThreadMarker) -> bool {
		NSApplication::sharedApplication(mtm)
			.mainMenu()
			.is_some_and(|bar| bar == self.menu)
	}

	/// Appends `entries` to `menu`, recording special submenus.
	fn fill(
		&mut self,
		mtm: MainThreadMarker,
		menu: &NSMenu,
		entries: &[Entry],
		view: Option<&StencilView>,
		mode: Mode,
	) {
		for entry in entries {
			let row = match entry {
				Entry::Item(item) => item_row(mtm, item, view, mode),
				Entry::Branch(branch) => self.branch_row(mtm, branch, view, mode),
				Entry::Separator => NSMenuItem::separatorItem(mtm),
				Entry::Header(text) => header_row(mtm, text),
				#[cfg(feature = "share")]
				Entry::Share(shared) => share::menu_row(mtm, shared, view, mode == Mode::Popup),
			};
			menu.addItem(&row);
		}
	}

	/// A row opening `branch`'s submenu.
	fn branch_row(
		&mut self,
		mtm: MainThreadMarker,
		branch: &Branch,
		view: Option<&StencilView>,
		mode: Mode,
	) -> Retained<NSMenuItem> {
		let submenu = new_menu(mtm, &branch.label);
		self.fill(mtm, &submenu, &branch.entries, view, mode);
		let slot = match branch.kind {
			BranchKind::Plain | BranchKind::App | BranchKind::Window => None,
			BranchKind::Help => Some(&mut self.help),
			BranchKind::Services => Some(&mut self.services),
		};
		if let Some(slot) = slot {
			slot.get_or_insert_with(|| submenu.clone());
		}
		if branch.kind == BranchKind::Window {
			self.windows.get_or_insert_with(|| WindowMenu {
				menu: submenu.clone(),
				rows: submenu.itemArray().to_vec(),
			});
		}
		let row = new_item(mtm, &branch.label, None, "");
		row.setSubmenu(Some(&submenu));
		row.setEnabled(branch.enabled);
		row
	}
}

thread_local! {
	/// [`Menu::standard`], built once. Never dropped: the process exits
	/// with it.
	static STANDARD: ManuallyDrop<OnceCell<Built>> = const { ManuallyDrop::new(OnceCell::new()) };

	/// The shortcuts the app gave the items of the installed menu bar.
	static BAR_KEYS: RefCell<Rc<[Accelerator]>> = RefCell::new(Rc::default());

	/// The Dock menu.
	#[cfg(feature = "tray")]
	static DOCK: ManuallyDrop<RefCell<Option<DockMenu>>> =
		const { ManuallyDrop::new(RefCell::new(None)) };
}

/// The Dock menu and who set it.
#[cfg(feature = "tray")]
struct DockMenu {
	/// The menu.
	menu:  Retained<NSMenu>,
	/// Address of the view whose window set it.
	owner: usize,
}

/// Makes [`Menu::standard`] the menu bar.
pub fn install_standard(mtm: MainThreadMarker) {
	STANDARD.with(|standard| {
		standard
			.get_or_init(|| Built::new(mtm, &Menu::standard(), None, Mode::Direct))
			.install(mtm);
	});
}

/// Performs the menu bar item whose key equivalent key-down `event` is,
/// unless the app gave an item those keys itself; whether one took it.
///
/// What is left are the system's items (Window › Move & Resize) and the
/// shortcuts the user set in System Settings, which the app cannot know.
/// AppKit matches them, as only it tells the 🌐 key from the function flag
/// every arrow key carries.
pub fn perform_system_key(mtm: MainThreadMarker, event: &NSEvent) -> bool {
	let Event::Key { key, code, mods, .. } = key_event(event, true) else {
		return false;
	};
	let key = latin_key(key, code);
	let own = BAR_KEYS.with_borrow(|keys| {
		keys
			.iter()
			.any(|keys| keys.matches(key, mods, Keymap::Apple))
	});
	!own
		&& NSApplication::sharedApplication(mtm)
			.mainMenu()
			.is_some_and(|bar| bar.performKeyEquivalent(event))
}

/// Sets (`Some`) the Dock menu on behalf of `view`, or clears it (`None`)
/// if `view` set the current one.
#[cfg(feature = "tray")]
pub fn set_dock_menu(mtm: MainThreadMarker, view: &StencilView, menu: Option<&Menu>) {
	let owner = std::ptr::from_ref(view).addr();
	let menu = menu.map(|menu| Built::new(mtm, menu, Some(view), Mode::Direct).menu);
	DOCK.with(|dock| {
		let mut dock = dock.borrow_mut();
		match menu {
			Some(menu) => *dock = Some(DockMenu { menu, owner }),
			None if dock.as_ref().is_some_and(|current| current.owner == owner) => *dock = None,
			None => {},
		}
	});
}

/// The current Dock menu (`applicationDockMenu:`).
#[cfg(feature = "tray")]
pub fn dock_menu() -> Option<Retained<NSMenu>> {
	DOCK.with(|dock| dock.borrow().as_ref().map(|current| current.menu.clone()))
}

/// The process name, which role labels (About, Hide, Quit) use.
pub fn app_name() -> String {
	NSProcessInfo::processInfo().processName().to_string()
}

/// The first-responder action performing `role`; `None` for
/// [`Role::Services`], which resolves to a submenu rather than a row.
pub fn role_selector(role: Role) -> Option<Sel> {
	Some(match role {
		Role::About => sel!(orderFrontStandardAboutPanel:),
		Role::Services => return None,
		Role::Hide => sel!(hide:),
		Role::HideOthers => sel!(hideOtherApplications:),
		Role::ShowAll => sel!(unhideAllApplications:),
		Role::Quit => sel!(terminate:),
		Role::Undo => sel!(undo:),
		Role::Redo => sel!(redo:),
		Role::Cut => sel!(cut:),
		Role::Copy => sel!(copy:),
		Role::Paste => sel!(paste:),
		Role::SelectAll => sel!(selectAll:),
		Role::Minimize => sel!(performMiniaturize:),
		Role::Zoom => sel!(performZoom:),
		Role::Close => sel!(performClose:),
		Role::BringAllToFront => sel!(arrangeInFront:),
		Role::ToggleFullScreen => sel!(toggleFullScreen:),
	})
}

/// The selector named by a [`ROLE_TAG`] row's `representedObject`.
pub fn selector_named(name: &str) -> Option<Sel> {
	CString::new(name).ok().map(|name| Sel::register(&name))
}

/// The string a row carries in `representedObject`, if any.
pub fn represented_string(item: &NSMenuItem) -> Option<String> {
	item
		.representedObject()?
		.downcast_ref::<NSString>()
		.map(ToString::to_string)
}

/// An `NSImage` of `image` (`width / scale` × `height / scale` points);
/// `None` when its pixel buffer does not match its size.
pub fn image(image: &Image) -> Option<Retained<NSImage>> {
	let width = usize::try_from(image.width).ok()?;
	let height = usize::try_from(image.height).ok()?;
	let row = width.checked_mul(4)?;
	if width == 0 || height == 0 || image.pixels.len() != width.checked_mul(height)? {
		return None;
	}
	// SAFETY: null planes make the rep allocate its own buffer of `height`
	// rows of `row` bytes: 8-bit non-premultiplied RGBA, interleaved; the
	// color-space name is an immutable AppKit constant.
	let rep = unsafe {
		NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
			NSBitmapImageRep::alloc(),
			std::ptr::null_mut(),
			isize::try_from(width).ok()?,
			isize::try_from(height).ok()?,
			8,
			4,
			true,
			false,
			NSDeviceRGBColorSpace,
			NSBitmapFormat::AlphaNonpremultiplied,
			isize::try_from(row).ok()?,
			32,
		)
	}?;
	let data = rep.bitmapData();
	if data.is_null() {
		return None;
	}
	let bytes: &[u8] = bytemuck::cast_slice(&image.pixels);
	// SAFETY: the rep's buffer holds exactly `row * height` bytes (checked
	// equal to `bytes`' length) and does not overlap the image's.
	unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
	let rep = rep.bitmapImageRepByRetaggingWithColorSpace(&NSColorSpace::sRGBColorSpace())?;
	let scale = if image.scale > 0.0 { image.scale } else { 1.0 };
	let size = NSSize::new(f64::from(image.width) / scale, f64::from(image.height) / scale);
	rep.setSize(size);
	let ns = NSImage::initWithSize(NSImage::alloc(), size);
	ns.addRepresentation(&rep);
	ns.setTemplate(image.template);
	Some(ns)
}

/// An empty menu titled `title` that enables rows only as told.
fn new_menu(mtm: MainThreadMarker, title: &str) -> Retained<NSMenu> {
	let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
	menu.setAutoenablesItems(false);
	menu
}

/// A row titled `title` sending `action` (to the first responder unless a
/// target is set) with key equivalent `key`.
fn new_item(
	mtm: MainThreadMarker,
	title: &str,
	action: Option<Sel>,
	key: &str,
) -> Retained<NSMenuItem> {
	// SAFETY: every action is a `- (void)action:(id)sender` method of the
	// first responder chain or of `StencilView`.
	unsafe {
		NSMenuItem::initWithTitle_action_keyEquivalent(
			NSMenuItem::alloc(mtm),
			&NSString::from_str(title),
			action,
			&NSString::from_str(key),
		)
	}
}

/// A choosable row.
fn item_row(
	mtm: MainThreadMarker,
	item: &Item,
	view: Option<&StencilView>,
	mode: Mode,
) -> Retained<NSMenuItem> {
	let row = new_item(mtm, &item.label, None, "");
	// What the view receives: the action's id, or (context menus) the
	// role's selector name.
	let represented = match (&item.command, mode) {
		(Command::Id(id), Mode::Direct) => Some((sel!(stencilMenuItem:), id.clone())),
		(Command::Id(id), Mode::Popup) => Some((sel!(stencilPopupItem:), id.clone())),
		(Command::Role(role), Mode::Popup) => role_selector(*role).map(|selector| {
			row.setTag(ROLE_TAG);
			(sel!(stencilPopupItem:), selector.name().to_string_lossy().into_owned())
		}),
		(Command::Role(role), Mode::Direct) => {
			// SAFETY: role selectors are standard `action:` methods of the
			// responder chain.
			unsafe { row.setAction(role_selector(*role)) };
			None
		},
	};
	if let (Some((action, object)), Some(view)) = (represented, view) {
		let target: &AnyObject = view;
		let object = NSString::from_str(&object);
		let object: &AnyObject = &object;
		// SAFETY: `StencilView` implements `action` taking the sending
		// NSMenuItem and reads `representedObject` as an NSString; the item
		// references its target weakly and the view drops its menus with it.
		unsafe {
			row.setTarget(Some(target));
			row.setAction(Some(action));
			row.setRepresentedObject(Some(object));
		}
	}
	if let Some(accelerator) = item.accelerator
		&& let Some(key) = accelerator.characters()
	{
		row.setKeyEquivalent(&NSString::from_str(&key.to_string()));
		let mods = accelerator.modifiers(Keymap::Apple);
		let mut mask = NSEventModifierFlags::empty();
		for (held, flag) in [
			(mods.primary, NSEventModifierFlags::Command),
			(mods.secondary, NSEventModifierFlags::Control),
			(mods.alt, NSEventModifierFlags::Option),
			(mods.shift, NSEventModifierFlags::Shift),
		] {
			if held {
				mask |= flag;
			}
		}
		row.setKeyEquivalentModifierMask(mask);
	}
	row.setEnabled(item.enabled);
	if let Some(check) = item.check {
		row.setState(if check.is_on() {
			NSControlStateValueOn
		} else {
			NSControlStateValueOff
		});
	}
	if let Some(sublabel) = &item.sublabel
		&& row.respondsToSelector(sel!(setSubtitle:))
	{
		row.setSubtitle(Some(&NSString::from_str(sublabel)));
	}
	if let Some(tooltip) = &item.tooltip {
		row.setToolTip(Some(&NSString::from_str(tooltip)));
	}
	if let Some(icon) = item.icon.as_ref().and_then(image) {
		row.setImage(Some(&icon));
	}
	row
}

/// A section title: macOS 14's section header, or a disabled row before.
fn header_row(mtm: MainThreadMarker, text: &str) -> Retained<NSMenuItem> {
	let title = NSString::from_str(text);
	if NSMenuItem::class()
		.class_method(sel!(sectionHeaderWithTitle:))
		.is_some()
	{
		return NSMenuItem::sectionHeaderWithTitle(&title, mtm);
	}
	let row = new_item(mtm, text, None, "");
	row.setEnabled(false);
	row
}
