//! A document never borrows the window. Mounted components read their inputs in
//! the document pass and return host effects to the window that issued the
//! pass.

use std::{
	cell::{Cell, RefCell},
	collections::VecDeque,
	convert::Infallible,
	rc::{Rc, Weak},
};

use stencil_ui::{Document, NodeId, RetainedComponent, Sheet};

use super::{ActivePane, SessionVersion, ShellMode, Tern, Theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
	Full,
	Screens,
}

/// The barriers where a host input becomes available. Within a barrier the
/// composition order wins, independent of DOM depth or scheduler hash order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Phase {
	Layout,
	Summon,
	Stage,
	DocumentBindings,
	FilePanes,
	Documents,
	Providers,
	Blocks,
	Details,
	Overlays,
	Effects,
	Dialogs,
}

/// A host-local edit has no session revision (a menu or draft, for example).
/// Output is an independent subscription, never a fake session version.
#[derive(PartialEq)]
struct Local;
#[derive(PartialEq)]
struct Output;

#[derive(Clone, Copy)]
pub(super) enum Input {
	Session,
	Mode,
	Theme,
	Pane,
	Local,
}

impl Input {
	fn subscribe(self, doc: &mut Document, owner: NodeId) {
		match self {
			Self::Session => {
				doc.use_context::<SessionVersion>(owner);
			},
			Self::Mode => {
				doc.use_context::<ShellMode>(owner);
			},
			Self::Theme => {
				doc.use_context::<Theme>(owner);
			},
			Self::Pane => {
				doc.use_context::<ActivePane>(owner);
			},
			Self::Local => {
				doc.use_context::<Local>(owner);
			},
		}
	}
}

/// A presentation attached to an existing host. The owner and concrete type
/// identify one instance. Its DOM actions belong on that host or its children.
pub(super) trait Reaction: 'static {
	type Props: Clone + 'static;
	const PHASE: Phase;
	const SCREENS: bool = false;
	/// A view can narrow its dependencies further, including to only
	/// `SCREENS` and its own actions by selecting an empty slice.
	const INPUTS: &'static [Input] = {
		use Input::*;
		match Self::PHASE {
			Phase::Providers => &[Session, Local],
			// The stage produces ActivePane; don't feed its result back to it.
			Phase::Stage | Phase::DocumentBindings => &[Session, Mode, Theme, Local],
			Phase::Effects | Phase::Dialogs => &[Session, Pane, Local],
			_ => &[Session, Mode, Theme, Pane, Local],
		}
	};
	const SHEET: Option<(&'static str, &'static Sheet)> = None;
	const SKINS: &'static [Sheet] = &[];
	fn react(app: &mut Tern, owner: NodeId, props: &Self::Props, change: Change);
}

type Task = Box<dyn FnOnce(&mut Tern)>;

/// A queued host action and whether the views it may change are unknown.
struct Queued {
	untracked: bool,
	task:      Task,
}

/// No callback table: only effects produced by currently dirty components are
/// in flight. They carry neither references to the app nor copies of its data.
struct Pending {
	phase:  Phase,
	order:  usize,
	owner:  NodeId,
	change: Change,
	apply:  fn(&mut Tern, NodeId, usize, Change),
}

#[derive(Default)]
pub(super) struct Channel {
	events:      RefCell<VecDeque<Queued>>,
	/// An untracked action ran and no full presentation started since.
	stale:       Cell<bool>,
	views:       RefCell<Vec<Pending>>,
	mount_order: Cell<usize>,
	draining:    Cell<bool>,
	presenting:  Cell<bool>,
	screens:     Cell<bool>,
	through:     Cell<Option<(Phase, usize)>>,
	again:       Cell<Option<Change>>,
}

pub(super) fn init(app: &mut Tern) {
	let root = app.ui.root();
	app.ui.set_state(root, Rc::downgrade(&app.effects));
	app.ui.provide(root, Local);
	app.ui.provide(root, Output);
	provide(app);
}

fn channel(doc: &Document) -> Rc<Channel> {
	doc.state::<Weak<Channel>>(doc.root())
		.and_then(Weak::upgrade)
		.expect("Tern window has not bound this document")
}

/// Sends a host action from a document handler to its owning window. A nested
/// action is picked up by the same drain, never during the document callback.
///
/// Nothing tells the window which views read what the action changes, so the
/// drain that runs it presents every view again, as a full [`Tern::render`],
/// before the window decides on its frame. An action a presentation queued
/// is that presentation's own effect and does not start another one.
pub(crate) fn defer(doc: &mut Document, task: impl FnOnce(&mut Tern) + 'static) {
	let host = channel(doc);
	let untracked = !host.presenting.get();
	queue(doc, &host, untracked, Box::new(task));
}

