//! Tern's built-in UI bundles: restricted Luau renderers for its own views
//! (Board, Procs), one source for every client. A native window runs a
//! bundle in a local [`Instance`]; a browser keeps only the keyed tree and
//! has the daemon that owns the view's data run a private VM of the same
//! source, matched by hash, over that host's connection alone. Either way
//! the view's provider hears the script's publications and events on its sink.
use serde_json::Value as Json;
use stencil_ui::{Document, NodeId};
use tern_plugins::replica::{self, ServiceSink};

use crate::session::{Session, hosts::HostId};

/// A built-in bundle compiled into every Tern build.
pub struct Bundle {
	/// Short name, for logs.
	pub name:         &'static str,
	/// The restricted Luau entry.
	pub source:       &'static str,
	/// Named outputs from model and reply hooks, bound by the native host.
	#[cfg(native)]
	pub publications: &'static [(&'static str, &'static str)],
	/// What a daemon grants the bundle when it renders it for a browser:
	/// capabilities over the daemon's own state (never the window's), and
	/// the pump its view thread runs after `poke` (callable from any
	/// thread) said a capability has news. `None`: no capabilities.
	pub daemon:       Option<DaemonGrants>,
}

#[cfg(native)]
impl Bundle {
	/// The local window and the daemon run the same entry with the same
	/// output ports. Browser requests identify this bundle by source hash.
	pub(crate) fn script(&self) -> replica::Source {
		replica::Source {
			publications: self.publications,
			builtin: true,
			..replica::Source::from(self.source)
		}
	}
}

/// Asks a daemon's bundled view thread to run a view's pump.
pub type Poke = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Builds a browser view's capabilities on the daemon's view thread: the
/// grants and the pump that publishes their news there.
pub type DaemonGrants = fn(Poke) -> DaemonGrant;

/// What a daemon grants one browser view of a bundle.
pub struct DaemonGrant {
	/// Capabilities over the daemon's own state.
	pub caps: replica::cap::Caps,
	/// Publishes the capabilities' news on the view thread, after `poke`.
	pub pump: std::rc::Rc<dyn Fn()>,
}

/// Every built-in bundle a daemon runs for a browser. A window can only ask
/// for these, by hash; nothing else executes on its behalf.
pub static BUNDLES: &[&Bundle] = &[&super::board::BOARD, &super::procs::UI];

/// One mounted built-in view.
pub struct BundledView {
	#[cfg(native)]
	instance: replica::Instance,
	#[cfg(wasm)]
	remote:   std::rc::Rc<remote::Remote>,
}

impl BundledView {
	/// Mount `bundle` under `parent` with its first model. `host` owns the
	/// data: a browser renders through that host's daemon only. `grants`
	/// (capabilities, leaves, icons) bind to this instance.
	#[cfg_attr(native, allow(unused_variables, reason = "the local VM needs no route"))]
	#[allow(clippy::too_many_arguments, reason = "route, place, source, model, sink and grants")]
	pub fn mount(
		doc: &mut Document,
		session: &Session,
		host: HostId,
		parent: NodeId,
		bundle: &'static Bundle,
		data: Json,
		sink: ServiceSink,
		grants: replica::cap::Host,
	) -> Result<Self, String> {
		#[cfg(native)]
		{
			let instance = replica::Instance::mount_with(bundle.script(), doc, parent, data, grants)?;
			instance.set_service_sink(sink);
			Ok(Self { instance })
		}
		#[cfg(wasm)]
		Ok(Self {
			remote: remote::Remote::mount(doc, session, host, parent, bundle, data, sink, grants)?,
		})
	}

	/// Render a new model.
	#[cfg_attr(native, allow(unused_variables, reason = "the local VM needs no route"))]
	pub fn update(&mut self, _doc: &mut Document, session: &Session, data: Json) {
		#[cfg(native)]
		if let Err(error) = self.instance.update(_doc, data) {
			tracing::debug!(%error, "bundled view faulted");
		}
		#[cfg(wasm)]
		self.remote.update(session, data);
	}

