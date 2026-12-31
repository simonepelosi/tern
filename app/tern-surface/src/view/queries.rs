//! What hosts ask of a drawn view: geometry, scroll marks, the subagent
//! levels, the keyboard's owners and the find match.

use super::*;

/// Where two Left presses from a blank composer take the keyboard.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DoubleLeft {
	/// Browse the session's agents, starting on the viewed agent.
	Tray,
	/// Return from a subagent when there is no tray to enter.
	Main,
}

impl State {
	/// A sheet or panel takes navigation before the composer; toasts do not.
	fn layered(&self, doc: &Document) -> bool {
		let Some(layer) = doc.get("layer") else {
			return false;
		};
		*self
			.editing
			.layered
			.borrow_mut()
			.update(doc.subtree_epoch(layer), |_| doc.children(layer).any(|n| n.kind() != Kind::Toast))
	}

	fn popover_open(&self, ui: &stencil_ui::Document) -> bool {
		self.chrome.work_review.is_some() || kinds::work::popover_open(self, ui)
	}

	fn blank_composer(&self, ui: &stencil_ui::Document, doc: &Document) -> bool {
		let dock = self.regions[1];
		!self.layered(doc)
			&& !list_at_caret(ui, self)
			&& focused_editor(self).is_some_and(|m| {
				m.kind == Kind::Editor
					&& ui.contains(m.el)
					&& ui.ancestors(m.el).any(|a| a == dock)
					&& kinds::editor::is_blank(ui, m)
			})
	}

	/// A popover or the tray's closer look takes Escape before the way home.
	fn can_go_home(&self, ui: &stencil_ui::Document, doc: &Document) -> bool {
		self.composer.has_ancestors(doc) && !self.popover_open(ui) && !crate::tray::look_open(self)
	}
}

/// Ordered prompt indices for the reconciled list and the inputs last
/// used to project its marks. A restamped prompt may have a new label.
#[derive(Default)]
pub(super) struct Prompts {
	/// The number of blocks indexed (not just prompts).
	len:     usize,
	/// Indices of prompts in block order.
	indices: Vec<usize>,
	/// Item geometry and the block-relative padding-box offset.
	checked: Option<(stencil_ui::ItemPositions, u32)>,
}

impl Prompts {
	/// Starts indexing a new child list in order.
	pub(super) fn reset(&mut self, len: usize) {
		self.len = len;
		self.indices.clear();
		self.checked = None;
	}

	/// Adds the next prompt while indexing a new child list.
	pub(super) fn push(&mut self, i: usize) {
		self.indices.push(i);
	}

	/// Extends the indexed list by one appended block at index `i` without
	/// clearing or replaying existing prompt marks.
	pub(super) fn append(&mut self, i: usize, prompt: bool) {
		self.len = i + 1;
		if prompt {
			self.indices.push(i);
		}
		self.checked = None;
	}

	/// Reconciles membership of a restamped block. Non-prompt edits
	/// leave the marks current unless they also move the geometry.
	pub(super) fn restamped(&mut self, i: usize, prompt: bool) {
		match self.indices.binary_search(&i) {
			Ok(at) if !prompt => {
				self.indices.remove(at);
			},
			Ok(_) => {},
			Err(at) if prompt => self.indices.insert(at, i),
			Err(_) => return,
		}
		self.checked = None;
	}
}

impl View {
	/// This view's `.sf-main` region. Host work scoped to this mount belongs
	/// here, not on the containing grid or a cover shared by several views.
	pub fn main_region(&self) -> NodeId {
		self.st.borrow().regions[0]
	}

	/// The version of `main`'s blocks' extents ([`Document::items_revision`]):
	/// where they sit (and so the marks, [`View::marks`]) moves only when it
	/// does.
	pub fn items_revision(&self, ui: &stencil_ui::Document) -> Option<ItemsRevision> {
		ui.items_revision(self.main_region())
	}