/// [`defer`] for an action that renders what it changes itself: service
/// subscribers, the window's own poll timers and fills that patch the DOM
/// they were asked for (virtual list rows), whose results must not cost a
/// full presentation.
pub(crate) fn defer_tracked(doc: &mut Document, task: impl FnOnce(&mut Tern) + 'static) {
	let host = channel(doc);
	queue(doc, &host, false, Box::new(task));
}

fn queue(doc: &mut Document, host: &Channel, untracked: bool, task: Task) {
	let mut events = host.events.borrow_mut();
	if events.is_empty() && !host.draining.get() {
		doc.wake_at(doc.now);
	}
	events.push_back(Queued { untracked, task });
}

struct Reset<'a>(&'a Cell<bool>);

impl Drop for Reset<'_> {
	fn drop(&mut self) {
		self.0.set(false);
	}
}

impl Tern {
	/// An app edit made outside any deferred action (a native menu, a
	/// system event): the next drain presents every view again, as it does
	/// after one ([`defer`]).
	pub(crate) fn edited(&mut self) {
		if !self.effects.stale.replace(true) {
			self.ui.wake_at(self.ui.now);
		}
	}

	/// [`Tern::render`] for what a service delivery heard (session news, a
	/// file read or lookup that ended, plugin effects): inside a drain it
	/// joins the drain's one trailing full presentation, as an untracked
	/// action does, so the deliveries of one turn present every view once
	/// rather than once each. Elsewhere it renders now.
	///
	/// Only for a delivery's last step: nothing after it in the same drain
	/// may read the views it changes before that trailing presentation.
	pub(crate) fn render_heard(&mut self) {
		let host = &self.effects;
		if host.draining.get() && !host.presenting.get() {
			host.stale.set(true);
		} else {
			self.render();
		}
	}

	pub(crate) fn drain_deferred(&mut self) {
		let host = self.effects.clone();
		if host.presenting.get() || host.draining.replace(true) {
			return;
		}
		let _drain = Reset(&host.draining);
		loop {
			let Some(Queued { untracked, task }) = host.events.borrow_mut().pop_front() else {
				break;
			};
			// A full render the action makes itself clears this again.
			if untracked {
				host.stale.set(true);
			}
			task(self);
		}
		// Owner invalidations and changed contexts can arrive via a worker,
		// timer, action or ordinary document frame without a Tern::render.
		{
			let _span = tracing::trace_span!("render_components").entered();
			self.ui.render_components();
		}
		if host.stale.get() {
			// Covers a pending screens request too.
			render(self, Change::Full);
		} else if let Some(change) = host.again.take() {
			render(self, change);
		} else if !host.views.borrow().is_empty() {
			run(self, None);
		}
		if !host.events.borrow().is_empty() {
			self.ui.wake_at(self.ui.now);
		}
	}
}

struct Mounted<V: Reaction> {
	props:      V::Props,
	order:      usize,
	host:       Rc<Channel>,
	subscribed: bool,
}

impl<V: Reaction> RetainedComponent for Mounted<V> {
	type Action = Infallible;
	type Props<'a> = V::Props;
	type State = Self;

	const SHEET: Option<(&'static str, &'static Sheet)> = V::SHEET;
	const SKINS: &'static [Sheet] = V::SKINS;

	fn mount(doc: &mut Document, owner: NodeId, props: V::Props) -> (NodeId, Self) {
		let host = channel(doc);
		let order = host.mount_order.get();
		host.mount_order.set(order + 1);
		(owner, Self { props, order, host, subscribed: false })
	}

	fn patch(_: &mut Document, _: NodeId, state: &mut Self, props: V::Props) {
		state.props = props;
	}

