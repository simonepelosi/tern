//! The app's identity: a reverse-DNS id, a display name, an icon and its
//! packaging metadata ([`BundleConfig`]), set once at startup and used
//! wherever the system needs to know who the app is (macOS bundle id and
//! icon of generated bundles, the Dock icon of unbundled runs, Windows
//! `AppUserModelID`, registry `ProgIDs`, keychain services, single-instance
//! locks, Linux desktop entries).

use std::{fmt, sync::OnceLock};

use crate::{Agent, Associations, Daemon, PlistValue};

/// Who the app is.
#[derive(Clone, Debug)]
pub struct AppIdentity {
	/// Reverse-DNS id (`com.example.app`): ASCII letters, digits, `.` and
	/// `-`.
	pub id:     String,
	/// Name shown to people (`Example`).
	pub name:   String,
	/// The app's icon (`None`: the system's generic one).
	pub icon:   Option<&'static AppIcon>,
	/// How the app is packaged and integrated with the desktop.
	pub bundle: BundleConfig,
}

/// An app's packaging metadata: what generated macOS bundles, launch agents
/// and Linux desktop entries declare. Apps supply it with their identity
/// (`#[app(bundle = …)]`).
#[derive(Clone, Copy, Debug)]
pub struct BundleConfig {
	/// Privacy usage descriptions as `(Info.plist key, reason)` pairs
	/// (`("NSMicrophoneUsageDescription", "…")`): written into generated
	/// macOS bundles so the system can ask for the protected resource for
	/// the app and the processes it spawns.
	pub usage:        &'static [(&'static str, &'static str)],
	/// Helpers the system runs for the app from its bundle
	/// ([`start_agent`](crate::start_agent)): generated macOS bundles carry
	/// their launch agents.
	pub agents:       &'static [Agent],
	/// Helpers the system runs as root for the app from its bundle
	/// ([`register_daemon`](crate::register_daemon)): generated macOS
	/// bundles carry their launch daemons.
	pub daemons:      &'static [Daemon],
	/// The URL schemes, file types and folders the app handles: registered
	/// for the user ([`register_associations`](crate::register_associations))
	/// and declared by generated bundles.
	pub associations: fn() -> Associations,
	/// What a generated macOS bundle's `Info.plist` declares beyond the
	/// identity and associations.
	pub mac:          MacBundle,
	/// What the app's Linux desktop entries declare beyond the identity and
	/// associations.
	pub desktop:      DesktopEntry,
}

impl BundleConfig {
	/// No usage descriptions, agents, daemons or associations;
	/// [`MacBundle::DEFAULT`] and [`DesktopEntry::DEFAULT`].
	pub const DEFAULT: Self = Self {
		usage:        &[],
		agents:       &[],
		daemons:      &[],
		associations: Associations::default,
		mac:          MacBundle::DEFAULT,
		desktop:      DesktopEntry::DEFAULT,
	};
}

impl Default for BundleConfig {
	fn default() -> Self {
		Self::DEFAULT
	}
}

/// The `Info.plist` policy of a generated macOS bundle
/// ([`info_plist`](crate::info_plist)).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MacBundle {
	/// `LSMinimumSystemVersion` (`13.0`).
	pub min_version: &'static str,
	/// Whether App Transport Security lets web views load plain `http://`
	/// from anywhere, as a browser does
	/// (`NSAppTransportSecurity.NSAllowsArbitraryLoadsInWebContent`); the
	/// app's own `URLSession` connections keep its restrictions.
	pub web_content_arbitrary_loads: bool,
	/// Whether one-time-code `AutoFill` reaches only explicitly marked
	/// code-entry fields
	/// (`NSAutoFillRequiresTextContentTypeForOneTimeCodeOnMac`).
	pub one_time_codes_need_content_type: bool,
	/// Further `Info.plist` keys, written after the others; none may repeat
	/// a key the bundle already declares.
	pub plist: &'static [(&'static str, PlistValue)],
	/// What the app's helper is called after the app (`Some("Tray")`:
	/// `<App> Tray`, bundle id `<app id>.tray`;
	/// [`helper_bundle`](crate::helper_bundle)); `None`: the bundle carries
	/// none. ASCII letters and digits.
	///
	/// The helper is a background app of its own inside the app's bundle,
	/// with an executable of its own named as the app's
	/// ([`helper_program`](crate::helper_program)), for a long-lived process
	/// Launch Services must not take for the app: one that uses `AppKit` (a
	/// menu bar extra) checks in as the app, and opening the app then
	/// activates it instead of starting the app. A process without `AppKit`,
	/// such as an [`Agent`](crate::Agent), runs as the app and keeps its
	/// privacy permissions.
	pub helper: Option<&'static str>,
}

impl MacBundle {
	/// macOS 13, App Transport Security's and `AutoFill`'s defaults, no
	/// further keys, no helper.
	pub const DEFAULT: Self = Self {
		min_version: "13.0",
		web_content_arbitrary_loads: false,
		one_time_codes_need_content_type: false,
		plist: &[],
		helper: None,
	};
}

impl Default for MacBundle {
	fn default() -> Self {
		Self::DEFAULT
	}
}