	/// Whether virtual windows still need another fit before capture:
	/// `main` or a kind's engine virtual container ([`State::track_items`])
	/// wants items it has not mounted, `main` still fills in paced
	/// ([`View::pace`]), or layout-dependent fits remain queued.
	/// Excludes animation timers and continuously positioned overlays.
	/// Raster readiness is reported separately by [`Self::pending_images`].
	pub fn window_pending(&self, ui: &stencil_ui::Document) -> bool {
		let st = self.st.borrow();
		(ui.contains(st.regions[0]) && ui.items_pending(st.regions[0]))
			|| st
				.fit
				.tracked
				.iter()
				.any(|&c| ui.contains(c) && ui.items_pending(c))
			|| st.transcript.fill.hidden
			|| !st.refit.is_empty()
			|| st.fit.waiting
			|| st.fit.pending.is_some()
			|| crate::bar::fitting(&st)
			|| (!st.fit.fitters.is_empty()
				&& st.fit.layout != Some(st.regions.map(|el| ui.layout_revision(el)))
				&& st.fit.fitters.keys().any(|id| {
					st.nodes
						.get(id)
						.is_some_and(|m| ui.layout_revision(m.el) != m.layout)
				}))
	}

	/// Whether diffs mounted in this view still have syntax spans arriving.
	pub fn pending_diff_highlights(&self) -> bool {
		let st = self.st.borrow();
		st.chrome
			.work_review
			.as_ref()
			.is_some_and(crate::work_review::Review::highlight_pending)
			|| st.nodes.values().any(kinds::diff::highlight_pending)
	}

	/// Whether raster callbacks, or an SVG plate's measure, still need to
	/// land before a headless capture.
	pub fn pending_images(&self) -> bool {
		self.st.borrow().resources.images.pending_images()
	}

	/// The dock's child holding omp's composer (its column, or the strip a
	/// chat style lays it on) as drawn: the transcript running on under
	/// the dock ends at its top ([`stencil_termview::Grid::set_floor`],
	/// [`Chat::underlap`]). `None` while omp shows no composer.
	pub fn floor(&self, ui: &stencil_ui::Document, surface: &Surface) -> Option<NodeId> {
		let st = self.st.borrow();
		let dock = st.regions[1];
		let el = st.nodes.get(composer_node(&st, surface.doc())?.id())?.el;
		ui.inclusive_ancestors(el)
			.find(|&a| ui.parent(a) == Some(dock))
	}

	/// Whether an agent session's transcript still shows only startup chrome.
	pub fn empty_chat(surface: &Surface) -> bool {
		surface.chat() && opening(surface.doc()).is_some()
	}

	/// The composer's place in an empty chat: `div.sf-slot` closing omp's
	/// welcome card while the transcript shows only its opening, in a chat
	/// style whose composer floats ([`sync_slot`]). The host seats its dock
	/// over it ([`stencil_termview::Grid::set_slot`]), the welcome's lockup
	/// above and omp's notices under; `None` once something is said.
	pub fn slot(&self, ui: &stencil_ui::Document) -> Option<NodeId> {
		let st = self.st.borrow();
		st.composer
			.slot
			.filter(|&el| st.composer.fresh && ui.contains(el))
	}

	/// Where what `main` shows across `band` (viewport px, top and bottom)
	/// starts: the left edge (viewport px) of its leftmost child there,
	/// which a chat style lays on a measure centered in a wide pane
	/// ([`Chat`]). `None` while none shows there.
	pub fn left(&self, ui: &mut stencil_ui::Document, band: [f32; 2]) -> Option<f32> {
		let main = self.main_region();
		(0..ui.children(main).len())
			.map(|i| {
				let el = ui.children(main)[i];
				ui.rect_now(el).raw()
			})
			.filter(|r| r.w > 0.0 && r.h > 0.0 && r.y < band[1] && r.y + r.h > band[0])
			.map(|r| r.x)
			.reduce(f32::min)
	}

	/// Where what `main` shows ends: the bottom edge (viewport px) of its
	/// last child with a box, where a chat's transcript ends above the dock.
	/// `None` while it shows nothing.
	pub fn bottom(&self, ui: &mut stencil_ui::Document) -> Option<f32> {
		let main = self.main_region();
		(0..ui.children(main).len()).rev().find_map(|i| {
			let el = ui.children(main)[i];
			let r = ui.rect_now(el).raw();
			(r.w > 0.0 && r.h > 0.0).then_some(r.y + r.h)
		})
	}

	/// The natural height of `main` (px, after layout).
	pub fn height(&self, ui: &mut stencil_ui::Document) -> f32 {
		let main = self.main_region();
		ui.box_size(main).h
	}

	/// Everything queued since the last call, oldest first.
	pub fn take(&mut self) -> Vec<Output> {
		std::mem::take(&mut self.st.borrow_mut().out)
	}