	/// Deliver a host-initiated UI event into the view VM so window actions run
	/// inside a normal `Script::event` turn (including its gesture guard for
	/// `click` / `keydown` / `submit` / `input` / `dblclick` / `drop`).
	#[cfg_attr(native, allow(unused_variables, reason = "the local VM needs no route"))]
	#[cfg_attr(wasm, allow(unused_variables, reason = "the remote VM owns its document"))]
	pub fn event(&mut self, doc: &mut Document, session: &Session, ev: &replica::UiEvent) -> bool {
		#[cfg(native)]
		{
			if let Err(error) = self.instance.event(doc, ev) {
				tracing::debug!(%error, "bundled view event faulted");
				return false;
			}
			true
		}
		#[cfg(wasm)]
		return self.remote.event(session, ev);
	}

	/// The node holding the view.
	pub fn root(&self) -> NodeId {
		#[cfg(native)]
		return self.instance.root();
		#[cfg(wasm)]
		return self.remote.root();
	}

	/// Approves a host-owned image for this view's canvases under `token`.
	#[cfg(native)]
	pub fn grant_image(
		&self,
		doc: &mut Document,
		token: String,
		key: stencil_ui::ImageKey,
	) -> Result<(), String> {
		self.instance.grant_image(doc, token, key)
	}

	/// Revokes a host-owned image grant previously approved under `token`.
	#[cfg(native)]
	pub fn revoke_image(&self, doc: &mut Document, token: &str) {
		self.instance.revoke_image(doc, token);
	}

	/// Retire the view, its VM and its timers.
	#[cfg_attr(native, allow(unused_variables, reason = "the local VM needs no route"))]
	pub fn unmount(self, doc: &mut Document, session: &Session) {
		#[cfg(native)]
		if let Err(error) = self.instance.unmount(doc) {
			tracing::debug!(%error, "bundled view unmount failed");
		}
		#[cfg(wasm)]
		self.remote.unmount(doc, session);
	}
}

/// A bundled view's frame from `host` (the session hears it).
#[cfg_attr(native, allow(unused_variables, reason = "native windows open no remote views"))]
pub(crate) fn deliver(host: HostId, view: u64, frame: replica::ViewFrame) {
	#[cfg(wasm)]
	remote::INBOX.with_borrow_mut(|q| q.push((host, view, frame)));
}

/// Apply arrived frames and reopen views whose connection changed (a
/// reconnect lost the daemon's private VM).
#[cfg_attr(native, allow(unused_variables, reason = "native windows open no remote views"))]
pub(crate) fn pump(doc: &mut Document, session: &Session) {
	#[cfg(wasm)]
	remote::pump(doc, session);
}

#[cfg(wasm)]
mod remote {
	use std::{
		cell::{Cell, RefCell},
		collections::HashMap,
		rc::{Rc, Weak},
	};

	use serde_json::Value as Json;
	use stencil_ui::{Document, NodeId};
	use tern_plugins::{
		catalog::UiBundle,
		replica::{self, ServiceSink, UiEvent, ViewFrame, ViewOp},
	};

	use super::Bundle;
	use crate::{
		daemon::client::Client,
		session::{Session, hosts::HostId},
	};

	thread_local! {
		static LIVE: RefCell<HashMap<u64, Weak<Remote>>> = RefCell::default();
		static NEXT: Cell<u64> = const { Cell::new(0) };
		pub(super) static INBOX: RefCell<Vec<(HostId, u64, ViewFrame)>> = const { RefCell::new(Vec::new()) };
	}

	pub(super) struct Remote {
		id:       u64,
		host:     HostId,
		hash:     String,
		tree:     RefCell<replica::Tree>,
		data:     RefCell<Json>,
		sink:     ServiceSink,
		route:    RefCell<Option<(Client, u64)>>,
		revision: Cell<u64>,
	}