	fn render(doc: &mut Document, owner: NodeId, state: &mut Self) {
		// Subscriptions follow the owner when it moves. Only the initial
		// render needs to walk up the tree to bind these static inputs.
		if !state.subscribed {
			let mut local = false;
			let mut session = false;
			for &input in V::INPUTS {
				local |= matches!(input, Input::Local);
				session |= matches!(input, Input::Session);
				input.subscribe(doc, owner);
			}
			// A local edit may share a presentation with a session edit.
			// In that case the session provision itself carries both.
			if local && !session {
				Input::Session.subscribe(doc, owner);
			}
			if V::SCREENS {
				doc.use_context::<Output>(owner);
			}
			state.subscribed = true;
		}
		let host = &state.host;
		// Only subscribers to Output receive a screen presentation. An
		// independently invalidated owner still keeps its normal update.
		let change = if host.screens.get() && V::SCREENS {
			Change::Screens
		} else {
			Change::Full
		};
		let mut views = host.views.borrow_mut();
		let key = (V::PHASE, state.order);
		let at = views.partition_point(|v| (v.phase, v.order) > key);
		if let Some(pending) = views.get_mut(at)
			&& (pending.phase, pending.order) == key
		{
			if change == Change::Full {
				pending.change = change;
			}
			return;
		}
		if views.is_empty() && !host.presenting.get() && !host.draining.get() {
			doc.wake_at(doc.now);
		}
		views.insert(at, Pending {
			phase: V::PHASE,
			order: state.order,
			owner,
			change,
			apply: |app, node, order, change| {
				let Some(view) = app.ui.component_state::<Self>(node) else {
					return;
				};
				if view.order != order || !Rc::ptr_eq(&view.host, &app.effects) {
					return;
				}
				let props = view.props.clone();
				V::react(app, node, &props, change);
			},
		});
	}
}

pub(super) fn install<V: Reaction>(doc: &mut Document, owner: NodeId, props: V::Props) {
	doc.mount_component::<Mounted<V>>(owner, props);
}

/// Publish structural identity that can change during a stage mount or retire
/// without advancing the session revision.
pub(super) fn provide_structural(app: &mut Tern) {
	let root = app.ui.root();
	let mode =
		ShellMode { phone: super::phone::on(app), embed: app.is_embed(), quick: app.is_quick() };
	let id = app.session.focus_id();
	let active = ActivePane {
		id,
		root: id.and_then(|id| app.stage.pane_root(id)),
		tab: app.session.tab().map(|t| t.id),
	};
	app.ui.provide(root, mode);
	app.ui.provide(root, app.theme);
	app.ui.provide(root, SessionVersion(app.session.version));
	app.ui.provide(root, active);
	app.ui
		.provide(root, super::zoom::UiZoom(super::zoom::factor(app)));
	app.ui.provide(root, super::sessions::chip(app));
	app.ui.provide(root, super::tabswipe::gate_input(app));
	super::sidebar::sync_swipe_gate(app);
}

/// Publish structural identity separately from delivery: after the stage has
/// mounted or retired a pane its root can change without a new session version.
pub(super) fn provide(app: &mut Tern) {
	provide_structural(app);
	#[cfg(desktop)]
	{
		let root = app.ui.root();
		app.ui.provide(root, super::update::snapshot(app));
		app.ui.provide(root, super::managed::snapshot(app));
		app.ui.provide(root, super::cloud::pill_snapshot(app));
	}
}

/// Host actions may request another render (notably a locale change). Merge
/// nested requests into one trailing presentation, never recurse into a view.
pub(super) fn render(app: &mut Tern, change: Change) {
	let host = &app.effects;
	if host.again.get() != Some(Change::Full) {
		host.again.set(Some(change));
	}
	if !host.presenting.get() {
		let request = host.again.take();
		run(app, request);
	}
}

fn run(app: &mut Tern, request: Option<Change>) {
	let host = app.effects.clone();
	host.presenting.set(true);
	let _render = Reset(&host.presenting);
	let mut pass = |request| {
		let _span =
			(request == Some(Change::Full)).then(|| tracing::trace_span!("view_render").entered());
		host.through.set(None);
		if let Some(change) = request {
			// Preserve already-dirty local work even when the next request
			// only carries new screen contents.
			if change == Change::Screens {
				app.ui.render_components();
			} else {
				host.stale.set(false);
			}
			host.screens.set(change == Change::Screens);
			let _screens = Reset(&host.screens);
			app.present(change);
		} else {
			through(app, Phase::Dialogs);
		}
	};
	pass(request);
	if let Some(next) = host.again.take() {
		pass(Some(next));
	}
	// A request made by the trailing pass belongs to the next boundary.
	// Yield to the driver instead of either losing it or spinning here.
	if host.again.get().is_some() || !host.views.borrow().is_empty() {
		app.ui.wake_at(app.ui.now);
	}
}

pub(super) fn issue(app: &mut Tern, change: Change) {
	let _span = tracing::trace_span!("issue_contexts").entered();
	let root = app.ui.root();
	// Screen-only output passes change terminal screens, never shell mode,
	// update/managed/cloud status, or session structure.
	if change == Change::Screens {
		app.ui.notify_context::<Output>(root);
		return;
	}
	let local = app.ui.context::<SessionVersion>(root) == Some(&SessionVersion(app.session.version));
	provide(app);
	// A mode, theme or focus transition does not rule out a simultaneous
	// local edit. Only the session revision can subsume local delivery.
	if local {
		app.ui.notify_context::<Local>(root);
	}
}