	/// The host's answer to an [`Output::Menu`]: runs action `act` on
	/// `node` (on its row `item`, as the menu named it), resolved on the
	/// next sync.
	pub fn menu_chosen(&mut self, node: &str, item: Option<&str>, act: &str) {
		self.st.borrow_mut().pointer.acts.push(Act {
			id:   node.to_owned(),
			item: item.map(str::to_owned),
			what: Do::Action(act.to_owned()),
			mods: Modifiers::default(),
		});
	}

	/// Back (the mouse's Back button, the phone's Back): goes up one level
	/// from the subagent omp shows, to its parent ([`View::pop`] by one);
	/// false while omp shows its main session.
	pub fn back(&mut self, surface: &Surface) -> bool {
		self.pop(surface, 1)
	}

	/// Whether a plain Escape, or a second ← in a row, takes omp from the
	/// subagent it shows back to its main session, as its viewing row offers
	/// (`esc main`) and omp's own Esc and ←← do on an empty draft: omp shows
	/// a subagent ([`View::crumbs`]), its focus is the dock's composer with
	/// nothing typed in it, and nothing is open over it (a picker, panel or
	/// sheet in `layer`, a list at the caret, a HUD popover). A host taking
	/// the key goes there with [`View::pop`] (to the root).
	pub fn leaves_agent(&self, ui: &stencil_ui::Document, surface: &Surface) -> bool {
		let doc = surface.doc();
		let st = self.st.borrow();
		st.can_go_home(ui, doc) && st.blank_composer(ui, doc)
	}

	/// The levels above the subagent the dock shows, root first: the main
	/// session (the composer's `exit` part, the way back to it), then the
	/// ancestors its `crumb` parts name. Empty while the main session shows.
	pub fn crumbs(surface: &Surface) -> Vec<String> {
		ancestors(surface.doc())
			.into_iter()
			.map(|l| l.label)
			.collect()
	}

	/// The subagent omp shows, for a host's title ([`crate::agents::viewing`]);
	/// `None` on its main session.
	pub fn viewing(surface: &Surface) -> Option<crate::agents::Viewing> {
		crate::agents::viewing(surface.doc())
	}

	/// Whether omp shows a way into its agent hub ([`View::open_hub`]): the
	/// session has agents.
	pub fn has_hub(&self) -> bool {
		self.st.borrow().chrome.agents.has_hub()
	}

	/// Opens the way into the session's agents: omp's agent hub, as a click
	/// on the HUD's agents segment does, on the next sync, or, when omp's
	/// tray opens none (an older omp's), the list a hold on the composer
	/// raises; false while omp shows neither.
	pub fn open_hub(&mut self, ui: &mut stencil_ui::Document) -> bool {
		crate::agents::open(&mut self.st.borrow_mut(), ui)
	}

	/// Stops the turn omp runs (the composer's Stop) on the next sync; false
	/// while omp shows no composer.
	pub fn interrupt(&mut self) -> bool {
		let mut st = self.st.borrow_mut();
		let Some(composer) = st.chrome.agents.composer() else {
			return false;
		};
		queue_act(&mut st, &composer, None, "interrupt", Modifiers::default());
		true
	}

	/// The host's answer to [`Output::MoveSession`]: the event that moves
	/// omp's session to directory `dir` (the composer's `session.move`
	/// action, which omp runs as `/move dir`), for the host to send the
	/// program; `None` while omp shows no composer.
	pub fn move_session(&self, dir: &str) -> Option<Value> {
		let st = self.st.borrow();
		let composer = st.chrome.agents.composer()?;
		Some(json!({
			"ev": "action", "sf": st.sf, "id": composer, "act": "session.move", "value": dir,
		}))
	}

	/// Kills subagent `agent`: by opening the agent hub, which runs its Kill
	/// on that agent as it draws, or through the card of a tray that opens
	/// none; false while omp shows no hub.
	pub fn kill(&mut self, agent: &str) -> bool {
		crate::agents::kill(&mut self.st.borrow_mut(), agent)
	}

	/// Goes up `levels` of [`View::crumbs`] (at least one; past the root, to
	/// the root): runs the click action of the crumb there (the exit for the
	/// main session) on the next sync, as a click on it does; false while
	/// there is no level above.
	pub fn pop(&mut self, surface: &Surface, levels: usize) -> bool {
		let mut above = ancestors(surface.doc());
		if above.is_empty() {
			return false;
		}
		let at = above.len() - levels.clamp(1, above.len());
		let Level { node, act, .. } = above.swap_remove(at);
		let mut st = self.st.borrow_mut();
		st.pointer.acts.push(Act {
			id:   node,
			item: None,
			what: Do::Action(act),
			mods: Modifiers::default(),
		});
		st.dirty = true;
		true
	}