	impl Remote {
		#[allow(clippy::too_many_arguments)]
		pub(super) fn mount(
			doc: &mut Document,
			session: &Session,
			host: HostId,
			parent: NodeId,
			bundle: &'static Bundle,
			data: Json,
			sink: ServiceSink,
			grants: replica::cap::Host,
		) -> Result<Rc<Self>, String> {
			let tree = replica::Tree::mount_with(doc, parent, grants)?;
			let id = NEXT.with(|n| {
				n.set(n.get() + 1);
				n.get()
			});
			let remote = Rc::new(Self {
				id,
				host,
				hash: UiBundle::content_hash(bundle.source),
				tree: RefCell::new(tree),
				data: RefCell::new(data),
				sink,
				route: RefCell::new(None),
				revision: Cell::new(0),
			});
			// The tree's bound events go to the daemon's VM, which answers
			// with operations and the script's sends.
			let weak = Rc::downgrade(&remote);
			remote
				.tree
				.borrow()
				.set_service_sink(Rc::new(move |ev: &UiEvent| {
					if let Some(r) = weak.upgrade() {
						r.send(&ViewOp::Input(ev.clone()));
					}
				}));
			LIVE.with_borrow_mut(|live| live.insert(id, Rc::downgrade(&remote)));
			remote.connect(session);
			Ok(remote)
		}

		pub(super) fn root(&self) -> NodeId {
			self.tree.borrow().root()
		}

		fn send(&self, op: &ViewOp) {
			if let Some((client, _)) = &*self.route.borrow() {
				client.bundled_view(self.id, op);
			}
		}

		/// Open the daemon's VM on a new connection, with the latest model.
		fn connect(&self, session: &Session) {
			let route = session.bundled_route(self.host);
			let fresh = match (&route, &*self.route.borrow()) {
				(Some((_, now)), Some((_, then))) => now != then,
				(Some(_), None) => true,
				(None, _) => false,
			};
			*self.route.borrow_mut() = route;
			if fresh {
				self.revision.set(0);
				let data = self.data.borrow().clone();
				self.send(&ViewOp::Open { bundle: self.hash.clone(), data });
			}
		}

		pub(super) fn update(&self, session: &Session, data: Json) {
			*self.data.borrow_mut() = data;
			if self.route.borrow().is_some() {
				self.send(&ViewOp::Model(self.data.borrow().clone()));
			}
			self.connect(session);
		}

		/// Deliver a host-initiated UI event to the daemon's VM.
		pub(super) fn event(&self, session: &Session, ev: &UiEvent) -> bool {
			self.connect(session);
			if self.route.borrow().is_none() {
				return false;
			}
			self.send(&ViewOp::Input(ev.clone()));
			true
		}

		pub(super) fn unmount(&self, doc: &mut Document, _session: &Session) {
			self.send(&ViewOp::Close);
			LIVE.with_borrow_mut(|live| live.remove(&self.id));
			let root = self.root();
			if doc.contains(root) {
				doc.remove(root);
			}
		}

		fn apply(&self, doc: &mut Document, frame: ViewFrame) {
			if frame.base != 0 && frame.base != self.revision.get() {
				// A missed frame: ask for the whole image again.
				self.revision.set(0);
				let data = self.data.borrow().clone();
				self.send(&ViewOp::Open { bundle: self.hash.clone(), data });
				return;
			}
			let mut tree = self.tree.borrow_mut();
			let r = if frame.base == 0 {
				tree.apply(doc, &frame.ops)
			} else {
				tree.patch(doc, &frame.ops)
			};
			drop(tree);
			if let Err(error) = r {
				tracing::warn!(view = self.id, %error, "bundled view frame rejected");
				return;
			}
			self.revision.set(frame.revision);
			for ev in &frame.sent {
				(self.sink)(ev);
			}
		}
	}

	pub(super) fn pump(doc: &mut Document, session: &Session) {
		let frames = INBOX.with_borrow_mut(std::mem::take);
		let live: Vec<Rc<Remote>> = LIVE.with_borrow_mut(|live| {
			live.retain(|_, w| w.strong_count() > 0);
			live.values().filter_map(Weak::upgrade).collect()
		});
		for (host, view, frame) in frames {
			if let Some(r) = live.iter().find(|r| r.id == view && r.host == host) {
				r.apply(doc, frame);
			}
		}
		for r in &live {
			r.connect(session);
		}
	}
}
