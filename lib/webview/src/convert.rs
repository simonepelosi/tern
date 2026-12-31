//! Platform ↔ document web view conversions: what a native view reports,
//! history commands and website data stores.

use stencil_platform as platform;

use crate::{WebEvent, WebInspector, WebNav, WebProfile, WebProxy, WebReport};

/// A platform web view report as the extension delivers it.
pub enum WebIn {
	/// To the element, as a document event.
	Event(WebEvent),
	/// A still, to register with the document first.
	Still(platform::WebViewSnapshot),
	/// A frame of a page that shows in the document, for its screen.
	Frame(platform::WebFrame),
	/// To the app ([`HasWebViews::web_report`](crate::HasWebViews::web_report)).
	Report(WebReport),
	/// The page's context menu, for the window to show (Linux, and ABKit's
	/// pages on macOS and Windows).
	Menu(
		#[cfg_attr(
			not(any(target_os = "linux", target_os = "macos", windows)),
			expect(dead_code, reason = "no page asks the app for its menu there")
		)]
		platform::WebContextMenu,
	),
}

/// Platform → document web view report.
pub fn web_event(event: platform::WebViewEvent) -> WebIn {
	use platform::WebViewEvent as E;
	WebIn::Event(match event {
		E::Title(title) => WebEvent::Title(title),
		E::Url(url) => WebEvent::Url(url),
		E::Progress(p) => WebEvent::Progress(p),
		E::Failed(error) => WebEvent::Failed(error),
		E::Gone(why) => WebEvent::Gone(why),
		E::History { back, forward } => WebEvent::History { back, forward },
		E::Focus(focused) => WebEvent::Focus(focused),
		E::PointerFocus => WebEvent::PointerFocus,
		E::NewWindow(url) => WebEvent::NewWindow(url),
		E::SecurityKey => WebEvent::SecurityKey,
		E::MediaBlocked(hint) => WebEvent::MediaBlocked(hint),
		E::Icon(url) => WebEvent::Icon(url),
		E::Scrolled { y, down } => WebEvent::Scrolled { y, down },
		E::Painted => WebEvent::Painted,
		E::Snapshot(still) => return WebIn::Still(still),
		E::SnapshotFailed => WebEvent::SnapshotFailed,
		E::Frame(frame) => return WebIn::Frame(frame),
		E::Answer { call, result } => return WebIn::Report(WebReport::Answer { call, result }),
		E::Page(event) => return WebIn::Report(WebReport::Page(event)),
		E::ContextMenu(menu) => return WebIn::Menu(menu),
	})
}

/// Platform → document Web Inspector location.
pub fn web_inspector(inspector: platform::WebInspector) -> WebInspector {
	match inspector {
		platform::WebInspector::Page(url) => WebInspector::Page(url),
		platform::WebInspector::Unavailable(why) => WebInspector::Unavailable(why),
	}
}

/// Document → platform web view command.
pub const fn host_web_nav(nav: WebNav) -> platform::WebNav {
	match nav {
		WebNav::Back => platform::WebNav::Back,
		WebNav::Forward => platform::WebNav::Forward,
		WebNav::Reload => platform::WebNav::Reload,
		WebNav::Stop => platform::WebNav::Stop,
	}
}

/// Document → platform web view proxy.
pub fn host_web_proxy(proxy: &WebProxy) -> platform::WebProxy<'_> {
	platform::WebProxy {
		realm:    proxy.realm.as_deref(),
		protocol: proxy.protocol,
		host:     &proxy.host,
		port:     proxy.port,
		user:     &proxy.user,
		password: &proxy.password,
	}
}

/// Document → platform website data store.
pub const fn host_web_store(profile: &WebProfile) -> platform::WebStore<'_> {
	match profile {
		WebProfile::Default => platform::WebStore::Default,
		WebProfile::Named(name) => platform::WebStore::Named(name.as_str()),
		WebProfile::Private => platform::WebStore::Private,
	}
}