	/// Whether one of the view's `web` pages has the keyboard (a click gave
	/// it, [`kinds::web`]) and shows: key presses that reach the host are
	/// the page's, not the program's, until the host takes the keyboard back
	/// ([`View::blur_web`], Escape).
	pub fn web_focused(&self, ui: &stencil_ui::Document) -> bool {
		kinds::web::focused(&self.st.borrow(), ui)
	}

	/// Takes the keyboard back from the view's focused `web` page (Escape):
	/// the page goes passive again, live for a while yet; whether one had
	/// it.
	pub fn blur_web(&mut self, ui: &mut stencil_ui::Document) -> bool {
		let rc = Rc::clone(&self.st);
		let mut st = rc.borrow_mut();
		kinds::web::blur(&mut st, ui, &rc)
	}

	/// Whether keyboard focus is in the tray's cards ([`crate::tray`]): the
	/// keys they do not take go on to the program as from its composer,
	/// which the host gives the keyboard back to.
	pub fn tray_focused(&self, ui: &stencil_ui::Document) -> bool {
		crate::tray::focused(&self.st.borrow(), ui)
	}

	/// Gives the keyboard to the view's Work Tape while it shows
	/// ([`crate::tape::hold`]), which keeps it until it closes; whether one
	/// shows.
	pub fn hold_tape(&self, ui: &mut stencil_ui::Document) -> bool {
		crate::tape::hold(&self.st.borrow(), ui)
	}

	/// Whether keyboard focus is on an unfolded agent's head
	/// ([`kinds::work::thread_focused`]): as in the tray, the keys it does
	/// not take go on to the program as from its composer.
	pub fn thread_focused(&self, ui: &stencil_ui::Document) -> bool {
		kinds::work::thread_focused(&self.st.borrow(), ui)
	}

	/// Whether an unhandled key belongs to the live grid's composer rather
	/// than a widget in another view or an unrelated text field.
	pub fn forwards_keys(ui: &stencil_ui::Document, grid: NodeId, live: &Surface) -> bool {
		let Some(state) = Self::grid_state(ui, grid, live) else {
			return false;
		};
		let st = state.borrow();
		crate::tray::focused(&st, ui) || kinds::work::thread_focused(&st, ui)
	}

	/// Resolve ←← at the grid receiving the key. Focus can return to the
	/// composer between two events without an intervening frame.
	pub fn double_left(
		ui: &stencil_ui::Document,
		grid: NodeId,
		live: &Surface,
	) -> Option<DoubleLeft> {
		let state = Self::grid_state(ui, grid, live)?;
		let st = state.borrow();
		let doc = live.doc();
		if !st.blank_composer(ui, doc) {
			return None;
		}
		if crate::tray::enterable(&st, ui) {
			return Some(DoubleLeft::Tray);
		}
		st.can_go_home(ui, doc).then_some(DoubleLeft::Main)
	}

	/// Whether the view has a glance (its tray, with cards) the host's glance
	/// key can move the keyboard into ([`crate::tray::enterable`]), whatever
	/// the composer holds.
	pub fn has_glance(&self, ui: &stencil_ui::Document) -> bool {
		crate::tray::enterable(&self.st.borrow(), ui)
	}

	/// The mounted row's elapsed time, including quiet time since its last
	/// frame. A second view of the row can join that clock mid-turn.
	pub fn elapsed_ms(&self, id: &str, now: f64) -> Option<f64> {
		self
			.st
			.borrow()
			.clocks
			.timers
			.get(id)
			.map(|(_, t)| t.value(now))
	}

	/// While the host displays agents elsewhere, keep the tray at its dots
	/// until the user calls the cards up explicitly.
	pub fn compact_tray(&mut self, ui: &mut stencil_ui::Document, compact: bool) {
		crate::tray::compact(&mut self.st.borrow_mut(), ui, compact);
	}

	/// ←← from the host, or its glance key: brings the tray's cards in with
	/// the keyboard on them ([`crate::tray::enter_keys`]); whether it did.
	pub fn enter_tray(&mut self, ui: &mut stencil_ui::Document) -> bool {
		crate::tray::enter_keys(&mut self.st.borrow_mut(), ui)
	}

