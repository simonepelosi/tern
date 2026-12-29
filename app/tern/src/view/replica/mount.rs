//! Window-owned plugin UI mounts: a window entry's `tern.ui.mount` puts its
//! plugin's UI bundle in one of the window's named slots (sidebar, widget
//! bar, popover, modal, panel, menu) or in one of its own command lens blocks,
//! with no pane behind it. The mount hangs under a window-wide host, so
//! switching tabs never hides it; it lives as long as the window entry's VM,
//! its lens block or its dismissal allow (`plugins::window::mounts` keeps the
//! books).
//!
//! A mount names one of its package's `[ui.<name>]` entries and reaches
//! what that entry may: the capabilities the user approved for it, leased
//! to this mount on its host's connection, and native leaves (a terminal
//! mirror, a private page) the user picks from that connection's panes,
//! exactly as a pane's instance does. The lease and the leaves end with the
//! mount, a reload or a reconnect.

use std::rc::Rc;

use serde_json::Value as Json;
use stencil_ui::{
	Document, NodeId,
	top_layer::{InputTrap, KeyScope, LayerTier},
};
use tern_plugins::{
	catalog::UiBundle,
	replica::{
		Instance, ServiceSink,
		slots::{self, Slot},
	},
};

use super::providers::{Leaves, Recipient, TextLook, link_incarnation, metrics};
use crate::{
	session::{
		Session,
		hosts::{self, HostId},
	},
	view::Tern,
};

/// Where a window-owned mount attaches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
	/// One of the window's slots (never a pane's or a lens's).
	Window(Slot),
	/// The newest block of the owning plugin's lens `lens` in pane `pane`,
	/// taken when the mount opens: the mount keeps that block, never moving
	/// to a later one.
	Lens {
		/// The pane showing the block.
		pane: u64,
		/// The plugin's lens id (`[[lenses]] id`).
		lens: String,
	},
}

impl Target {
	/// The slot the target names.
	pub(crate) const fn slot(&self) -> Slot {
		match self {
			Self::Window(slot) => *slot,
			Self::Lens { .. } => Slot::Lens,
		}
	}

	/// Whether the target waits for the shell: window entries load before
	/// it mounts its slots.
	pub(crate) fn waits(&self, app: &Tern) -> bool {
		matches!(self, Self::Window(slot) if slots::resolve(&app.ui, app.ui.body(), *slot).is_none())
	}
}

/// Why a mount went without its window entry asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gone {
	/// Escape, or a press outside a popover or menu.
	Dismissed,
	/// Its host left the window: its lens block closed, its pane went.
	Detached,
}

impl Gone {
	/// The reason a window entry's `closed` handler reads.
	pub(crate) const fn name(self) -> &'static str {
		match self {
			Self::Dismissed => "dismissed",
			Self::Detached => "detached",
		}
	}
}

/// One live mount: its own restricted VM and the subtree it owns.
pub(crate) struct Mount {
	/// The host it opened in: the slot's, the block's for a lens.
	host:              NodeId,
	/// The `.plugin-mount` the instance renders into.
	parent:            NodeId,
	instance:          Instance,
	/// The connection its capabilities and leaves come from: this machine's
	/// for a window slot, the pane's host for a lens block.
	on:                HostId,
	/// That connection's incarnation when it mounted.
	connection:        Option<u64>,
	/// The entry's native resource policy.
	policy:            tern_plugins::catalog::NativeResources,
	/// Its capability lease and the names it holds.
	lease:             Rc<tern_plugins::replica::cap::Access>,
	/// Its native leaves.
	pub(super) leaves: Leaves,
	/// Who its leaves are for.
	recipient:         Recipient,
}

