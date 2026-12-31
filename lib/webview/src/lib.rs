//! Web views for Stencil documents (Electron's `WebContentsView`): an
//! element whose box shows a web page drawn by the system's browser engine,
//! as a `stencil-window` extension ([`WebViews`]).
//!
//! The document side ([`WebDocument`], implemented for
//! [`Document`](stencil_ui::Document)) keeps one [`WebSlot`] per element
//! showing a page as that element's native view slot: the address to show, the
//! page's store, zoom and isolation, what the app asks of it (history, focus, a
//! still, the Web Inspector) and what it reported last. What a page reports
//! reaches its element as [`EventKind::Native`](stencil_ui::EventKind::Native)
//! carrying a [`WebEvent`] ([`WebEvent::of`]).
//!
//! The [`WebViews`] extension, registered by apps that show pages
//! (`#[app(extensions = [..., stencil_webview::WebViews])]`), keeps one
//! native view per slot in step with the document after every event, wake
//! and frame: it creates, loads, navigates, focuses and destroys them, and
//! stages their geometry (where the element shows, its corners, clip,
//! opacity, pointer events and the holes painting above it) with each frame
//! so it goes out in the transaction the frame presents in. On Linux, where
//! the engines show none, it has the window draw the context menu a page
//! asks for and carries its rows out on the page. Headless there are no
//! pages: its `webview SELECTOR title|url|…` command plays a page's reports,
//! and `stats` lists the slots (`webviews`).
//!
//! An app driving its pages ([`call`]: scripts, captures, trusted input,
//! cookies, …) implements [`HasWebViews`] and lists [`service`] in its
//! `Doc::SERVICES`: the extension hands the calls it queues to the pages and
//! delivers their answers and the driven pages' own reports. The control
//! channel's `webcall SELECTOR JSON` calls a page directly (answered to the
//! channel alone), and `webreports SELECTOR` lists what an element's driven
//! page reported lately.

pub mod call;
#[cfg(native)]
mod commands;
mod convert;
mod extension;
mod i18n;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod page_menu;
mod screen;
mod slot;
mod views;

use std::any::Any;

pub use call::{WebCalls, WebReport};
pub use extension::WebViews;
pub use slot::{
	WebAddresses, WebCapture, WebDocument, WebEvent, WebInspector, WebLayer, WebNav, WebNeeds,
	WebProfile, WebProxy, WebProxyProtocol, WebRequests, WebRoute, WebSlot, deliver,
};
use stencil_ui::NodeId;

/// A document that drives its web views' pages ([`call`]): it keeps the
/// calls it queues and hears what its pages tell it. Listed in the
/// document's `Doc::SERVICES` through [`service`].
pub trait HasWebViews {
	/// The calls the app queued on its web views' pages: the extension hands
	/// them to the pages after every event, wake and frame. Headless, where
	/// no page shows, each is answered with an error.
	fn web_calls(&mut self) -> Option<&mut WebCalls> {
		None
	}

	/// Element `node`'s web view told the app something: its native view
	/// opened, a call's answer, or what its driven page reported on its own
	/// (every driver).
	fn web_report(&mut self, _node: NodeId, _report: WebReport) {}
}

/// How the extension finds a document's [`HasWebViews`] among its services
/// ([`service`]).
pub(crate) struct WebService(pub(crate) fn(&mut dyn Any) -> Option<&mut dyn HasWebViews>);

/// The service entry for a document of type `T` driving its pages.
struct Cast<T>(std::marker::PhantomData<T>);

impl<T: HasWebViews + 'static> Cast<T> {
	/// `T`'s entry.
	const SERVICE: stencil_window::Service = &WebService(cast::<T>);
}

/// `doc` as a `T`'s [`HasWebViews`], when it is a `T`.
fn cast<T: HasWebViews + 'static>(doc: &mut dyn Any) -> Option<&mut dyn HasWebViews> {
	doc.downcast_mut::<T>()
		.map(|doc| doc as &mut dyn HasWebViews)
}

/// The entry a document of type `T` lists in its `Doc::SERVICES` so the
/// [`WebViews`] extension reaches its [`HasWebViews`].
#[must_use]
pub const fn service<T: HasWebViews + 'static>() -> stencil_window::Service {
	Cast::<T>::SERVICE
}