	/// Clears a group of selected agent cards without sending Escape to the
	/// program.
	pub fn clear_tray_selection(&mut self, ui: &mut stencil_ui::Document, now: f64) -> bool {
		crate::tray::clear_selection(&mut self.st.borrow_mut(), ui, now)
	}

	/// Whether the tray shows a closer look, which a plain Escape closes
	/// wherever the keyboard is ([`View::close_look`]).
	pub fn look_open(&self) -> bool {
		crate::tray::look_open(&self.st.borrow())
	}

	/// Closes the tray's closer look (an Escape at `now` outside the tray);
	/// whether one was open.
	pub fn close_look(&mut self, now: f64) -> bool {
		crate::tray::close_look(&mut self.st.borrow_mut(), now)
	}

	/// Whether a plain Escape at `time` comes right after one the tray took
	/// ([`crate::tray::ESC_ECHO_MS`]): the host drops it instead of passing
	/// it to the program.
	pub fn echoes_escape(&self, time: f64) -> bool {
		crate::tray::echoes_escape(&self.st.borrow(), time)
	}

	/// When the echo window of the last Escape the tray took ends
	/// ([`crate::tray::ESC_ECHO_MS`] after it), for a host that captures
	/// keys before the next frame publishes; `None` when the tray took none.
	pub fn escape_echo_until(&self) -> Option<f64> {
		crate::tray::escape_echo_until(&self.st.borrow())
	}

	/// Whether one of the view's `doc` nodes is being edited with focus in
	/// it ([`kinds::doc`]): the keys that reach the host are its own, never
	/// the program's, until Escape ([`View::leave_doc`]) or a press outside
	/// ends the editing.
	pub fn doc_editing(&self, ui: &stencil_ui::Document) -> bool {
		kinds::doc::editing(&self.st.borrow(), ui)
	}

	/// Ends editing in the view's `doc` nodes (Escape): their edits go to
	/// the program, focus goes back where it was before; whether one was
	/// editing.
	pub fn leave_doc(&mut self, ui: &mut stencil_ui::Document) -> bool {
		kinds::doc::leave_all(&mut self.st.borrow_mut(), ui)
	}

	/// Whether a popover the view draws over the pane is open (a HUD todo
	/// list's), which Escape ([`View::dismiss`]) or input outside it closes.
	pub fn popover_open(&self, ui: &stencil_ui::Document) -> bool {
		self.st.borrow().popover_open(ui)
	}

	/// Minimum height (window px) for the controls floating over this chat,
	/// or `None` when none are open. Only a full-pane page asks for infinity;
	/// Summon caps the result to its work area.
	pub fn float_height(&self, ui: &stencil_ui::Document) -> Option<f32> {
		let st = self.st.borrow();
		if st.chrome.work_review.is_some() {
			return Some(f32::INFINITY);
		}
		let layer = st.regions[2];
		let root = st.nodes.get("layer")?;
		root
			.kids
			.iter()
			.filter_map(|id| {
				let m = st.nodes.get(id)?;
				if !ui.node(m.el).layout().has_box {
					return None;
				}
				let shape = match m.kind {
					Kind::Picker => kinds::picker::float(&st, ui, m, layer),
					Kind::Overlay => kinds::overlay::float(&st, ui, m, layer),
					_ => (ui.box_size(m.el).h > 0.0).then_some(Float::Sheet),
				}?;
				Some(shape.height(ui.box_size(layer).h, st.composer.fresh))
			})
			.reduce(f32::max)
	}

	/// Closes the open popovers (Escape), as their own button does; whether
	/// any closed.
	pub fn dismiss(&mut self, ui: &mut stencil_ui::Document) -> bool {
		let mut st = self.st.borrow_mut();
		crate::work_review::close(&mut st, ui) || kinds::work::dismiss(&mut st, ui)
	}

	/// Whether a full-screen page (the phone's code or output page,
	/// [`crate::page`]) covers the transcript: the phone's Back closes it
	/// ([`View::close_page`]).
	pub fn page_open(&self) -> bool {
		let st = self.st.borrow();
		st.chrome.page.is_some() || st.chrome.work_review.is_some()
	}

	/// Closes the hold menu, else the full-screen page; whether one closed.
	pub fn close_page(&mut self, ui: &mut stencil_ui::Document) -> bool {
		let mut st = self.st.borrow_mut();
		crate::work_review::close(&mut st, ui)
			|| crate::hold::close(&mut st, ui)
			|| crate::page::close(&mut st, ui)
	}