/// What the app's freedesktop desktop entries declare on Linux
/// ([`register_associations`](crate::register_associations)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DesktopEntry {
	/// The launcher entry's `Categories` (`["System", "TerminalEmulator"]`),
	/// which desktops' menus and settings find the app by.
	pub categories:   &'static [&'static str],
	/// The flag before a command line the app runs as `<app> FLAG COMMAND
	/// [ARGS…]` (`-e`), which makes it a terminal emulator to the desktop:
	/// its launcher runs the bare executable (KDE runs a terminal's `Exec` as
	/// a shell line), declares `X-TerminalArgExec` (`xdg-terminal-exec`) and
	/// leaves file types and folders to a hidden entry, and an XFCE helper
	/// lists it among XFCE's preferred terminals.
	pub command_flag: Option<&'static str>,
}

impl DesktopEntry {
	/// No categories, not a terminal emulator.
	pub const DEFAULT: Self = Self { categories: &[], command_flag: None };
}

/// An app's icon in every encoding a platform asks for. `#[app(icon)]`
/// embeds only the target's: an encoding no host of the target reads is
/// empty.
#[derive(PartialEq, Eq)]
pub struct AppIcon {
	/// PNG renders by pixel size, ascending (16…1024); empty on macOS and
	/// iOS.
	pub png:  &'static [(u32, &'static [u8])],
	/// macOS icon family (`.icns`); empty elsewhere.
	pub icns: &'static [u8],
	/// Windows icon (`.ico`); empty elsewhere.
	pub ico:  &'static [u8],
}

impl AppIcon {
	/// The smallest PNG at least `px` wide (else the largest; empty without
	/// PNGs).
	pub fn png_for(&self, px: u32) -> &'static [u8] {
		self
			.png
			.iter()
			.find(|&&(size, _)| size >= px)
			.or_else(|| self.png.last())
			.map_or_default(|&(_, bytes)| bytes)
	}
}

impl fmt::Debug for AppIcon {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let sizes: Vec<u32> = self.png.iter().map(|&(size, _)| size).collect();
		f.debug_struct("AppIcon")
			.field("png", &sizes)
			.field("icns", &format_args!("{} bytes", self.icns.len()))
			.field("ico", &format_args!("{} bytes", self.ico.len()))
			.finish()
	}
}

/// A runtime alternate app icon choice passed to `Host::set_app_icon`.
///
/// Desktop hosts render `png` directly into the Dock, taskbar, or window
/// icon; mobile hosts switch among bundled alternate icons named by
/// `alternate` (`CFBundleAlternateIcons` on iOS, launcher `<activity-alias>`
/// suffixes on Android).
#[derive(Clone, PartialEq, Eq)]
pub struct AppIconChoice {
	/// Stable identifier of the icon variant (for inspection and change
	/// tracking).
	pub id:        &'static str,
	/// Alternate icon name on iOS (`CFBundleAlternateIcons` key) and Android
	/// (`activity-alias` name suffix), or `None` for the primary bundled icon.
	pub alternate: Option<&'static str>,
	/// Encoded PNG bytes for desktop runtime icons (macOS Dock, Windows
	/// taskbar/title bar, Linux window icon); empty restores the default
	/// bundled icon.
	pub png:       &'static [u8],
}

impl fmt::Debug for AppIconChoice {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("AppIconChoice")
			.field("id", &self.id)
			.field("alternate", &self.alternate)
			.field("png", &format_args!("{} bytes", self.png.len()))
			.finish()
	}
}

static IDENTITY: OnceLock<AppIdentity> = OnceLock::new();

/// Sets the process's identity; call before [`run`](crate::run) and before
/// anything that asks for [`app_identity`] (`#[app]`'s command line does).
/// Later calls are ignored (returns `false`).
///
/// On macOS it also resolves the process's main bundle now, while the
/// app is where it started: a process outliving a move or removal of its
/// app keeps it (TLS verification and agents need it).
pub fn set_app_identity(identity: AppIdentity) -> bool {
	#[cfg(target_os = "macos")]
	crate::mac::pin_main_bundle();
	let set = IDENTITY.set(identity).is_ok();
	if !set {
		tracing::debug!("the app identity was already set");
	}
	set
}

/// The identity from [`set_app_identity`].
///
/// # Panics
/// When no identity was set: there is no default one, so an app's registry
/// keys, keychain entries and locks never land under another vendor's name.
pub fn app_identity() -> &'static AppIdentity {
	IDENTITY
		.get()
		.expect("the app identity is set at startup (`set_app_identity`; `#[app]` sets it)")
}

#[cfg(test)]
mod tests {
	use super::AppIcon;

	#[test]
	fn png_for_picks_the_smallest_render_at_least_that_wide() {
		const ICON: AppIcon =
			AppIcon { png: &[(16, b"16"), (32, b"32"), (256, b"256")], icns: &[], ico: &[] };
		assert_eq!(ICON.png_for(1), b"16");
		assert_eq!(ICON.png_for(16), b"16");
		assert_eq!(ICON.png_for(17), b"32");
		assert_eq!(ICON.png_for(64), b"256");
		assert_eq!(ICON.png_for(1024), b"256");
		assert!(
			AppIcon { png: &[], icns: &[], ico: &[] }
				.png_for(16)
				.is_empty()
		);
	}
}