impl Mount {
	/// Mounts plugin `plugin`'s `bundle` as its mount `id` at `target`,
	/// starting from `model`. Events the bundle sends go to `sink`; `gone`
	/// hears a floating mount's dismissal (which no longer only hides it) and
	/// its subtree leaving the window, including by [`Self::retire`].
	///
	/// # Errors
	/// The target is not in the window (the pane or its lens block is gone),
	/// or the bundle does not start.
	pub(crate) fn open(
		app: &mut Tern,
		plugin: &str,
		id: &str,
		target: &Target,
		bundle: &UiBundle,
		model: Json,
		sink: ServiceSink,
		gone: Rc<dyn Fn(Gone)>,
	) -> Result<Self, String> {
		let slot = target.slot();
		let host = host(app, plugin, target)
			.ok_or_else(|| format!("{} is not in this window", slot.name()))?;
		let (on, pane) = match target {
			Target::Window(_) => (hosts::LOCAL, None),
			Target::Lens { pane, .. } => (hosts::host_of(*pane), Some(*pane)),
		};
		let doc = &mut app.ui;
		let parent = super::mount_host(doc);
		doc.set_attr(parent, "data-plugin", plugin.to_owned());
		doc.set_attr(parent, "data-ui", bundle.name.clone());
		doc.set_attr(parent, "data-mount", id.to_owned());
		doc.set_attr(parent, "data-slot", slot.name());
		doc.append(host, parent);
		// Native leaves come from the model's `nativeLeaves`, each one a
		// source the user picks on this mount's connection.
		let recipient =
			Recipient::Mount { plugin: plugin.to_owned(), id: id.to_owned(), host: on };
		let mut leaves = Leaves::default();
		let leases = match leaves.sync(
			&mut app.ui,
			&recipient,
			&model,
			bundle.native_resources,
			look(&app.session),
			None,
		) {
			Ok(leases) => leases,
			Err(error) => {
				leaves.clear(&mut app.ui);
				app.ui.remove(parent);
				return Err(error);
			},
		};
		let lease = super::lease(&app.session, plugin, bundle, on, pane);
		// The entry's own images, owned by the mount node: they go with it.
		let mut leases = leases;
		super::grant_images(&mut app.ui, parent, bundle, &mut leases);
		let grants = super::host(leases, app.capabilities.lease(lease.clone()), &app.replica_feel);
		let doc = &mut app.ui;
		let instance = match Instance::mount_with(super::source(bundle), doc, parent, model, grants) {
			Ok(instance) => instance,
			Err(error) => {
				lease.revoke();
				leaves.clear(doc);
				doc.remove(parent);
				return Err(error);
			},
		};
		for event in instance.drain_service_events() {
			sink(&event);
		}
		instance.set_service_sink(sink);
		let detached = Rc::clone(&gone);
		doc.on_unmount(parent, move || detached(Gone::Detached));
		if slot.floats() {
			match slot {
				Slot::Modal => doc.show_top_layer(parent, LayerTier::Modal, InputTrap::Modal),
				Slot::Menu => {
					doc.show_top_layer(parent, LayerTier::Menu, InputTrap::OverStage);
					doc.set_layer_light_dismiss(parent, None);
				},
				// A sheet's tier: under every popover, menu and modal band, so
				// a dialog open when it mounts keeps its input and Escape.
				Slot::Panel => {
					doc.show_top_layer(parent, LayerTier::Sheet, InputTrap::None);
					doc.set_native_hole(parent, true);
				},
				_ => {
					doc.show_top_layer(parent, LayerTier::Popover, InputTrap::OverStage);
					doc.set_layer_light_dismiss(parent, None);
				},
			}
			// As Tern's own popovers and menus: the layer owns Escape, which a
			// focused terminal hands back to the window instead of typing it. A
			// panel traps no input, so Escape stays with what has focus.
			if slot != Slot::Panel {
				doc.set_layer_key_scope(parent, KeyScope::Local);
			}
			app.ui
				.on_layer_dismiss(parent, move |_| gone(Gone::Dismissed));
		}
		let connection = link_incarnation(&app.session, on);
		Ok(Self {
			host,
			parent,
			instance,
			on,
			connection,
			policy: bundle.native_resources,
			lease,
			leaves,
			recipient,
		})
	}

	/// Hands the bundle a new model (its leaves first); a script fault shows
	/// in the mount.
	pub(crate) fn update(&mut self, ui: &mut stencil_ui::Document, session: &Session, model: Json) {
		if let Err(error) = self.leaves.sync(
			ui,
			&self.recipient,
			&model,
			self.policy,
			look(session),
			Some(&mut self.instance),
		) {
			tracing::warn!(%error, "plugin window mount leaves rejected");
			self.leaves.clear(ui);
		}
		if let Err(error) = self.instance.update(ui, model) {
			tracing::warn!(%error, "plugin window mount update failed");
		}
	}