	/// Whether the program's focus is in the dock's composer while its bar has
	/// the + ([`Env::attach`]): not in a field that takes the composer's place
	/// or stands over it, nor in a composer without a bar.
	pub fn composes_with_attach(&self, ui: &stencil_ui::Document) -> bool {
		let st = self.st.borrow();
		let composer = st
			.composer
			.attach
			.filter(|&el| ui.contains(el))
			.and_then(|el| ui.closest(el, "[data-composer-part='composer']"));
		composer.is_some_and(|composer| {
			focused_editor(&st)
				.is_some_and(|m| ui.contains(m.el) && ui.ancestors(m.el).any(|a| a == composer))
		})
	}

	/// Whether a sheet covers the surface, so pane controls must not
	/// intercept touches intended for it.
	pub fn covered(&self) -> bool {
		self.st.borrow().transcript.covered
	}

	/// Whether `layer` holds a `prefs` page, which draws as a sheet docked
	/// at the pane's right edge: the host reserves that edge
	/// (`stencil_termview::Grid::set_aside`) so `main` and `dock` end beside
	/// it.
	pub fn aside(&self) -> bool {
		self.st.borrow().transcript.aside
	}

	/// The original image under a context-menu press, not its fitted preview.
	pub fn image_at(
		&self,
		ui: &stencil_ui::Document,
		surfaces: &Surfaces,
		hit: NodeId,
	) -> Option<Arc<[u8]>> {
		let el = ui.closest(hit, ".sf-image,.sf-img-over,.sf-thumb-ready")?;
		kinds::media::image_bytes(ui, &self.st.borrow(), surfaces, el)
	}

	/// The rendered markdown block (a top-level block of an `md` node) drawn
	/// under viewport point `at`, with the diagram, table or formula under
	/// it, for a context menu to copy; `None` over anything else.
	pub fn markdown_at(&self, ui: &stencil_ui::Document, at: Vec2) -> Option<MarkdownAt> {
		let hit = ui.hit_test(at.x, at.y)?;
		let st = self.st.borrow();
		st.nodes
			.values()
			.filter(|m| m.kind == Kind::Md)
			.find_map(|m| kinds::md::block_of(ui, m, hit))
	}