/// Run only the effects ready at this barrier, outside all document borrows.
/// A stage mount can contribute new block effects while this is running.
pub(super) fn through(app: &mut Tern, phase: Phase) {
	{
		let _span = tracing::trace_span!("render_components").entered();
		app.ui.render_components();
	}
	let host = app.effects.clone();
	loop {
		let mut views = host.views.borrow_mut();
		// A reaction can dirty itself or an earlier host. Keep that work
		// for the next boundary; never re-enter a running host effect.
		let ready = match host.through.get() {
			Some(last) => views.partition_point(|v| (v.phase, v.order) > last),
			None => views.len(),
		};
		if ready == 0 || views[ready - 1].phase > phase {
			break;
		}
		let pending = views.remove(ready - 1);
		drop(views);
		host.through.set(Some((pending.phase, pending.order)));
		(pending.apply)(app, pending.owner, pending.order, pending.change);
	}
}

/// The stage has created the pane hosts. Run providers and their consumers
/// before the stage measures, animates or focuses any of the new children.
pub(super) fn blocks(app: &mut Tern) {
	provide_structural(app);
	through(app, Phase::Blocks);
}

/// Counts the full presentations of a test's window from here on.
#[cfg(test)]
pub(super) fn count_presents(app: &mut Tern) -> Rc<Cell<usize>> {
	struct Counter;
	impl Reaction for Counter {
		type Props = Rc<Cell<usize>>;

		const INPUTS: &'static [Input] = &[Input::Local];
		const PHASE: Phase = Phase::Details;

		fn react(_: &mut Tern, _: NodeId, count: &Self::Props, _: Change) {
			count.set(count.get() + 1);
		}
	}

	let count = Rc::new(Cell::new(0));
	let node = app.ui.create(stencil_ui::Tag::Div);
	app.ui.append(app.ui.body(), node);
	install::<Counter>(&mut app.ui, node, count.clone());
	app.drain_deferred();
	count.set(0);
	count
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{session::Session, settings::Settings};

	fn window() -> Tern {
		Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true))
	}

	fn host(app: &mut Tern) -> NodeId {
		let node = app.ui.create(stencil_ui::Tag::Div);
		app.ui.append(app.ui.body(), node);
		node
	}

	type Log = Rc<RefCell<Vec<(&'static str, Change)>>>;

	struct Caption;
	impl Reaction for Caption {
		type Props = Log;

		const INPUTS: &'static [Input] = &[Input::Mode, Input::Local];
		const PHASE: Phase = Phase::Details;

		fn react(_: &mut Tern, _: NodeId, log: &Log, change: Change) {
			log.borrow_mut().push(("caption", change));
		}
	}

	struct Preview;
	impl Reaction for Preview {
		type Props = Log;

		const INPUTS: &'static [Input] = &[Input::Theme, Input::Local];
		const PHASE: Phase = Phase::Overlays;
		const SCREENS: bool = true;

		fn react(_: &mut Tern, _: NodeId, log: &Log, change: Change) {
			log.borrow_mut().push(("preview", change));
		}
	}

	#[test]
	fn changed_context_and_explicit_invalidation_reach_only_their_owners() {
		let mut app = window();
		let left = host(&mut app);
		let right = host(&mut app);
		let events = Log::default();
		install::<Caption>(&mut app.ui, left, events.clone());
		install::<Preview>(&mut app.ui, left, events.clone());
		install::<Caption>(&mut app.ui, right, events.clone());
		app.drain_deferred();
		events.borrow_mut().clear();

		app.ui
			.provide(left, ShellMode { phone: true, ..Default::default() });
		app.drain_deferred();
		assert_eq!(&*events.borrow(), &[("caption", Change::Full)]);
		events.borrow_mut().clear();
		app.ui.invalidate(right);
		app.ui.invalidate(right);
		app.drain_deferred();
		assert_eq!(&*events.borrow(), &[("caption", Change::Full)]);
		app.ui.invalidate(right);
		app.ui.render_components();
		app.ui.remove(right);
		app.drain_deferred();
		assert_eq!(&*events.borrow(), &[("caption", Change::Full)]);
	}

	#[test]
	fn output_only_and_unversioned_presentations_keep_distinct_routes_and_order() {
		let mut app = window();
		let node = host(&mut app);
		let events = Log::default();
		install::<Preview>(&mut app.ui, node, events.clone());
		install::<Caption>(&mut app.ui, node, events.clone());
		app.drain_deferred();
		events.borrow_mut().clear();

		app.render_screens();
		// The host corrects a stale shell mode in the same presentation
		// as an unversioned edit. Preview doesn't subscribe to shell mode.
		let root = app.ui.root();
		let mut stale = *app.ui.context::<ShellMode>(root).unwrap();
		stale.phone = !stale.phone;
		app.ui.provide(root, stale);
		app.render();
		assert_eq!(&*events.borrow(), &[
			("preview", Change::Screens),
			("caption", Change::Full),
			("preview", Change::Full),
		]);
	}

	#[test]
	fn a_request_inside_the_trailing_pass_survives_until_the_next_drain() {
		struct Advance;
		impl Reaction for Advance {
			type Props = Rc<Cell<&'static str>>;

			const INPUTS: &'static [Input] = &[Input::Local];
			const PHASE: Phase = Phase::Details;

			fn react(app: &mut Tern, _: NodeId, state: &Self::Props, _: Change) {
				match state.get() {
					"initial" => state.set("opening"),
					"opening" => state.set("focused"),
					"focused" => return state.set("committed"),
					_ => panic!("a settled action must not replay"),
				}
				app.render();
			}
		}

		let mut app = window();
		let node = host(&mut app);
		let state = Rc::new(Cell::new("initial"));
		install::<Advance>(&mut app.ui, node, state.clone());
		app.drain_deferred();
		assert_eq!(state.get(), "focused");
		app.drain_deferred();
		assert_eq!(state.get(), "committed");
		app.drain_deferred();
	}

	#[test]
	fn screen_only_presentation_skips_non_screen_reactions_and_keeps_contexts() {
		let mut app = window();
		let node = host(&mut app);
		let events = Log::default();
		install::<Caption>(&mut app.ui, node, events.clone());
		install::<Preview>(&mut app.ui, node, events.clone());
		app.drain_deferred();
		events.borrow_mut().clear();

		// A screen-only pass delivers only to `SCREENS = true` subscribers
		// without re-running full-presentation providers or non-screen views.
		let root = app.ui.root();
		let gen_before = app.ui.generation();
		app.render_screens();
		assert_eq!(&*events.borrow(), &[("preview", Change::Screens)]);
		assert_eq!(app.ui.generation(), gen_before);
		assert!(app.ui.context::<SessionVersion>(root).is_some());
	}

	/// Every view's presentation counts once per full render: `Caption`
	/// reads the local edit each full presentation issues.
	fn presented(events: &Log) -> usize {
		events
			.borrow()
			.iter()
			.filter(|&&(name, change)| name == "caption" && change == Change::Full)
			.count()
	}

	#[test]
	fn a_burst_of_heard_news_presents_every_view_once_per_drain() {
		let mut app = window();
		let node = host(&mut app);
		let events = Log::default();
		install::<Caption>(&mut app.ui, node, events.clone());
		app.drain_deferred();
		events.borrow_mut().clear();

		// Deliveries that heard news, untracked actions between them, and
		// one explicit render last: a single presentation covers them all.
		for _ in 0..16 {
			defer_tracked(&mut app.ui, Tern::render_heard);
			defer(&mut app.ui, |_| {});
		}
		app.drain_deferred();
		assert_eq!(presented(&events), 1);

		events.borrow_mut().clear();
		for _ in 0..16 {
			defer_tracked(&mut app.ui, Tern::render_heard);
		}
		defer_tracked(&mut app.ui, Tern::render);
		app.drain_deferred();
		assert_eq!(presented(&events), 1, "the explicit render covers the news before it");

		// Outside a drain the news still presents at once.
		events.borrow_mut().clear();
		app.render_heard();
		assert_eq!(presented(&events), 1);
	}

	#[test]
	fn session_subscribers_of_one_delivery_share_one_presentation() {
		use super::super::services::{Capability, after_views};

		let mut app = window();
		let node = host(&mut app);
		let events = Log::default();
		install::<Caption>(&mut app.ui, node, events.clone());
		for _ in 0..8 {
			after_views(&mut app, node, &[Capability::Session], Tern::render_heard);
		}
		// The window's startup replay of every service lands first.
		app.deliver_services();
		events.borrow_mut().clear();

		app.service_wake(Capability::Session).wake();
		app.deliver_services();
		assert_eq!(presented(&events), 1);
	}
}