	/// Keeps its shared leaves live: a source that went or a reconnect
	/// releases them.
	pub(crate) fn refresh(&mut self, ui: &mut stencil_ui::Document, session: &Session) {
		if !self.instance.enabled() {
			self.leaves.stop_sharing(ui);
			return;
		}
		self.leaves.refresh(ui, session, self.on, true, None);
	}

	/// Whether its lease no longer matches: its connection came back as
	/// another incarnation, or the user's approvals changed. Such a mount
	/// is retired and opened again with a fresh lease.
	pub(crate) fn stale(&self, session: &Session, bundle: &UiBundle) -> bool {
		let approved = session.plugin_approvals(self.on, &self.lease.plugin, &bundle.name);
		link_incarnation(session, self.on) != self.connection
			|| tern_plugins::replica::cap::authorize(&bundle.capabilities, approved)
				!= self.lease.names()
	}

	/// The connection its leaves come from.
	pub(crate) const fn host_id(&self) -> HostId {
		self.on
	}

	/// That connection's incarnation when it mounted.
	pub(super) const fn connection(&self) -> Option<u64> {
		self.connection
	}

	/// The entry's native resource policy.
	pub(super) const fn policy(&self) -> tern_plugins::catalog::NativeResources {
		self.policy
	}

	/// Whether its VM runs (not faulted or disabled).
	pub(super) fn enabled(&self) -> bool {
		self.instance.enabled()
	}

	/// Whether its host is still in the window: a lens block that closed,
	/// or a pane that went, takes the mount with it.
	pub(crate) fn attached(&self, doc: &Document) -> bool {
		doc.contains(self.host) && doc.contains(self.parent)
	}

	/// Stops its VM, ends its lease and leaves, and removes its subtree (and
	/// its layer). Focus it held and no layer gave back returns to the pane
	/// (a panel or sidebar field records no opener, as a modal does).
	pub(crate) fn retire(mut self, app: &mut Tern) {
		let doc = &mut app.ui;
		let owned = doc
			.focused()
			.is_some_and(|f| doc.inclusive_ancestors(f).any(|n| n == self.parent));
		self.lease.revoke();
		self.leaves.clear(doc);
		if doc.contains(self.parent) {
			doc.hide_top_layer(self.parent);
		}
		if let Err(error) = self.instance.unmount(doc) {
			tracing::warn!(%error, "plugin window mount unmount failed");
		}
		if doc.contains(self.parent) {
			doc.remove(self.parent);
		}
		if owned && app.ui.focused().is_none() {
			crate::view::stage::focus_grid(app);
		}
	}
}

/// Makes `to` the window's host for `slot` and moves the live mounts there in
/// order, their VMs, leases and nodes kept: the phone shell trades `#sidebar`
/// for its drawer ([`crate::view::phone::apply`]).
pub(crate) fn rehost(doc: &mut Document, slot: Slot, to: NodeId) {
	let body = doc.body();
	let from = slots::resolve(doc, body, slot);
	slots::register(doc, body, slot, to);
	let Some(from) = from else { return };
	let mounts: Vec<NodeId> = doc
		.children(from)
		.iter()
		.copied()
		.filter(|&node| doc.has_class(node, "plugin-mount"))
		.collect();
	for mount in mounts {
		doc.append(to, mount);
	}
}

/// How the window draws text in a leaf.
fn look(session: &Session) -> TextLook {
	TextLook {
		cell: metrics(session),
		font: session.settings.font_size,
		tab:  session.settings.surface_tab_width,
	}
}

/// The node `target` mounts under for plugin `plugin`, when it is in the
/// window. A lens target resolves only the plugin's own lens blocks, from
/// the block up, so another pane's or plugin's block is never a candidate.
fn host(app: &Tern, plugin: &str, target: &Target) -> Option<NodeId> {
	let doc: &Document = &app.ui;
	match target {
		Target::Window(slot) => slots::resolve(doc, doc.body(), *slot),
		Target::Lens { pane, lens } => {
			let root = app.stage.pane_root(*pane)?;
			let role = format!(".sf-block[data-role=\"lens.plugin.{plugin}.{lens}\"]");
			let block = *doc.query_all_in(root, &role).ok()?.last()?;
			slots::resolve(doc, block, Slot::Lens)
		},
	}
}