	/// The id of the native view command block `block` (a `block` node of
	/// `surface`) shows, `None` while it shows its raw output: the user's
	/// Native/Raw pick, else [`Env::native_output`] as last synced.
	pub fn block_native<'s>(&self, surface: &'s Surface, block: &str) -> Option<&'s str> {
		let doc = surface.doc();
		let st = self.st.borrow();
		kinds::block::shown_native(&st, doc, doc.get(block)?, st.look.native_output)
	}

	/// The viewport rect of node `id`, `None` when not drawn (virtualized
	/// away or unknown).
	pub fn rect(&self, ui: &mut stencil_ui::Document, id: &str) -> Option<gfx::Rect> {
		let el = self.st.borrow().nodes.get(id)?.el;
		ui.contains(el).then(|| ui.rect_now(el).raw())
	}

	/// Node `id`'s `(top, height)` in `main`'s px: exact when drawn (where
	/// it is laid out, [`laid_out`]), else estimated from its top-level
	/// block's measured (or estimated) height, so a host can scroll to a
	/// virtualized node and refine with [`View::rect`] once it is drawn.
	/// `None` when `id` is not in `main`.
	pub fn offset(
		&self,
		ui: &mut stencil_ui::Document,
		surface: &Surface,
		id: &str,
	) -> Option<(f32, f32)> {
		let st = self.st.borrow();
		let main = st.regions[0];
		if let Some(m) = st.nodes.get(id)
			&& ui.contains(m.el)
			&& ui.ancestors(m.el).any(|a| a == main)
		{
			return Some(laid_out(ui, m.el, main));
		}
		st.estimate(ui, surface.doc(), id)
	}

	/// Whether the run's status is in sight, or `None` if the run has gone.
	/// A mounted block can be scrolled away or its footer behind the composer.
	pub fn run_status_visible(&self, ui: &mut stencil_ui::Document, id: RunId) -> Option<bool> {
		let st = self.st.borrow();
		let (shown, _) = kinds::run::place(&st, ui, id)?;
		Some(shown.is_some_and(|shown| {
			let at = ui.rect_now(shown.state).raw().center();
			ui.hit_test(at.x, at.y)
				.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|n| n == shown.state))
		}))
	}

	/// Where the output of run `id` ([`Output::Run`]) is in `main`'s px
	/// (top and height), for a host scrolling to it: its output panel while
	/// its code block is drawn, else its `md` node as [`View::offset`] has
	/// it. `None` for a run the view no longer keeps.
	pub fn run_offset(
		&self,
		ui: &mut stencil_ui::Document,
		surface: &Surface,
		id: RunId,
	) -> Option<(f32, f32)> {
		let node = {
			let st = self.st.borrow();
			let main = st.regions[0];
			let (shown, node) = kinds::run::place(&st, ui, id)?;
			if let Some(shown) = shown.filter(|s| ui.ancestors(s.el).any(|a| a == main)) {
				return Some(laid_out(ui, shown.el, main));
			}
			node.to_owned()
		};
		self.offset(ui, surface, &node)
	}

	/// The chat's prompts (`main`'s blocks whose chat part is `prompt`) as the
	/// scrollbar marks of the surface's block
	/// ([`stencil_termview::Grid::set_marks`]): each one's top in the block,
	/// where the reply after it starts and its text. `None` while they are as
	/// last reported.
	///
	/// In step with `main`, every top is where the engine places its block
	/// ([`Document::item_top`]: as laid out while mounted, else by the extents
	/// the last layout measured, which the host lays the block out by): a
	/// prompt keeps its mark as its block is mounted and released, and the
	/// marks move only when the extents do ([`View::items_revision`]). Out
	/// of step, a drawn prompt is read off its box and the others are
	/// estimated.
	pub fn marks(&self, ui: &mut stencil_ui::Document, surface: &Surface) -> Option<Vec<Mark>> {
		let mut st = self.st.borrow_mut();
		let st = &mut *st;
		let doc = surface.doc();
		let main = st.regions[0];
		// `main`'s padding box in its block.
		let base = ui
			.parent(main)
			.map_or_default(|block| ui.offset_in(main, block)[1] + ui.node(main).layout().border.top);
		let main_node = doc.get("main");
		let ids = main_node.map_or_default(Node::children);
		let blocks = &mut st.transcript.blocks;
		let len = ui.items_len(main);
		let in_step = main_node.is_some_and(|m| Some(doc.node_epoch(m)) == blocks.version)
			&& len == blocks.items_len()
			&& blocks.grouped == ids.len()
			&& blocks.prompts.len == ids.len();
		// Before reconciliation the prompt labels may already have changed;
		// out of step even the positions can come from individual DOM boxes.
		let key =
			if in_step && main_node.is_some_and(|m| Some(doc.subtree_epoch(m)) == blocks.subtree) {
				ui.item_positions(main).map(|p| (p, base.to_bits()))
			} else {
				None
			};
		if key.is_some() && key == blocks.prompts.checked {
			return None;
		}
		blocks.prompts.checked = key;
		let (mut n, mut changed) = (0, false);
		let unknown = (!in_step).then(|| {
			st.text_line()
				.mul_add(ESTIMATE_LINES, st.transcript.spacing.0)
		});
		let reported = &mut st.transcript.prompts;
		let mut report = |id: &Arc<str>, node: &Node, top: f32, reply: Option<f32>| {
			match reported.get_mut(n) {
				Some(p) if p.id == *id => {
					if p.subtree != doc.subtree_epoch(node) {
						p.subtree = doc.subtree_epoch(node);
						let label = prompt_label(doc, node);
						if *p.mark.label != *label {
							p.mark.label = label.into();
							changed = true;
						}
					}
					if (p.mark.top - top).abs() >= 0.5
						|| p.mark.reply.is_some() != reply.is_some()
						|| p
							.mark
							.reply
							.zip(reply)
							.is_some_and(|(was, now)| (was - now).abs() >= 0.5)
					{
						p.mark.top = top;
						p.mark.reply = reply;
						changed = true;
					}
				},
				_ => {
					let mark = Mark { top, reply, label: prompt_label(doc, node).into() };
					reported.insert(n, Prompt {
						id: Arc::clone(id),
						subtree: doc.subtree_epoch(node),
						mark,
					});
					changed = true;
				},
			}
			n += 1;
		};
		if let Some(unknown) = unknown {
			let mut y = st.transcript.spacing.1;
			let mut origin = None;
			for id in ids {
				let below = y;
				y += unknown;
				let Some(node) = doc.get(id).filter(|n| is_prompt(n)) else {
					continue;
				};
				let drawn = st
					.nodes
					.get(&**id)
					.filter(|m| ui.contains(m.el) && ui.ancestors(m.el).any(|a| a == main));
				let top = drawn.map_or(below, |m| {
					let origin = *origin.get_or_insert_with(|| ui.rect_now(main).raw().y);
					ui.rect_now(m.el).raw().y - origin
				});
				report(id, node, top, None);
			}
		} else {
			// Prompts are units of their own (they never fold), read off the
			// engine by unit.
			let top = |u| base + ui.item_top(main, u);
			let mut next = 0;
			let blocks = &st.transcript.blocks;
			for &i in &blocks.prompts.indices {
				let id = &ids[i];
				let (Some(node), Some(u)) = (doc.get(id), blocks.unit(i)) else {
					continue;
				};
				if next <= u {
					next = ui.next_positive_item(main, u + 1).unwrap_or(len);
				}
				report(id, node, top(u), (next < len).then(|| top(next)));
			}
		}
		if reported.len() > n {
			reported.truncate(n);
			changed = true;
		}
		changed.then(|| reported.iter().map(|p| p.mark.clone()).collect())
	}

	/// Shows `hit` as the host find's current match, or clears it with
	/// `None`: the next fits open what hides it and mark it
	/// ([`crate::find`]). The same match again changes nothing.
	pub fn set_hit(&mut self, ui: &mut stencil_ui::Document, hit: Option<Hit>) {
		find::set(ui, &mut self.st.borrow_mut(), hit);
	}

	/// Where the current match is in `main` (top and height, px), once a fit
	/// drew and measured it: where the host scrolls its pane to. `None` before
	/// that, and while its node is not drawn (virtualized away).
	pub fn hit_offset(&self) -> Option<(f32, f32)> {
		find::offset(&self.st.borrow())
	}

	/// The current match's viewport rect, once measured ([`View::hit_offset`]).
	pub fn hit_rect(&self, ui: &mut stencil_ui::Document) -> Option<gfx::Rect> {
		find::rect(ui, &self.st.borrow())
	}

	/// Where the window's text selection lies in this view of `surface`:
	/// the part of it in each node whose own text it covers, in document
	/// order ([`crate::notes`]); empty when it lies elsewhere.
	pub fn selection(
		&self,
		ui: &stencil_ui::Document,
		surface: &Surface,
	) -> Vec<crate::notes::Selected> {
		crate::notes::selection(ui, &self.st.borrow(), surface)
	}

	/// Draws `notes` over this view's text in place of those set before
	/// ([`crate::notes`]); the same ones again change nothing. The next
	/// [`View::fit`] measures and draws them.
	pub fn set_notes(&mut self, ui: &mut stencil_ui::Document, notes: Vec<crate::notes::Note>) {
		let mut st = self.st.borrow_mut();
		// A settled view skips its fits until its document or layout moves
		// ([`State::fit_idle`]); new notes are neither, so it fits again.
		if crate::notes::set(ui, &mut st, notes) {
			st.fit.settled = None;
		}
	}
}

