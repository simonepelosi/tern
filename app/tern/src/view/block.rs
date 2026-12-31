//! Pane implementations own their retained views and worker subscriptions.
//! Session bodies remain the wire/persistence representation.

use std::{any::Any, marker::PhantomData, rc::Rc};

use stencil_ui::{Document, NodeId};

use super::{
	Tern, board, canvas, disasm, notebook, procs, profiler,
	reactive::{self, Change, Phase, Reaction},
	sqlite,
};
use crate::session::{Pane, Session};

/// The two independently addressed surfaces of a pane.
#[derive(Clone, Copy)]
pub(super) struct Slots {
	pub body:  NodeId,
	pub glyph: NodeId,
	pub root:  NodeId,
}

/// What a factory mounts a pane's view with: the window's document, the
/// pane's slots, the session, the pane, and what [`Factory::prepare`] read
/// from the window first (the session's pane is never cloned for it).
pub(super) struct MountCx<'a> {
	pub ui:       &'a mut Document,
	pub slots:    Slots,
	/// `.tn-stage`, for layers a view lays above the panes.
	pub stage:    NodeId,
	pub session:  &'a Session,
	pub pane:     &'a Pane,
	pub prepared: Option<Box<dyn Any>>,
	/// The window's capability registry ([`Tern::capabilities`]).
	pub caps:     &'a tern_plugins::replica::cap::Caps,
	/// Plugin gesture feedback for the next tick ([`Tern::replica_feel`]).
	pub feel:     &'a std::rc::Rc<std::cell::Cell<bool>>,
}

impl MountCx<'_> {
	/// Marks the pane as `class` with `icon` in its header's glyph.
	pub fn chrome(&mut self, icon: tern_icons::Icon, class: &str) {
		super::stage::patch_glyph(self.ui, self.slots.glyph, icon);
		self.ui.add_class(self.slots.root, class);
	}

	/// What [`Factory::prepare`] gave, as the `T` it returned.
	pub fn prepared<T: 'static>(&mut self) -> T {
		*self
			.prepared
			.take()
			.and_then(|p| p.downcast::<T>().ok())
			.expect("the factory's prepare")
	}
}

/// A stage owns one provider per view type, not one per pane. Providers also
/// serve clients without a pane (plugins, Carly, status widgets) and retire
/// shared resources after their last pane closes.
struct Provider<V>(PhantomData<V>);

impl<V: 'static> Reaction for Provider<V> {
	type Props = fn(&mut Tern);

	const PHASE: Phase = Phase::Providers;

	fn react(app: &mut Tern, _: NodeId, sync: &Self::Props, _: Change) {
		sync(app);
	}
}

/// Install once, in producer order. Pane reactions run after all providers.
pub(super) fn install(ui: &mut Document, stage: NodeId) {
	reactive::install::<Provider<board::BoardView>>(ui, stage, board::sync_provider);
	reactive::install::<Provider<procs::ProcsView>>(ui, stage, procs::sync_provider);
	reactive::install::<Provider<sqlite::SqliteView>>(ui, stage, sqlite::sync_provider);
	reactive::install::<Provider<notebook::NotebookView>>(ui, stage, notebook::sync_provider);
	reactive::install::<Provider<canvas::CanvasBlockView>>(ui, stage, canvas::sync_provider);
	reactive::install::<Provider<profiler::ProfilerView>>(ui, stage, profiler::sync_provider);
	reactive::install::<Provider<disasm::DisasmView>>(ui, stage, disasm::sync_provider);
}

/// Shared inputs must land before status widgets, tab cards and plugin
/// continuations read them. Pane-only subscriptions belong to their mounts.
pub(super) fn subscribe(app: &mut Tern, owner: NodeId) {
	board::subscribe(app, owner);
	procs::subscribe(app, owner);
}

/// What a view tells its pane's header, which shows it in turn in the view's
/// own toolbar (a file block's `Ln 12, Col 4` and saving ring).
pub(super) struct Head {
	/// Whether it is saving, and its facts.
	pub read: fn(&dyn Any, &Document) -> (bool, String),
	/// Shows `facts` in its toolbar.
	pub show: fn(&mut dyn Any, &mut Document, &str),
}