/// A prompt's text for its scroll mark: its first Markdown's, on one line
/// and cut at [`LABEL_CHARS`]; empty when it has none (only images).
fn prompt_label(doc: &Document, node: &Node) -> String {
	fn first_md<'a>(doc: &'a Document, node: &'a Node) -> Option<&'a Node> {
		if node.kind() == Kind::Md {
			return Some(node);
		}
		doc.children(node).find_map(|kid| first_md(doc, kid))
	}
	let text = first_md(doc, node).map_or_default(Node::text);
	let mut label = String::new();
	let mut chars = 0;
	for word in text.split_whitespace() {
		let len = word.chars().count();
		if chars + len >= LABEL_CHARS {
			if chars == 0 {
				label.extend(word.chars().take(LABEL_CHARS - 1));
			}
			label.push('…');
			break;
		}
		if chars > 0 {
			label.push(' ');
			chars += 1;
		}
		label.push_str(word);
		chars += len;
	}
	label
}

/// `el`'s `(top, height)` in `main`'s px where layout puts it: a layout
/// transition (or any animation) moving it by `transform` changes where it
/// is painted for a while, not where a host scrolls to show it.
fn laid_out(ui: &stencil_ui::Document, el: NodeId, main: NodeId) -> (f32, f32) {
	(ui.scrolled_offset_in(el, main)[1], ui.box_size(el).h)
}