pub(super) struct Factory {
	pub accepts: fn(&Session, &Pane) -> bool,
	/// Reads what the mount needs from the window before the document is
	/// borrowed for it ([`MountCx::prepared`]).
	pub prepare: Option<fn(&mut Tern, u64) -> Box<dyn Any>>,
	pub mount:   fn(MountCx<'_>) -> Box<dyn Any>,
	/// A reaction installed on this pane instance at mount.
	pub sync:    Option<fn(&mut Tern, u64)>,
	pub detach:  Option<fn(&mut Tern, u64)>,
	/// Hands the focused pane's keys to its view ([`take_keys`]).
	pub focus:   Option<fn(&mut Tern, u64)>,
	/// Runs once the frame is laid out, while the pane is drawn.
	pub fit:     Option<fn(&mut Tern, u64)>,
	pub head:    Option<&'static Head>,
	pub phone:   Option<super::phone_nav::Levels>,
}

impl Factory {
	pub fn mount(&'static self, cx: MountCx<'_>) -> Mounted {
		if let Some(sync) = self.sync {
			reactive::install::<Mounted>(cx.ui, cx.slots.root, (cx.pane.id, sync));
		}
		Mounted { factory: self, state: (self.mount)(cx) }
	}
}

const FACTORIES: &[&Factory] = &[
	&super::board::FACTORY,
	&super::procs::FACTORY,
	&super::replica::FACTORY,
	&super::chooser::FACTORY,
	&super::carly::block::FACTORY,
	&super::screen::FACTORY,
	&super::sqlite::FACTORY,
	&super::notebook::FACTORY,
	&super::canvas::FACTORY,
	&super::workplane::FACTORY,
	&super::profiler::FACTORY,
	&super::disasm::FACTORY,
	&super::explorer::FACTORY,
	&super::git::FACTORY,
	&super::github::FACTORY,
	&super::browser::FACTORY,
	&super::file::FACTORY,
];

pub(super) fn factory(session: &Session, pane: &Pane) -> Option<&'static Factory> {
	FACTORIES
		.iter()
		.copied()
		.find(|f| (f.accepts)(session, pane))
}

/// A [`Factory::focus`] for view `T`, whose own target takes the pane's keys
/// unless something in its block (a field, a popover, its bar) holds them.
pub(super) fn take_keys<T: 'static>(
	app: &mut Tern,
	id: u64,
	holds: fn(&T, &Document) -> bool,
	focus: fn(&T, &mut Document),
) {
	let Tern { ui, stage, .. } = app;
	if let Some(view) = stage.registered::<T>(id)
		&& !holds(view, ui)
	{
		focus(view, ui);
	}
}

pub(super) struct Mounted {
	pub factory: &'static Factory,
	pub state:   Box<dyn Any>,
}

impl Reaction for Mounted {
	type Props = (u64, fn(&mut Tern, u64));

	const PHASE: Phase = Phase::Blocks;
	const SCREENS: bool = true;

	fn react(app: &mut Tern, owner: NodeId, &(id, sync): &Self::Props, _: Change) {
		// The exiting pane may still be sliding out when its id is reused.
		if app.stage.pane_root(id) == Some(owner) {
			sync(app, id);
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::{AtomicUsize, Ordering};

	use stencil_ui::Tag;

	use super::{Provider, reactive};
	use crate::view::Tern;

	static PROVIDER_CALLS: AtomicUsize = AtomicUsize::new(0);

	fn count_provider(_app: &mut Tern) {
		PROVIDER_CALLS.fetch_add(1, Ordering::Relaxed);
	}

	#[test]
	fn provider_skips_screen_only_renders_and_runs_on_full_renders() {
		let mut app = Tern::new(crate::session::Session::new(
			crate::settings::Settings::default(),
			std::env::temp_dir(),
			true,
		));
		app.render();
		app.drain_deferred();
		let host = app.ui.create(Tag::Div);
		let body = app.ui.body();
		app.ui.append(body, host);
		PROVIDER_CALLS.store(0, Ordering::Relaxed);
		reactive::install::<Provider<()>>(&mut app.ui, host, count_provider);
		app.drain_deferred();
		assert_eq!(PROVIDER_CALLS.load(Ordering::Relaxed), 1, "initial install runs provider");

		PROVIDER_CALLS.store(0, Ordering::Relaxed);
		app.render_screens();
		assert_eq!(
			PROVIDER_CALLS.load(Ordering::Relaxed),
			0,
			"screen-only render must not run non-terminal block Provider<V>"
		);

		app.render();
		assert_eq!(PROVIDER_CALLS.load(Ordering::Relaxed), 1, "full render still runs Provider<V>");
	}
}

/// Dispatch snapshots can survive a render initiated by a callback. Only
/// changing the set of pane instances copies the list; input/frame paths never
/// build it.
#[derive(Default, Clone)]
pub(super) struct MountedSet {
	mounts: Rc<Vec<(u64, &'static Factory)>>,
}

impl MountedSet {
	pub fn insert(&mut self, id: u64, f: &'static Factory) {
		Rc::make_mut(&mut self.mounts).push((id, f));
	}

	pub fn retain(&mut self, mut keep: impl FnMut(u64) -> bool) {
		Rc::make_mut(&mut self.mounts).retain(|(id, _)| keep(*id));
	}

	pub fn detach_missing(&self, app: &mut Tern, keep: impl Fn(u64) -> bool) {
		for &(id, f) in self.mounts.iter() {
			if !keep(id)
				&& let Some(detach) = f.detach
			{
				detach(app, id);
			}
		}
	}

	/// The factory of mounted pane `id`.
	pub fn factory(&self, id: u64) -> Option<&'static Factory> {
		self.mounts.iter().find(|(m, _)| *m == id).map(|(_, f)| *f)
	}

	/// Fits the drawn panes' views once the frame is laid out.
	pub fn fit(&self, app: &mut Tern, drawn: &[u64]) {
		for &(id, f) in self.mounts.iter() {
			if let Some(fit) = f.fit
				&& drawn.contains(&id)
			{
				fit(app, id);
			}
		}
	}
}
